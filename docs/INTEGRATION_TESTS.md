# Pelagos Integration Test Reference

Every integration test in `tests/integration_tests.rs` is documented here.
**When adding a new integration test, add its entry to this file in the same commit.**

Run with:
```bash
sudo -E cargo test --test integration_tests
```

Tests that do not require root skip themselves with `eprintln!("Skipping ...")` and return.
Tests that require `alpine-rootfs` skip themselves if it is absent.

---

## Conventions

- **Requires root**: must be run via `sudo -E cargo test ...`
- **Requires rootfs**: skips if `alpine-rootfs/bin/busybox` is not found
- **API-only**: compiles/runs without root or rootfs — just checks builder API shape

---

## No-Root / API Tests

These exercise the type system and builder API. They never spawn a process.

### `test_uid_gid_api`
**Type:** API-only

Verifies that `with_uid()`, `with_gid()`, `with_uid_maps()`, and `with_gid_maps()` exist,
accept the right types, and chain correctly. No process is spawned.

### `test_namespace_bitflags`
**Type:** API-only

Confirms that `Namespace` bitflags compose correctly via `|` and that `contains()` and
`!contains()` return expected results for `UTS`, `MOUNT`, and `PID`.

### `test_capability_bitflags`
**Type:** API-only

Same as above for `Capability` flags: `CHOWN`, `NET_BIND_SERVICE`, and `SYS_ADMIN`.

### `test_command_builder_pattern`
**Type:** API-only

Chains several builder methods (`args`, `stdin`, `stdout`, `stderr`, `with_namespaces`,
`with_chroot`, `env`, `with_proc_mount`, `with_max_fds`) and verifies it compiles.

### `test_seccomp_profile_api`
**Type:** API-only

Verifies all four seccomp builder methods compile and chain:
`with_seccomp_default()`, `with_seccomp_minimal()`, `with_seccomp_profile(Docker)`,
`without_seccomp()`.

---

## Core Container Tests

### `test_basic_namespace_creation`
**Requires:** root, rootfs

Spawns `ash -c "exit 0"` inside `UTS | MOUNT` namespaces with `chroot`. Verifies
that `spawn()` and `wait()` succeed — the baseline test that unshare + chroot works.

### `test_proc_mount`
**Requires:** root, rootfs

Runs `test -f /proc/self/status` inside a container with `with_proc_mount()`. Verifies
that procfs is mounted correctly so the container can see its own kernel metadata.

### `test_capability_dropping`
**Requires:** root, rootfs

Calls `drop_all_capabilities()` and verifies `ash -c "exit 0"` still exits cleanly.
Proves the capability drop itself doesn't prevent a minimal shell from running.

### `test_selective_capabilities`
**Requires:** root, rootfs

Calls `with_capabilities(NET_BIND_SERVICE | CHOWN)` — keeps only two capabilities,
drops all others — and verifies the container exits cleanly.

### `test_resource_limits_fds`
**Requires:** root, rootfs

Sets `with_max_fds(100)` (RLIMIT_NOFILE) and runs `test "$(ulimit -n)" = 100` inside
the container. Verifies the rlimit is visible to the process as expected.

### `test_resource_limits_memory`
**Requires:** root, rootfs

Sets `with_memory_limit(512MB)` (RLIMIT_AS) and runs `exit 0`. Smoke-tests that the
rlimit can be applied without preventing the process from starting.

### `test_resource_limits_cpu`
**Requires:** root, rootfs

Sets `with_cpu_time_limit(60)` (RLIMIT_CPU) and runs `exit 0`. Smoke-tests that a
60-second CPU time limit can be applied without breaking a trivial process.

### `test_combined_features`
**Requires:** root, rootfs

Combines `MOUNT | UTS | CGROUP` namespaces, `with_proc_mount()`,
`with_capabilities(NET_BIND_SERVICE)`, `with_max_fds(500)`, and `with_memory_limit(256MB)`.
Verifies that multiple features coexist without conflict.

---

## Seccomp Filter Tests

### `test_seccomp_docker_blocks_reboot`
**Requires:** root, rootfs

Applies the Docker seccomp profile and runs `reboot` inside the container. Verifies
the process exits (with code 0 or 1) without actually rebooting — proving the `reboot`
syscall is blocked by the BPF filter.

### `test_seccomp_docker_allows_normal_syscalls`
**Requires:** root, rootfs

Applies the Docker seccomp profile and runs `echo`. Verifies that read, write, brk,
and other everyday syscalls are not blocked — the filter should only restrict dangerous ones.

### `test_seccomp_minimal_is_restrictive`
**Requires:** root, rootfs

Applies the minimal seccomp profile and attempts `exit 0`. Does not assert success or
failure — the minimal profile may be too strict for even `ash` to start. Verifies
only that the filter compiles and can be applied without a Rust error.

### `test_seccomp_minimal_allows_process_with_cap_drop`
**Requires:** root, rootfs

Regression test for #390. pelagos installs the seccomp filter while still holding
`CAP_SYS_ADMIN` (so it need not set `no_new_privs` — see `apply_filter_no_nnp`) and then
drops capabilities with `capset(2)` **after** the filter is active. Runs `/bin/echo` under
the minimal profile **with `drop_all_capabilities()`** and asserts the process succeeds and
prints `seccomp-min-ok`. Failure (spawn returns `Operation not permitted`) means
`minimal_filter()` is missing `capset`, so the post-seccomp cap drop is denied and *every*
spawn under the minimal profile fails — the bug that broke
`pelagos run --security-opt seccomp=minimal` and the e2e suite. Unlike
`test_seccomp_minimal_is_restrictive` (no cap drop, tolerates failure), this test exercises
the post-seccomp `capset` path and asserts success.

### `test_seccomp_profile_api`
**Type:** API-only

Verifies the four seccomp builder methods exist and compile (no process spawned). See
the API-only section.

### `test_seccomp_without_flag_works`
**Requires:** root, rootfs

Runs `echo` with no seccomp configuration at all. Confirms baseline operation is
unaffected when seccomp is not used.

### `test_seccomp_docker_blocks_io_uring`
**Requires:** root, rootfs, C compiler (`cc`/`gcc`)

Compiles `scripts/iouring-test-context/iouring_probe.c` as a static binary, bind-mounts
it into the container, and runs it under the Docker default seccomp profile. The probe
calls `io_uring_setup(0, NULL)` directly via `syscall(2)` and exits 1 if it receives
`EPERM`. Test asserts exit code 1, confirming the three io_uring syscalls
(`io_uring_setup`, `io_uring_enter`, `io_uring_register`) are blocked by the default
profile. Skipped if no C compiler is available.

### `test_seccomp_iouring_profile_allows_io_uring`
**Requires:** root, rootfs, C compiler (`cc`/`gcc`)

Same workload binary run under `SeccompProfile::DockerWithIoUring` (via
`with_seccomp_allow_io_uring()`). Asserts exit code 0, confirming the opt-in profile
correctly removes the io_uring restriction and the kernel accepts the call. Skipped if
no C compiler is available.

### `test_seccomp_iouring_e2e`
**Requires:** root, rootfs, C compiler (`cc`/`gcc`)

Runs `scripts/iouring-test-context/iouring_workload.c` under `DockerWithIoUring`. The
workload performs a complete io_uring round-trip: `io_uring_setup` to create the ring,
mmap of the SQ/CQ rings and SQE array, submission of an `IORING_OP_NOP` SQE, and
`io_uring_enter(IORING_ENTER_GETEVENTS)` to wait for its CQE. Asserts exit 0, meaning
the NOP CQE was received with `result == 0`. This is the definitive proof that io_uring
works end-to-end inside a pelagos container — not just that the syscall is unblocked,
but that the kernel io_uring machinery is fully functional. Skipped if no C compiler is
available.

---

## Phase 1 Security Tests

### `test_seccomp_with_nnp_no_ambient_caps`
**Requires:** root, rootfs

Regression test for #461. Combines `with_seccomp_default()` + `with_no_new_privileges(true)` +
`drop_all_capabilities()` (no ambient caps) — the exact profile used by virt-controller and
virt-operator pods (`seccompProfile: RuntimeDefault`, `allowPrivilegeEscalation: false`,
`capabilities.drop: [ALL]`). The fix sets NNP before calling `prctl(PR_SET_SECCOMP)` when
there are no ambient caps to re-raise post-setuid, eliminating the intermittent CAP_SYS_ADMIN
dependency that caused EINVAL. Failure here means the #461 regression is back.

### `test_no_new_privileges`
**Requires:** root, rootfs

Calls `with_no_new_privileges(true)` and reads `/proc/self/status` inside the container.
Greps for `NoNewPrivs:\s*1` — the kernel sets this field when `PR_SET_NO_NEW_PRIVS` has
been applied, preventing privilege escalation via setuid binaries.

### `test_readonly_rootfs`
**Requires:** root, rootfs

Calls `with_readonly_rootfs(true)` and runs `touch /test_file`. Verifies the container
process runs cleanly (ash exits 0) even though the `touch` fails — the rootfs is
immutable via a bind-remount with `MS_RDONLY`.

### `test_masked_paths_default`
**Requires:** root, rootfs

Calls `with_masked_paths_default()` (which masks `/proc/kcore`, `/sys/firmware`, etc.)
and attempts `cat /proc/kcore`. Verifies the container completes without error — the
masked path is replaced with a bind mount of `/dev/null`, so reads return nothing
or an error that the shell handles gracefully.

### `test_masked_paths_custom`
**Requires:** root, rootfs

Calls `with_masked_paths(&["/proc/kcore", "/sys/firmware"])` with a custom list and
runs `echo`. Verifies that specifying masked paths manually doesn't prevent the
container from executing.

### `test_combined_phase1_security`
**Requires:** root, rootfs

Stacks all Phase 1 security features: `with_seccomp_default()`,
`with_no_new_privileges(true)`, `with_readonly_rootfs(true)`,
`with_masked_paths_default()`, `drop_all_capabilities()`. Verifies they coexist
and the container can still run `echo`.

### `test_landlock_read_only_allows_read`
**Requires:** root, rootfs, Linux ≥ 5.13

Applies `with_landlock_ro("/")` (read-only Landlock rule on the entire container root)
and runs `cat /etc/hostname`. Asserts the command succeeds. Skips if the kernel does
not support Landlock (ABI version 0). Failure indicates `FS_ACCESS_RO` does not include
`READ_FILE`/`READ_DIR`, or `apply_landlock` failed silently.

### `test_landlock_denies_write`
**Requires:** root, rootfs, Linux ≥ 5.13

Applies `with_landlock_ro("/")` on a container with a tmpfs at `/tmp` and runs
`touch /tmp/landlock_test`. Asserts the touch exits non-zero or the shell reports
`exit=1`. Skips if the kernel does not support Landlock. Failure indicates the
read-only rule is not blocking `WRITE_FILE`/`MAKE_REG` access as expected.

### `test_landlock_rw_allows_write`
**Requires:** root, rootfs, Linux ≥ 5.13

Applies `with_landlock_rw("/")` (all Landlock rights) and runs
`touch /tmp/landlock_rw_test && echo ok`. Asserts `ok` appears on stdout. Skips if
the kernel does not support Landlock. Failure indicates `FS_ACCESS_RW` is missing
write rights, or `apply_landlock` incorrectly denies writes when `MAKE_REG` is included.

### `test_landlock_no_rules_no_effect`
**Requires:** root, rootfs

Spawns a container with no Landlock rules and runs both a read (`cat /etc/hostname`)
and a write (`touch /tmp/noll`). Asserts both succeed. Does not skip on old kernels
because it does not call Landlock at all. Failure indicates that `apply_landlock(&[])`
is not a true no-op — a bug where an empty rule set applies a deny-all policy.

### `test_landlock_partial_path_allow`
**Requires:** root, rootfs, Linux ≥ 5.13

Grants read-only access to `/etc`, `/bin`, `/lib`, and `/usr` only (no rule for `/tmp`).
Runs `cat /etc/hostname && touch /tmp/partial_test; echo write_exit=$?`. Asserts
`write_exit=1` — the `/tmp` write is denied because `/tmp` is not covered by any rule.
Skips if the kernel does not support Landlock. Failure indicates Landlock rules are not
scoped to the declared subtrees, or `/tmp` is inadvertently inheriting access.

---

## MAC (AppArmor / SELinux) Tests

### `test_apparmor_profile_unconfined`
**Requires:** root, rootfs

Calls `.with_apparmor_profile("unconfined")`. When AppArmor is not running (detected via
`is_apparmor_enabled()` in the parent) the profile field is silently cleared and the
container starts normally.  When AppArmor IS running, "unconfined" is written to
`/proc/self/attr/apparmor/exec` before chroot and the container runs unconfined.
Asserts exit 0 and "ok" in stdout.  Failure indicates the MAC fd-open/write path
broke container startup in either the AppArmor-on or AppArmor-off case.

### `test_apparmor_profile_applied`
**Requires:** root, rootfs, AppArmor enabled, `apparmor_parser` in PATH

Loads `scripts/apparmor-profiles/pelagos-test` into the kernel via `apparmor_parser -r`,
runs a container that prints `/proc/self/attr/current`, and asserts the output contains
`"pelagos-test"`.  Unloads the profile afterwards.  Skips when AppArmor is not enabled or
`apparmor_parser` is absent.  Failure indicates the exec-attr fd technique (open before
chroot, write before seccomp) is not correctly transitioning the process into the named
profile at exec time.

### `test_selinux_label_no_selinux`
**Requires:** root, rootfs

Calls `.with_selinux_label("system_u:system_r:container_t:s0")`.  Because SELinux is not
running, `is_selinux_enabled()` returns false in the parent, the label is cleared, and the
container starts normally.  Asserts exit 0 and "ok" in stdout.  This test always runs
(it does not skip on systems without SELinux) to confirm that the graceful-degradation path
works: a misconfigured or production host without SELinux must not fail container startup
simply because a label was specified.

---

## `SECCOMP_RET_USER_NOTIF` Supervisor Tests

### `test_user_notif_handler_invoked`
**Requires:** root, rootfs, Linux ≥ 5.0

Installs a `with_seccomp_user_notif` handler that intercepts `SYS_getuid` and
allows all calls while incrementing an `AtomicUsize` counter. Runs `/usr/bin/id -u`
inside the container. Asserts: (1) the container exits successfully, (2) stdout
contains `"0"` (uid 0 returned normally), and (3) the counter is ≥ 1. Failure
indicates the user_notif filter was not installed, or the supervisor thread did not
receive notifications, or `SyscallResponse::Allow` is not passing the syscall through.

### `test_user_notif_deny_syscall`
**Requires:** root, rootfs, Linux ≥ 5.0

Installs a handler that intercepts `SYS_chmod` and responds with
`SyscallResponse::Deny(EPERM)` for all invocations. Runs a container that creates
`/tmp/x` and then calls `chmod 700 /tmp/x`, printing the exit code. Asserts output
contains `"exit=1"` — the chmod call returns EPERM. Failure indicates the deny
response is not being delivered to the container thread, or the wrong syscall number
was intercepted.

### `test_user_notif_allow_passthrough`
**Requires:** root, rootfs, Linux ≥ 5.0

Installs a counting handler that intercepts `SYS_chmod` and responds with
`SyscallResponse::Allow` for all calls. Runs the same chmod sequence. Asserts:
(1) output contains `"exit=0"` (chmod succeeded), and (2) the handler counter is
≥ 1. Failure indicates the allow response is not continuing the syscall through the
filter chain, or the supervisor was not invoked.

---

## Phase 4: Filesystem Flexibility Tests

### `test_bind_mount_rw`
**Requires:** root, rootfs

Creates a temporary host directory, writes `hello.txt` into it, and mounts it
read-write at `/mnt/hostdir` via `with_bind_mount()`. Runs `cat /mnt/hostdir/hello.txt`
inside the container. Verifies that host files are accessible to the container.

### `test_bind_mount_ro`
**Requires:** root, rootfs

Mounts a temporary host directory read-only at `/mnt/ro` via `with_bind_mount_ro()`.
Runs `touch /mnt/ro/newfile` and captures the exit code. Verifies `exit=1` — the
write is rejected because the mount is read-only. The `MS_BIND | MS_RDONLY` remount
is required by the Linux kernel (two calls: bind, then remount-ro).

### `test_bind_mount_ro_non_recursive_submount_writable`
**Requires:** root, rootfs

Verifies the #356 non-recursive readonly-mount semantics: a readonly bind is
established **recursively** (`MS_BIND | MS_REC`) so submounts under the source are
carried into the container, but the readonly remount is **non-recursive** (top mount
only) so submounts stay writable. The test mounts a tmpfs at `outer/inner` on the
host, binds `outer` read-only at `/mnt/ro`, then asserts `touch /mnt/ro/inner/sub`
**succeeds** (`sub=0`, submount writable) while `touch /mnt/ro/top` **fails**
(`top=1`, top read-only). Failure of the submount write would mean either the
submount wasn't carried in (non-recursive bind) or the readonly remount was applied
recursively — both of which break the CRI `recursive_read_only=false` contract.

### `test_bind_mount_recursive_ro_submount_readonly`
**Requires:** root, rootfs

Verifies the #356 `recursive_read_only` semantics (the inverse of the non-recursive
test): a recursive readonly bind
(`with_bind_mount_propagated(..., readonly=true, recursive_readonly=true, ...)`)
applies `MOUNT_ATTR_RDONLY` to the top mount **and every submount** via
`mount_setattr(AT_RECURSIVE)` (kernel ≥ 5.12). With a tmpfs at `outer/inner` bound
recursively-readonly at `/mnt/rro`, asserts `touch /mnt/rro/inner/sub` **fails**
(`sub=1`, submount read-only) and `touch /mnt/rro/top` **fails** (`top=1`). Failure of
the submount assertion would mean the readonly attribute wasn't applied recursively —
breaking the CRI `recursive_read_only=true` contract.

### `test_bind_mount_propagation_host_to_container`
**Requires:** root, rootfs

Verifies #341 `rslave` (CRI `PROPAGATION_HOST_TO_CONTAINER`) mount propagation: a
mount created on the host under the bind source after the container starts must
appear inside the container. The test makes the source a shared mount on the host,
starts a container (`with_bind_mount_propagated(..., HostToContainer)`) that polls for
`/mnt/dyn/flag`, then — after a delay so the container's bind is established — mounts a
tmpfs at `<source>/dyn` on the host and touches the flag. The container must print
`PROPAGATED` (not `TIMEOUT`). Failure means slave propagation isn't reaching the
container — i.e. the root was recursively privatized (severing the peer group) or the
per-mount `MS_SLAVE` wasn't applied. Container→host (bidirectional/`rshared`) is a
separate, deferred follow-up.

### `test_bind_mount_preexisting_submount_visible_all_propagations`
**Requires:** root, rootfs

Regression test for #695. A tmpfs (with a marker file) is mounted under the bind source on the host BEFORE the container starts; the container is then run three times with the bind in `Private`, `HostToContainer` (rslave) and `Bidirectional` (rshared) mode. Asserts that `/mnt/sub/marker` is readable in every mode and that the host marker is untouched afterwards. Failure means `pivot_root`'s old-root detach is propagating an unmount to the copied submounts under the container's bind, so pre-existing submounts (e.g. kubelet hostPath volumes) appear empty.

### `test_cli_volume_flag_ro`
**Requires:** root, rootfs

Verifies that the CLI `-v host:container:ro` and `-v host:container:rw` suffixes are
parsed correctly and produce the expected mount behaviour. Runs `pelagos run -v ...:ro`
and asserts that a write inside the container fails (`exit=1`); then runs with `:rw`
and asserts the write succeeds (`exit=0`).

This tests the `run.rs` parser path (distinct from `test_bind_mount_ro` which calls
`with_bind_mount_ro()` directly). Failure means the `rsplit_once(':')` fix that strips
`:ro`/`:rw` from the mount-target path has regressed, causing the suffix to be treated
as part of the filesystem path instead of a mount option.

### `test_cli_device_flag_cdi_resolution`
**Requires:** root, rootfs

Regression test for #513 (NVIDIA GPU passthrough / CDI support on the `pelagos run`
CLI path). Writes a fake CDI spec (`test.pelagos.dev/gpu`) defining a device node, a
driver-library mount, and a spec-level env var, to a temp dir pointed at via
`PELAGOS_CDI_SPEC_DIRS`. Runs `pelagos run --device test.pelagos.dev/gpu=0` (a value
not starting with `/`, so `run.rs` dispatches it to `add_cdi_device()` instead of the
existing host-device-path `add_device()`). Asserts the resolved device node exists,
the resolved mount's contents are visible, and the resolved env var is set inside the
container — the CLI-path counterpart to #512's `test_oci_cdi_device_resolution`.
Failure indicates `add_cdi_device()` in `run.rs` is not resolving CDI device names
passed via `--device`, or not merging one of the three `ContainerEdits` categories
(deviceNodes/mounts/env) into the `Command` before spawn.

### `test_cli_device_flag_cdi_create_symlinks_hook`
**Requires:** root, rootfs

Regression test for #516. Reproduces the real NVIDIA CDI spec shape from the issue's
repro: a `mounts` entry for a versioned driver lib (`libcditest.so.1.2.3`) plus a
`createContainer` hook whose `args` are literally `nvidia-ctk hook create-symlinks
--link A::B --link C::D` — the exact syntax `nvidia-ctk cdi generate` embeds to
recreate the SONAME symlink chain. Before this fix, `pelagos run` resolved the mount
but silently skipped the hook (logged a warning), leaving the unversioned symlink name
missing — mirroring the real bug where `nvidia-smi` failed with "couldn't find
libnvidia-ml.so" despite the versioned file being present. Asserts the two-hop symlink
chain (`libcditest.so` -> `libcditest.so.1` -> `libcditest.so.1.2.3`) resolves to the
mounted file's actual contents when read through the unversioned name, the same way
`dlopen("libnvidia-ml.so")` would. Failure indicates
`CdiHook::create_symlinks_pairs()` in `cdi.rs` is not parsing `--link
TARGET::LINK_PATH` args correctly, or `add_cdi_device()` in `run.rs` is not wiring the
parsed pairs into `with_dev_symlink()`.

### `test_cli_device_flag_cdi_create_symlinks_hook_nvidia_cdi_hook_binary`
**Requires:** root, rootfs

Regression test for #518. Identical to `test_cli_device_flag_cdi_create_symlinks_hook`
except the hook's `path`/`args[0]` is `nvidia-cdi-hook` instead of `nvidia-ctk hook` —
the exact real-world shape from #518's repro on nvidia-container-toolkit 1.17+, which
ships the same `create-symlinks --link A::B` convention under a different binary.
Before this fix, `CdiHook::create_symlinks_pairs()` pattern-matched on
`path == ".../nvidia-ctk"` and silently skipped any other binary name, even though the
args fully describe the same operation — this was the actual root cause of #518 (the
fix for #516 only worked for the older toolkit's binary name). Uses a distinct
container path (`/opt/cdi-hooks2/`) from the sibling `nvidia-ctk` test to avoid
cross-test artifact collisions on the shared, non-ephemeral `alpine-rootfs`. Failure
indicates `create_symlinks_pairs()` regressed back to checking `path` / the invoking
binary's name instead of the `args` shape alone.

### `test_cli_device_flag_cdi_update_ldcache_hook`
**Requires:** root, rootfs

Regression test for #529. The same real-world CDI spec shape as
`test_cli_device_flag_cdi_create_symlinks_hook` ships a *second* `createContainer`
hook right alongside `create-symlinks`: `update-ldcache --folder DIR`, which refreshes
the dynamic linker cache so libraries placed by `create-symlinks` are visible to
dlopen-based resolution (Triton, PyTorch's inductor backend) rather than just a
hardcoded search path (which is why `nvidia-smi` worked but `vllm serve` didn't).
Before this fix, `pelagos run` recognized `create-symlinks` but silently skipped
`update-ldcache` (logged a warning) — libraries were correctly placed and symlinked
but never registered in `/etc/ld.so.cache`. Since the test rootfs has no real
`ldconfig` (musl/Alpine's dynamic linker doesn't use an ld.so.cache), this
bind-mounts a fake `ldconfig` shell script to `/sbin/ldconfig` that records its
invocation args to a host-visible marker file, and asserts it was invoked with
exactly the hook's `--folder` directory. Failure indicates
`CdiHook::update_ldcache_folder()` in `cdi.rs` is not parsing the `--folder` arg, or
`with_ldconfig_folder()` / `add_cdi_device()` are not wiring it through to pre_exec.

### `test_bind_mount_into_dev`
**Requires:** root, rootfs

Bind-mounts a host-side temp file at `/dev/termination-log` inside the container, then
writes to it and reads it back. Also verifies that the written content is visible on the
host-side file. Guards against the regression where user bind mounts were applied BEFORE
the `/dev/` tmpfs setup: the tmpfs would cover the bind mount, making `/dev/termination-log`
appear to not exist. This is the path taken by the Kubernetes CRI kubelet when it passes a
termination log mount for `terminationMessagePath`.

### `test_tmpfs_mount`
**Requires:** root, rootfs

Configures a readonly rootfs via `with_readonly_rootfs(true)` and mounts a tmpfs at
`/tmp` via `with_tmpfs("/tmp", "size=10m,mode=1777")`. Runs `touch /tmp/testfile`.
Verifies that tmpfs can provide a writable island inside an otherwise immutable
container filesystem.

### `test_named_volume`
**Requires:** root, rootfs

Creates a named volume (`Volume::create("testvol")`), mounts it at `/data`, and runs
`echo persistent > /data/file.txt`. After `wait()`, reads `vol.path()/file.txt` on
the host and verifies the content persists. Confirms that named volumes survive
container exit. Cleans up with `Volume::delete("testvol")`.

---

## Phase 5: Cgroups v2 Resource Management Tests

### `test_cgroup_memory_limit`
**Requires:** root, rootfs

Creates a cgroup with `with_cgroup_memory(32MB)` and runs `dd if=/dev/urandom of=/dev/null bs=1M count=64`.
Because `dd` streams data without accumulating RSS, it typically won't OOM, but the
important thing is that the cgroup is created and the container runs under it without
error. Verifies the cgroup setup path works end-to-end.

### `test_cgroup_memory_limit_pid_namespace`
**Requires:** root, rootfs

Regression test for the cgroup race condition when `Namespace::PID` is used. With a PID
namespace, `spawn()` performs a double-fork: an intermediate waiter process (B) forks the
real container process (C). The parent previously set up the cgroup after `spawn()` returned,
creating a window where C ran unconstrained and could exhaust memory before being added to
the cgroup.

This test verifies the fix: the cgroup is now pre-created before fork and the container
process adds its own PID to `cgroup.procs` during pre_exec before exec, eliminating the
race entirely.

Sets `with_cgroup_memory(32MB)` and `with_cgroup_memory_swap(0)` (to prevent swap escape),
uses `with_dev_mount()` for `/dev/zero`, and runs `dd if=/dev/zero of=/tmp/fill bs=1M count=100`
writing 100 MB into a tmpfs. If the memory limit is not enforced, dd completes successfully
(exit 0). A correctly working limit OOM-kills the container (non-zero exit / signal). Failure
would indicate the cgroup setup race has regressed.

### `test_oom_killed_flag_set`
**Requires:** root, rootfs

Verifies the #343 OOM-reporting mechanism: `ExitStatus::oom_killed()` is read from
the cgroup-v2 `memory.events` `oom_kill` counter in `wait()` **before** the cgroup is
torn down. Runs `dd if=/dev/zero of=/tmp/fill bs=1M count=100` against a 16 MB hard
memory limit (`with_cgroup_memory_swap(0)`) so the kernel OOM killer SIGKILLs the
writer, then asserts `status.oom_killed() == true`. A second container that exits
cleanly (`echo hi`) must report `oom_killed() == false`.

Failure of the first assertion would mean the OOM signal was lost (e.g. the counter
was read after teardown removed the cgroup, or the wrong cgroup path was read),
causing the CRI shim to misreport an OOM kill as a generic `Error` instead of
`OOMKilled` — the exact debuggability regression #343 targets. Failure of the second
would mean we falsely flag clean exits as OOM kills.

### `test_cgroup_pids_limit`
**Requires:** root, rootfs

Sets `with_cgroup_pids_limit(4)` and runs a shell loop that forks 10 background
`sleep 2` jobs then calls the `wait` builtin. With `pids.max=4`, at most 3 background
sleeps can start (shell = 1 slot); further forks are denied by the kernel. After 500 ms
the test reads `pids.max` from the cgroup file to assert the limit was applied, then
reads `pids.events` and checks that the `max` counter is greater than zero — kernel
proof that at least one fork was denied. Failure would indicate the pids cgroup was
never applied or the `pids.events` counter was not incremented.

### `test_cgroup_pids_limit_pid_namespace`
**Requires:** root, rootfs

Same enforcement proof as `test_cgroup_pids_limit` but with `Namespace::PID` enabled,
which triggers the double-fork code path. Uses `wait_for_grandchild()` to locate the
real container process (grandchild, PID 1 in the namespace) via
`/proc/{waiter}/task/{waiter}/children`.

Reads `pids.max` from the grandchild's cgroup immediately to assert the limit was
applied to the correct process, then sleeps 200 ms to allow the fork-bomb to run.
ash (as PID 1 in the namespace) exits once a fork fails, taking its children with it;
however the cgroup persists until `child.wait()` so `pids.events` is still readable.
Asserts `pids.events max > 0` — kernel proof the limit was enforced on the container
process even via the double-fork path. Failure would indicate the pre-fork cgroup
race regression.

### `test_cgroup_cpu_quota_pid_namespace`
**Requires:** root, rootfs

Sets `with_cgroup_cpu_quota(50_000, 1_000_000)` (5% CPU) with `Namespace::PID` and
spawns `sleep 3`. Uses `wait_for_grandchild()` to find the real container process,
reads its cgroup path from `/proc/{grandchild}/cgroup`, then reads
`/sys/fs/cgroup/{cg}/cpu.max` from the host. Asserts the file starts with `"50000 "`,
proving the CPU quota was applied to the actual container process (not just the
intermediate waiter). Failure would indicate the cpu quota is either not applied or
applied to the wrong process in the double-fork path.

### `test_cgroup_cpuset_pid_namespace`
**Requires:** root, rootfs

Sets `with_cgroup_cpuset_cpus("0")` and `with_cgroup_cpuset_mems("0")` with
`Namespace::PID` and spawns `sleep 3`. Uses `wait_for_grandchild()` to find the real
container process, then reads `/proc/{grandchild}/status` from the HOST and checks the
`Cpus_allowed_list` field. Asserts it equals `"0"`, proving the cpuset was applied
to the actual container PID via the kernel scheduler. Failure would indicate the
cpuset cgroup was not applied to the grandchild in the double-fork path.

### `test_cgroup_resource_stats_pid_namespace`
**Requires:** root, rootfs

Spawns `sleep 3` with `with_cgroup_memory(32MB)` and `with_cgroup_pids_limit(16)`
plus `Namespace::PID`. After 200 ms, calls `child.resource_stats()` and asserts
`pids_current >= 1`. Verifies that `resource_stats()` can locate and read the cgroup
of the grandchild process in the double-fork path. Failure would indicate the stats
API cannot find the cgroup when a PID namespace is in use.

### `test_cgroup_cpu_shares`
**Requires:** root, rootfs

Sets `with_cgroup_cpu_shares(512)` (writes `cpu.weight`) and runs `echo ok`.
Smoke-tests that CPU weight configuration doesn't interfere with container execution.
Does not verify proportional scheduling behaviour (would need a concurrent reference
process).

### `test_resource_stats`
**Requires:** root, rootfs

Spawns a container with `with_cgroup_memory(128MB)` and `with_cgroup_pids_limit(64)`,
then calls `child.resource_stats()` while the container may still be running.
Verifies the call returns a valid `ResourceStats` struct with `memory_current_bytes`,
`cpu_usage_ns`, and `pids_current` fields (all `u64`, so always ≥ 0).

### `test_cgroup_cleanup`
**Requires:** root, rootfs

Spawns with `with_cgroup_memory(64MB)`, records the child PID, calls `wait()`, then
checks that `/sys/fs/cgroup/pelagos-{pid}` no longer exists. Verifies that
`teardown_cgroup()` deletes the cgroup directory after the container exits.

### `test_cgroup_memory_swap`
**Requires:** root, rootfs

Spawns with `with_cgroup_memory(64MB)` + `with_cgroup_memory_swap(128MB)`. Verifies the
container starts and exits without error. Confirms that `memory.swap.max` is accepted by
the cgroup controller (issue #31).

### `test_cgroup_memory_reservation`
**Requires:** root, rootfs

Spawns with `with_cgroup_memory_reservation(32MB)`. Verifies the container starts and exits
cleanly. Confirms `memory.low` (soft limit) is wired through correctly (issue #31).

### `test_cgroup_cpuset`
**Requires:** root, rootfs

Spawns with `with_cgroup_cpuset_cpus("0")` + `with_cgroup_cpuset_mems("0")`. Verifies no
startup error. Confirms cpuset.cpus/cpuset.mems are applied after cgroup creation (issue #32).

### `test_cgroup_blkio_weight`
**Requires:** root, rootfs

Spawns with `with_cgroup_blkio_weight(100)`. Verifies no error. Confirms the blkio weight
is accepted by the cgroup builder on cgroupv2 via `io.weight` (issue #33).

### `test_cgroup_device_rule`
**Requires:** root, rootfs

Spawns with two device cgroup rules (allow-all + deny-console). On cgroupv2 these are
gracefully skipped without error since the devices controller uses eBPF, not
`devices.allow/deny`. Verifies no container startup failure (issue #34).

### `test_cgroup_net_classid`
**Requires:** root, rootfs

Spawns with `with_cgroup_net_classid(0x10001)`. On cgroupv2 `net_cls` is unavailable;
verifies it is silently skipped without error (issue #35).

---

## Phase 6: Native Networking Tests

### `test_loopback_network` — N1
**Requires:** root, rootfs

Calls `with_network(NetworkMode::Loopback)`. Inside `pre_exec`, after
`unshare(CLONE_NEWNET)`, `bring_up_loopback()` uses `ioctl(SIOCSIFFLAGS)` to set
`IFF_UP` on `lo`. Runs `ip addr show lo | grep -q '127.0.0.1'` inside the container.
Verifies that loopback is up with its standard address in an isolated net namespace.

### `test_bridge_network_ip` — N2
**Requires:** root, rootfs

Calls `with_network(NetworkMode::Bridge)`. `setup_bridge_network()` runs before fork,
creating a named netns (`rem-{pid}-{n}`), a veth pair, assigning `172.19.0.x/24` to
`eth0`, and attaching the host-side veth to `pelagos0`. The child joins the netns via
`setns()` in `pre_exec`. Runs `ip addr show eth0 | grep -q '172.19.0'` and verifies
`BRIDGE_IP_OK` — confirming the container sees its assigned IP from the first
instruction (no polling needed because setup is pre-fork).

### `test_bridge_network_veth_exists` — N2
**Requires:** root, rootfs

Spawns a bridge container running `sleep 2`. While it sleeps, queries
`ip link show {veth_name}` on the host (using `child.veth_name()` to get the
`vh-{hash}` interface name). Verifies the host-side veth exists while the container
is alive.

### `test_bridge_network_cleanup` — N2
**Requires:** root, rootfs

Spawns a bridge container with `ash -c "exit 0"` (exits immediately). Captures the
veth name before `wait()`, then calls `wait()`, then runs `ip link show {veth_name}`.
Verifies the veth is gone — `teardown_network()` calls `ip link del` in `Child::wait()`.
The immediate exit is safe because `setup_bridge_network()` runs before fork, so
there is no race between container startup and network setup.

### `test_bridge_netns_cleanup` — N2
**Requires:** root, rootfs

Spawns a bridge container with `exit 0`. Captures the named netns name from
`child.netns_name()` and verifies `/run/netns/{ns_name}` exists before `wait()`.
After `wait()`, verifies the path is gone. Closes a gap left by
`test_bridge_network_cleanup`, which only checks the veth — this test confirms
`ip netns del` in `teardown_network()` also runs successfully.

### `test_bridge_loopback_up` — N2
**Requires:** root, rootfs

Runs `ip addr show lo | grep -q '127.0.0.1'` inside a bridge-mode container.
Verifies that `lo` is up with `127.0.0.1` in addition to `eth0`. Loopback in bridge
mode is configured by `setup_bridge_network()` via
`ip -n {ns_name} link set lo up` before fork — different from Loopback mode which
uses an in-process `ioctl`.

### `test_bridge_gateway_reachable` — N2
**Requires:** root, rootfs

Runs `ping -c 1 -W 2 172.19.0.1` inside a bridge-mode container. Verifies actual
layer-3 connectivity: ICMP echo traverses `eth0` → veth pair → `pelagos0` bridge →
host, which replies with `172.19.0.1`. This is the only test that exercises a real
packet flowing through the full network stack, catching problems like missing ARP,
misconfigured routes, or a veth not attached to the bridge.

### `test_bridge_concurrent_spawn` — N2
**Requires:** root, rootfs

Spawns two bridge containers from separate threads simultaneously. Each thread builds
a `Command`, calls `spawn()`, and collects output entirely within the thread (no
non-`Send` types cross thread boundaries). Each container runs
`ip addr show eth0 | grep -m1 'inet ' | awk '{print $2}'` and emits its assigned IP.

Asserts:
- Both IPs are non-empty and in the `172.19.0.x/24` range
- The two IPs differ (`assert_ne!`)

Exercises the `flock(LOCK_EX)` IPAM lock (concurrent writes to `/run/pelagos/next_ip`)
and the `AtomicU32` namespace-name counter under real concurrency.

---

## Phase 6 N3 — NAT / MASQUERADE Tests

These three tests share a global `NAT_TEST_LOCK` mutex so they run serially.
All three check the nftables refcount state via `nft list table ip pelagos`,
which is global per-host state. Running them concurrently would cause spurious
failures when one test's container exits and sees a non-zero refcount left by a
sibling's still-running container.

### `test_nat_rule_added` — N3
**Requires:** root, rootfs

Spawns a bridge+NAT container running `sleep 2`. While it sleeps, runs
`nft list table ip pelagos` on the host and asserts exit 0. Failure would
indicate that `enable_nat()` did not install the MASQUERADE rule set, or that
`nft` is not available on the host.

### `test_nat_cleanup` — N3
**Requires:** root, rootfs

Resets any leftover NAT refcount/nftables state (from crashed prior test runs),
then spawns a bridge+NAT container with `ash -c "exit 0"` (exits immediately).
After `wait()`, runs `nft list table ip pelagos-pelagos0` and asserts non-zero
exit. Failure would indicate that `disable_nat()` did not remove the nftables
table (refcount not decremented to zero, or `nft delete table` failed silently).

### `test_nat_refcount` — N3
**Requires:** root, rootfs

Spawns two bridge+NAT containers: A (`sleep 2`) and B (`sleep 4`). Waits for A,
then asserts `nft list table ip pelagos` exits 0 (B still running — refcount ≥ 1).
Waits for B, then asserts it exits non-zero (refcount hits 0, table removed).
Failure would indicate the reference-counting logic in `enable_nat` /
`disable_nat` is incorrect — either decrementing too eagerly (table gone while B
runs) or not decrementing at all (table present after both exit).

### `test_nat_iptables_forward_rules` — N3
**Requires:** root, rootfs
**Skipped on:** systems without `ip filter` table (no iptables-nft installed)

Spawns a bridge+NAT container running `sleep 3`. While it sleeps, asserts that
the nft compat chain `ip filter pelagos-pelagos0-fwd` exists and that a jump
rule for it is present in `ip filter FORWARD`. After `wait()`, asserts the
chain is gone.

On hosts with UFW or Docker, the iptables-nft chain `ip filter FORWARD` has
`policy drop`. An nft `accept` verdict in one base chain does not prevent
subsequent base chains from running, so pelagos writes accept rules directly
into `ip filter FORWARD` via a named jump chain (`pelagos-<net>-fwd`). This
ensures TCP/UDP flows when ICMP would work without the fix.

Failure indicates `enable_nat()` is not adding the compat rules, or
`disable_nat()` is not cleaning them up.

---

## Phase 6 N4 — Port Mapping Tests

These three tests share the `#[serial(nat)]` key with the N3 tests (port-forward
rules live in the same `table ip pelagos`). All three use dedicated port numbers
(18080–18083) to avoid collision with real services on the host.

### `test_port_forward_rule_added` — N4
**Requires:** root, rootfs

Spawns a bridge+NAT container with `with_port_forward(18080, 80)` running `sleep 2`.
While it sleeps, runs `nft list chain ip pelagos prerouting` and asserts exit 0 and
that the output contains `dport 18080`. Failure would indicate that
`enable_port_forwards()` did not install the DNAT rule, or that the prerouting chain
was not created.

### `test_port_forward_cleanup` — N4
**Requires:** root, rootfs

Spawns a bridge+NAT container with `with_port_forward(18081, 80)` that exits
immediately (`ash -c "exit 0"`). After `wait()`, runs `nft list table ip pelagos`
and asserts non-zero exit (table gone). Failure would indicate that
`disable_port_forwards()` did not clean up nftables state, or that the port-forwards
state file was not cleared.

### `test_port_forward_independent_teardown` — N4
**Requires:** root, rootfs

Spawns A (`sleep 2`, port 18082→80) and B (`sleep 4`, port 18083→80), both with NAT.
Waits for A, then checks: prerouting chain still exists, A's rule (`dport 18082`)
is gone, B's rule (`dport 18083`) is still present. Waits for B, then asserts the
table is fully removed. Failure would indicate that `disable_port_forwards()` either
removed the wrong entries, failed to rebuild the prerouting chain from survivors, or
deleted the table prematurely while B was still running.

---

## Phase 6 N5 — DNS Tests

### `test_dns_resolv_conf` — N5
**Requires:** root, rootfs

Spawns a bridge+NAT container with `with_dns(&["1.1.1.1", "8.8.8.8"])` that runs
`cat /etc/resolv.conf` and captures stdout. Asserts the output contains both
`nameserver 1.1.1.1` and `nameserver 8.8.8.8`. Failure would indicate that the
per-container temp resolv.conf was not created, the bind mount over
`effective_root/etc/resolv.conf` failed, or the content was incorrect.
This test does not perform a live DNS lookup — it only verifies the file is visible
and correct inside the container. The shared Alpine rootfs is never modified.

---

## End-to-End Traffic Tests

These tests go beyond rule/config existence checks and verify that real packets
flow through the networking stack. They were added after discovering that nftables
rules can exist while iptables FORWARD policy DROP silently blocks TCP/UDP.

### `test_port_forward_end_to_end` — N4
**Requires:** root, rootfs, `nc` on host

Container A runs `echo HELLO_FROM_CONTAINER | nc -l -p 80` with
`with_port_forward(19090, 80)`. A temporary external network namespace
(`pf-test-client`) is created with its own veth pair to the host on
10.99.0.0/24, simulating a real external client. From that namespace,
`nc -w 2 10.99.0.1 19090` connects to the host on the forwarded port.
The traffic arrives on the `pf-test-h` veth, goes through nftables PREROUTING
(DNAT → container IP:80), then gets forwarded through the bridge to A.

Note: DNAT prerouting rules only apply to traffic arriving from external
interfaces, not locally-originated host packets (which go through OUTPUT) and
not bridge-internal traffic (hairpin routing issues). So this test creates a
separate network namespace as the client rather than connecting from the host
or from another bridge container.

Unlike `test_port_forward_rule_added` (which only checks the nftables rule string),
this proves the full DNAT path works: external traffic → nftables prerouting → DNAT →
FORWARD → bridge → container netns → container process → response back via conntrack.

### `test_udp_port_forward_rule_added` — N4-UDP
**Requires:** root, rootfs

Spawns a bridge+NAT container with `with_port_forward_udp(19095, 5000)`.
After 200 ms, queries nftables (`nft list chain ip pelagos-pelagos0 prerouting`)
and asserts the chain contains `udp dport 19095 dnat to <IP>:5000` and does NOT
contain `tcp dport 19095` (UDP-only mappings must not generate TCP rules).

Failure indicates UDP port mappings are silently ignored or the wrong nft protocol
token is emitted.  Container is SIGKILLed after the nftables check.

### `test_both_port_forward_rule_added` — N4-UDP
**Requires:** root, rootfs

Spawns a bridge+NAT container with `with_port_forward_both(19096, 53)`.
After 200 ms, queries nftables and asserts the prerouting chain contains BOTH
`tcp dport 19096 dnat to <IP>:53` AND `udp dport 19096 dnat to <IP>:53`.

Failure indicates the `Both` variant does not generate the two required rules,
which would break dual-protocol services (e.g. DNS, QUIC/HTTP3).

### `test_udp_proxy_threads_joined_on_teardown` — N4-UDP
**Requires:** root, rootfs

Starts a container with `with_port_forward_udp(19097, 5000)` and verifies:
1. While running: `UdpSocket::bind(127.0.0.1:19097)` fails (proxy holds the port).
2. After `SIGKILL` + `child.wait()`: the same bind succeeds (proxy thread was joined,
   inbound socket is closed, port is released).

This directly tests that `teardown_network` joins the per-port UDP proxy threads
(via `proxy_udp_threads.drain(..)` + `handle.join()`). Without the join, the
thread keeps the socket open and the port remains unavailable for a short window,
causing the test to fail.

### `test_bridge_cleanup_after_sigkill` — N2+N3
**Requires:** root, rootfs

Spawns a bridge+NAT container (`sleep 60`), records veth name, netns name, and
(on iptables-nft systems) verifies the nft compat chain `pelagos-pelagos0-fwd`
exists in `ip filter`. Then SIGKILLs the container and calls `wait()`. Asserts
all resource types are cleaned up: veth pair, named netns, nftables table, and
the iptables-nft compat chain.

All other cleanup tests use normal container exit. This catches teardown bugs that
only manifest when the container process dies unexpectedly — e.g. if `wait()` skips
`teardown_network()` or `disable_nat()` when the child was killed.

### `test_nat_end_to_end_tcp` — N3
**Requires:** root, rootfs, outbound internet

Spawns a bridge+NAT+DNS container that sends a raw `HEAD /` to `1.1.1.1:80` with
busybox `nc` and asserts exit 0 **and** an `HTTP/1.` reply on stdout. (It used to run
`wget --spider http://1.1.1.1/`; that URL answers `301 -> https://1.1.1.1/`, wget
followed it into TLS and certificate verification failed inside the minimal rootfs —
the most frequent random CI failure. The probe is deliberately TLS- and
redirect-free: all it must show is that TCP flows out through MASQUERADE and a reply
comes back.) Skips gracefully if the host has no outbound internet (checked via
host-side `ping -c1 -W2 1.1.1.1`).

This is the true end-to-end NAT test — TCP packets flow from the container through
MASQUERADE to the public internet and back. Existing NAT tests only verify that
nftables/iptables rules exist. Follows the same skip-if-no-internet pattern as
`test_pasta_connectivity`.

---

## IPv6 Dual-Stack Tests (`mod ipv6`)

### `test_ipv6_container_gets_address`
**Requires:** root, rootfs

Spawns a bridge-networked container and runs `ip -6 addr show eth0 | grep -q 'fd'` inside
it. Asserts the output contains `IPV6_OK`. Failure means the container did not receive a
ULA IPv6 address (fd-prefix) from `setup_ipv6_container`, indicating the IPv6 bridge
configuration, IPAM counter, or `ip -6 addr add` failed.

Does **not** require host IPv6 internet connectivity — purely tests local bridge
configuration.

### `test_ipv6_outbound_nat`
**Requires:** root, rootfs, host IPv6 internet connectivity

Spawns a container with `with_network(Bridge)` + `with_nat()` and runs `ping6` to
`2606:4700:4700::1111` (Cloudflare's public IPv6 resolver). Asserts `NAT6_OK` appears
in output. Skipped if the host cannot reach that address (`ping6 -c1 -W2`).

Failure means NAT66 (nftables `ip6 table` MASQUERADE rule) is not routing outbound IPv6
packets from ULA space to the internet, or the container's IPv6 default route is missing.

### `test_ipv6_port_forward_localhost`
**Requires:** root, rootfs

Spawns a container with a port forward (`host 19093 → container 9080`) that runs an nc
server echoing `HELLO_IPV6`. Connects to `[::1]:19093` from the host using `TcpStream`
and asserts the response contains `HELLO_IPV6`.

Failure means the IPv6 localhost proxy (`tcp_accept_loop_v6` binding `[::1]:host_port`)
is not running, the IPv6 DNAT prerouting rule is missing, or the `[::1]` loopback TCP
relay is not correctly forwarding to the container's IPv4 address.

Does **not** require host IPv6 internet connectivity — tests the localhost proxy only.

---

## Configurable Subnet Tests (`mod config_subnet`)

### `test_ensure_network_custom_alloc_pool`
**Requires:** nothing (no root, no rootfs — pure library API)

Calls `ensure_network` twice with a custom `/16` pool (`10.202.0.0/16`) using distinct
names. Asserts both get addresses within that pool and that they receive different /24
blocks. Failure means the auto-allocation logic is ignoring the pool parameter or
assigning overlapping subnets.

### `test_config_loaded_from_xdg`
**Requires:** nothing

Writes a config TOML to a temp `$XDG_CONFIG_HOME/pelagos/config.toml` and calls
`PelagosConfig::load()`. Asserts both `default_subnet` and `auto_alloc_pool` match the
written values. Failure means the TOML parser or XDG path resolution is broken.

### `test_network_create_auto_alloc`
**Requires:** root

Runs `pelagos network create cfg-auto-net --alloc-from 10.203.0.0/16` and asserts the
printed subnet is within `10.203.x.x`. Failure means the `--alloc-from` CLI flag is not
being passed to `ensure_network`, or `ensure_network`'s pool selection is wrong.

### `test_default_subnet_bootstrap`
**Requires:** root, rootfs

Temporarily removes `pelagos0`'s `config.json`, calls `bootstrap_default_network` with
`10.201.0.0/24`, then spawns a bridge container and asserts `eth0` has a `10.201.0.x`
address. Restores the original config after. Failure means `bootstrap_default_network`
is ignoring the override or the container's IP allocation is not reading the new
`NetworkDef`.

---

## Overlay Filesystem Tests

### `test_overlay_writes_to_upper`
**Requires:** root, rootfs

Creates temporary `upper` and `work` directories. Spawns a container with
`with_overlay(upper, work)` that writes `echo hello > /newfile`. After `wait()`:
asserts that `lower_dir/newfile` does **not** exist (lower layer is untouched),
and that `upper_dir/newfile` contains `"hello\n"`. Failure would indicate that
writes inside an overlay container are reaching the lower layer instead of the
upper layer — overlayfs copy-on-write is broken or the overlay was not mounted.

### `test_overlay_with_volume`
**Requires:** root, rootfs

Spawns a container with both `with_overlay(upper, work)` and
`with_volume(&vol, "/data")`. The container writes to the volume (`/data/vol_file.txt`)
and to a regular path (`/overlay_file.txt`). After `wait()`: asserts that the volume
file persists on the host, the regular write lands in the overlay upper dir (not the
rootfs), and the volume write does **not** appear in the overlay upper dir. Failure
would indicate that volume bind mounts are not correctly layered on top of the overlay
merged view, or that volume writes are leaking into the overlay upper directory.

### `test_overlay_default_on_disk`
**Requires:** root, rootfs

Spawns an image-layer container (`with_image_layers`) with the **default** overlay mode,
then checks the overlay merged dir's parent (the `overlay-<pid>-<n>` scratch base).
Asserts it lives under `paths::scratch_root()` (the disk-backed `/var/lib/pelagos/scratch`)
and **not** under `paths::runtime_dir()` (the `/run` tmpfs). Skips if `PELAGOS_OVERLAY_*`
is set (an override would move the location). Guards the #427 fix: the container's writable
layer is now bounded by disk, not RAM, so it can't OOM the node and large writes (builds)
aren't capped at the tmpfs size. Failure means the overlay default regressed back onto the
RAM tmpfs, reintroducing the cap.

### `test_overlay_tmpfs_optin`
**Requires:** root, rootfs

Same as above but with `with_overlay_tmpfs(true)` (the `--overlay-tmpfs` flag /
`PELAGOS_OVERLAY_TMPFS=1` opt-in). Asserts the overlay scratch lands back under
`paths::runtime_dir()` (the `/run` tmpfs). Failure means the tmpfs opt-in is broken — users
can no longer choose the fast, RAM-backed, auto-cleaned overlay for small ephemeral containers.

### `test_nested_build_spawn_without_cap_sys_admin`
**Requires:** root, rootfs

Reproduces #426 (`pelagos build` RUN steps failing when pelagos runs nested inside
a container/pod). On a **dedicated thread** — because capabilities are per-thread —
it drops `CAP_SYS_ADMIN` from the calling thread, then spawns an overlay + `/proc`
container exactly like a build RUN step (`with_image_layers` + `UTS|IPC|PID` +
`with_proc_mount`). Asserts the spawn **succeeds**, the container exits 0, its
`/proc/self/status` is readable, and only a handful of PIDs are visible (a private
PID namespace, not the host's `/proc`).

What a failure indicates: pelagos is back to deciding "do I need a user namespace?"
from `getuid() != 0` alone — a capless uid-0 process (a k8s pod) then takes the
direct-`unshare` path and gets EPERM, so `.spawn()` panics. Or the `/proc` stash
that unblocks a fresh procfs mount in a nested user namespace regressed, so `/proc`
is missing/inherited. Either breaks in-cluster (in-pod) `pelagos build`.

### `test_nested_build_overlay_copyup_unmapped_gid`
**Requires:** root, rootfs

Reproduces #432 (nested `pelagos build` RUN steps could not create files inside
image directories owned by a **non-root uid/gid**). On a **dedicated thread** it
drops `CAP_SYS_ADMIN` (entering the nested/in-pod path), builds an overlay whose
lower layer contains a directory owned by gid 983 (mirroring rust's
`/usr/local/cargo`), then runs a container that creates a file inside it —
forcing overlayfs to copy the directory up. Asserts the container exits 0 and
prints `CREATED`.

What a failure indicates: the nested user namespace has regressed to mapping a
single id (`0→0`). overlayfs copy-up must preserve the lower directory's
ownership onto the new upper file, but an id unmapped in the namespace cannot be
represented, so the create fails with `EOVERFLOW` — the exact failure that made
`cargo build` (and any tool writing under a non-root-owned image dir) fail
in-pod with the misleading "failed to acquire package cache lock: Value too
large for defined data type". The fix identity-maps the whole id space in the
nested uid-0 case (CAP_SETUID/CAP_SETGID are still held). Most meaningful on a
native-overlay backend (ext4/xfs); fuse-overlayfs fallbacks copy up differently
but the create must still succeed.

### `test_nested_build_setgroups_allowed`
**Requires:** root, rootfs

Reproduces #434 (nested build's user namespace set `setgroups=deny`, breaking
`apt` and any privilege-dropping tool). On a **dedicated thread** it drops
`CAP_SYS_ADMIN` (nested/in-pod path), spawns an overlay container, and reads
`/proc/self/setgroups` — asserting it is **`allow`**.

What a failure indicates: the parent id-map writer denied setgroups again. Because
the root parent holds `CAP_SETGID` it can write the gid_map while setgroups stays
`allow` (as Docker/Podman/runc do for range-mapped build user namespaces); denying
it makes `setgroups(2)` inside the container return EPERM, so e.g. `apt-get install`
dies with "Method http has died". Backend-independent (about the id-map, not the
overlay), so it holds on both native-overlay and fuse-overlayfs hosts.

### `test_build_network_host_shares_parent_netns`
**Requires:** root, rootfs, host with ≥2 network interfaces

Verifies #430: `pelagos build --network host` maps to `NetworkMode::None`, which
shares the parent's network namespace (no new netns) — the mode that lets an
in-pod build reach the internet via the pod's network. Spawns a container with
`NetworkMode::None` and asserts its `/proc/net/dev` interface set equals the
host's; then spawns one with `NetworkMode::Loopback` and asserts it sees only
`lo`. `/proc/net/dev` is per-netns, so this directly proves shared-vs-isolated.

A failure means `host` no longer inherits the parent network (or `Loopback`
stopped isolating) — either breaks in-pod `pelagos build` internet access.

### `test_overlay_lower_unchanged`
**Requires:** root, rootfs

Creates temporary `upper` and `work` directories. Records the original content of
`lower_dir/etc/hostname`, then spawns a container that runs
`echo modified > /etc/hostname`. After `wait()`: asserts that `lower_dir/etc/hostname`
is unchanged (same content as before), and that `upper_dir/etc/hostname` contains
`"modified\n"`. Failure would indicate that modifying an existing lower-layer file
writes through to the lower directory instead of producing a copy-on-write in the
upper layer.

### `test_overlay_merged_cleanup`
**Requires:** root, rootfs

Spawns a container with `with_overlay(upper, work)` that runs `true` (exits
immediately). Records the specific merged dir path via `child.overlay_merged_dir()`
before calling `wait()`. After `wait()`: asserts that neither the merged dir nor its
parent (`/run/pelagos/overlay-{pid}-{n}/`) exist. Failure would indicate that `wait()`
failed to call `remove_dir` on the merged directory and its parent, leaving stale
directories on the host. The test checks the specific path rather than scanning the
whole directory to avoid false failures from other overlay tests running in parallel.

---

## OCI Lifecycle Tests

These tests exercise the five OCI Runtime Spec v1.0.2 subcommands (`create`, `start`,
`state`, `kill`, `delete`) via the `pelagos` binary. They use minimal OCI bundles with
`rootfs/` symlinked to the Alpine rootfs and inline `config.json`.

### `test_oci_create_start_state`
**Requires:** root, rootfs

Writes a minimal `config.json` running `sleep 2`. Runs `pelagos create`, asserts
`pelagos state` returns `"created"`. Runs `pelagos start`, asserts `"running"`. Polls
until the process exits, asserts `"stopped"`. Runs `pelagos delete`, asserts the state
dir is gone. Failure indicates broken create/start synchronization, incorrect
state.json transitions, or wrong liveness detection via `kill(pid, 0)`.

### `test_oci_kill`
**Requires:** root, rootfs

Spawns a long-running container (`sleep 60`), starts it, then sends `SIGKILL` via
`pelagos kill` and polls until `pelagos state` reports `"stopped"`. Uses SIGKILL because
the container is PID 1 in a PID namespace — the kernel drops unhandled signals (like
SIGTERM) for namespace-init processes. Failure indicates that `cmd_kill` is not finding
the correct host-visible PID, or that liveness detection does not detect the exit.

### `test_oci_delete_cleanup`
**Requires:** root, rootfs

Runs `/bin/true` through the full create→start→wait-for-stopped lifecycle, records
the state dir path, runs `pelagos delete`, and asserts the directory is removed. Failure
indicates `cmd_delete` is not calling `remove_dir_all`, or is checking liveness
incorrectly and refusing to delete a stopped container.

### `test_oci_state_dir_stable_until_delete`
**Requires:** root, rootfs

Starts `/bin/true`, waits 200ms for it to exit, then asserts: (1) the state directory
still exists, and (2) `pelagos state` returns `"stopped"` without error. Then calls
`pelagos delete` and verifies the state dir is removed.

Verifies the OCI spec requirement that `stopped` is a stable inspectable state owned by
the runtime until `pelagos delete` — not cleaned up automatically on process exit. An
orchestrator queries `pelagos state` after observing process exit, before calling delete.
Failure indicates the runtime is removing state too early (issue #37 / #40).

### `test_oci_kill_short_lived`
**Requires:** root, rootfs

Starts `/bin/true`, waits 200ms (process exits), then calls `pelagos kill SIGKILL`
*without* first calling `pelagos state`. Asserts kill returns success.

This is the `pidfile.t` scenario: the container process is gone but `state.json` still
says `"running"` (cmd_state hasn't been called). `cmd_kill` must succeed — it gates only
on `state.json` status, not process liveness, and treats `ESRCH` as success (process died
concurrently). Failure indicates cmd_kill is incorrectly checking liveness (issue #37 / #41).

### `test_oci_kill_stopped_fails`
**Requires:** root, rootfs

Starts `/bin/true`, waits 200ms, calls `pelagos state` (which writes `"stopped"` to
`state.json`), then asserts `pelagos kill SIGKILL` returns an error.

This is the `kill.t test 4` scenario: once `cmd_state` has persisted `"stopped"` to disk,
subsequent kill attempts must fail per the OCI spec. Failure indicates either `cmd_state`
is not persisting the stopped status (issue #37 / #40), or `cmd_kill` is not reading it
(issue #37 / #41).

### `test_oci_pid_start_time`
**Requires:** root, rootfs (integration portion); unit assertions run without root

Two-part test.

**Unit (no root required):**
- Calls `read_pid_start_time(self)` and asserts it returns `Some(>0)`.
- Asserts that two successive calls return the same value (stability).
- Asserts that `read_pid_start_time(i32::MAX)` returns `None` (non-existent PID).

**Integration (root + rootfs):**
- Creates a `sleep 30` container, runs `create` + `start`.
- Reads `state.json` directly and asserts `pidStartTime` is present and non-zero.
- Reads `/proc/<pid>/stat` directly via `read_pid_start_time()` and asserts it
  equals the stored value.

Failure indicates `pid_start_time` is not being written to `state.json` at create
time, or that `read_pid_start_time()` is parsing `/proc/pid/stat` field 22 incorrectly.
This is the foundation of the PID reuse detection fallback path in `cmd_state` and
`cmd_kill` (issue #37; pidfd-based primary path implemented in issue #44).

### `test_oci_pidfd_mgmt_socket`
**Requires:** root, rootfs, Linux ≥ 5.3

After `create` + `start` of a `sleep 30` container, asserts that:
- `mgmt.sock` exists under `/run/pelagos/<id>/` (shim created it).
- Connecting to `mgmt.sock` and calling `recvmsg(SCM_RIGHTS)` yields a valid pidfd (≥ 0).
- `is_pidfd_alive(pidfd)` returns `true` while the container is running.
- After `pelagos kill SIGKILL`, `is_pidfd_alive` transitions to `false` within 5 s.

Failure indicates the shim failed to call `pidfd_open(2)` (kernel < 5.3 would skip it
silently; a failure here means the mgmt loop exited early or the socket was never
created), `send_fd_on_socket` is broken, or `is_pidfd_alive` misreads the poll result.
This is the primary test for issue #44.

### `test_oci_pidfd_state_liveness`
**Requires:** root, rootfs, Linux ≥ 5.3

Runs a `true` container (exits immediately after start).  Polls `pelagos state` in a
loop (100 ms intervals, 5 s timeout) and asserts it reaches `"stopped"`.

Failure indicates that `cmd_state`'s pidfd-based liveness path (or its starttime
fallback) fails to detect container exit — either `try_get_pidfd_from_shim` never
finds a valid pidfd, `is_pidfd_alive` always returns `true`, or the fallback
`kill(pid,0)` path is broken.  Complements `test_oci_create_start_state` which
tests a longer-lived (`sleep 2`) container lifecycle.

### `test_oci_bundle_mounts`
**Requires:** root, rootfs

Creates a `config.json` with a `tmpfs` mount at `/scratch` and a process that writes
to `/scratch/test.txt`. Runs the full create→start→stopped lifecycle and asserts that
`pelagos delete` succeeds. Failure indicates that OCI `mounts` entries are not being
applied from `config.json`, or that tmpfs mount handling in `build_command()` is broken.

### `test_oci_cdi_device_resolution`
**Requires:** root, rootfs

Regression test for #512 (NVIDIA GPU passthrough / CDI support). Writes a fake CDI
spec (`test.pelagos.dev/gpu`) defining a device node, a driver-library mount, and a
spec-level env var, to a temp directory pointed at via `PELAGOS_CDI_SPEC_DIRS`. The
bundle's `config.json` requests the device only via a `cdi.k8s.io/`-prefixed
annotation (`cdi.k8s.io/test-claim: test.pelagos.dev/gpu=0`) — it does not list the
device node, mount, or env var directly. The container writes proof of each resolved
edit to a host-visible bind mount and the test asserts all three are present:
`/dev/cditest0` exists, the driver file's contents are visible at the CDI-specified
mount destination, and the CDI-specified env var is in the process environment.
Failure indicates `apply_cdi_devices()` in `oci.rs` is not parsing CDI spec files, not
resolving the requested device name against the registry, or not merging one of the
three `ContainerEdits` categories (deviceNodes / mounts / env) into the OCI config
before spawn.

### `test_oci_capabilities`
**Requires:** root, rootfs

Creates a `config.json` with `process.capabilities` specifying only `CAP_CHOWN` in
the bounding and effective sets. The container runs `/usr/bin/id` and must exit
successfully. Asserts the full create→start→stopped lifecycle completes cleanly.
Failure indicates that OCI `process.capabilities` parsing or the
`with_capabilities()` wiring in `build_command()` is broken.

### `test_oci_masked_readonly_paths`
**Requires:** root, rootfs

Creates a `config.json` with `linux.maskedPaths: ["/proc/kcore"]` and
`linux.readonlyPaths: ["/sys/kernel"]`. The container verifies:
- `/proc/kcore` is masked (bind-mounted `/dev/null` → zero bytes readable)
- `/sys/kernel` is read-only (`touch /sys/kernel/test` is denied)

The shell command exits 0 only if both checks pass. Asserts the full lifecycle
completes cleanly. Failure indicates that `linux.maskedPaths` or
`linux.readonlyPaths` from OCI config are not being applied, or the wiring
into `with_masked_paths()` / `with_readonly_paths()` in `build_command()` is broken.

### `test_oci_resources`
**Requires:** root, rootfs

Creates a `config.json` with `linux.resources` setting a 64 MiB memory limit and a PID
limit of 50. The container reads `/sys/fs/cgroup/memory.max` and `/sys/fs/cgroup/pids.max`.
Failure indicates that `linux.resources` parsing from OCI config or the wiring into
`with_cgroup_memory()` / `with_cgroup_pids_limit()` is broken.

### `test_oci_resources_extended`
**Requires:** root, rootfs

Creates an OCI bundle with the full extended `linux.resources` set: `memory.swap`,
`memory.reservation`, `cpu.cpus/mems`, `blockIO.weight`, `linux.resources.devices`, and
`linux.resources.network`. Runs `exit 0` inside the container. Failure indicates a parsing
or `build_command()` wiring bug for any of the extended resource fields introduced in
epic #29 (issues #31–#35). On cgroupv2-only systems, device and network cgroup rules are
gracefully skipped; the test still verifies no startup error occurs.

### `test_oci_rlimits`
**Requires:** root, rootfs

Creates a `config.json` with `process.rlimits` capping `RLIMIT_NOFILE` to 128. The container
runs `ulimit -n` (exits 0 if the limit is accepted). Failure indicates that `process.rlimits`
parsing or the wiring into `with_rlimit()` in `build_command()` is broken.

### `test_oci_sysctl`
**Requires:** root, rootfs

Creates a `config.json` with `linux.sysctl: {"kernel.domainname": "testdomain.local"}`. The
container greps for that value in `/proc/sys/kernel/domainname`. The sysctl is set in the
private UTS namespace so it doesn't affect the host. Failure indicates that `linux.sysctl`
parsing or the `with_sysctl()` / pre_exec write to `/proc/sys/` is broken.

### `test_oci_hooks`
**Requires:** root, rootfs

Creates a `config.json` with a `prestart` hook that touches a sentinel file, and a `poststop`
hook that touches a different sentinel file. Asserts the prestart sentinel exists after
`pelagos create` and the poststop sentinel exists after `pelagos delete`. Failure indicates
that OCI `hooks` parsing or the `run_hooks()` placement in `cmd_create()` / `cmd_delete()`
is broken.

### `test_oci_seccomp`
**Requires:** root, rootfs

Creates a `config.json` with `linux.seccomp` using a default-allow policy that denies only
`ptrace`, `personality`, and `bpf`. The container runs `/bin/echo hello` which must succeed.
Failure indicates that `linux.seccomp` parsing from OCI config, the `filter_from_oci()`
function in `src/seccomp.rs`, or the `with_seccomp_program()` wiring is broken.

### `test_oci_seccomp_args`
**Requires:** root (no rootfs required — compiles a static binary at test time)

Builds a seccomp filter via `filter_from_oci` with an argument condition: `defaultAction=ALLOW`,
but block `socket` when `arg[0] == 16` (AF_NETLINK). Compiles a tiny static C binary at test
time that calls both `socket(AF_INET, ...)` and `socket(AF_NETLINK, ...)` and prints
`INET_OK`/`NETLINK_OK` or `INET_FAIL`/`NETLINK_FAIL`. Runs the binary in two containers:
one without any seccomp (both sockets must succeed), one with the arg-filtered filter
(AF_INET must succeed, AF_NETLINK must be blocked). Failure indicates that `OciSyscallArg`
→ `SeccompCondition` translation in `filter_from_oci` is broken or seccompiler arg
conditions are mis-wired.

### `test_oci_seccomp_errno_ret`
**Requires:** root (no rootfs required — compiles a static binary at test time)

Verifies that `errnoRet` and `SCMP_ACT_ENOSYS` are honoured at the kernel level. Compiles
a static binary that calls `personality(0xffffffff)` and prints `ERRNO:<n>`. Runs it under
three seccomp policies:

- `SCMP_ACT_ERRNO` with `errnoRet: 38` → must return errno 38 (ENOSYS), not 1 (EPERM)
- `SCMP_ACT_ERRNO` without `errnoRet` → must return errno 1 (EPERM, default)
- `SCMP_ACT_ENOSYS` action → must return errno 38 regardless of `errnoRet` field

Failure indicates `oci_action_to_seccomp` is ignoring the `errno_ret` parameter or
`SCMP_ACT_ENOSYS` is incorrectly mapped to EPERM instead of ENOSYS.

### `test_oci_seccomp_args_operators`
**Requires:** root (no rootfs required — compiles a static binary at test time)

Runtime-verifies the seccomp arg condition operators and combination semantics that
`test_oci_seccomp_args` does not cover. Compiles one static C binary that calls
`socket(AF_INET)`, `socket(AF_INET, SOCK_STREAM|SOCK_NONBLOCK)`, `socket(AF_INET6)`,
and `socket(AF_NETLINK)`. Runs it four times with different seccomp policies:

- **NE**: block `socket` when `arg[0] != AF_INET(2)` — verifies `SCMP_CMP_NE` BPF emission
  allows AF_INET and blocks AF_INET6 and AF_NETLINK.
- **MASKED_EQ**: block `socket` when `(arg[1] & 0x800) == 0x800` (SOCK_NONBLOCK bit) —
  verifies `SCMP_CMP_MASKED_EQ` BPF emission allows plain SOCK_STREAM and blocks
  SOCK_STREAM|SOCK_NONBLOCK.
- **Multi-arg AND**: single rule with two conditions (`arg[0]==2 AND arg[1]==1`) — verifies
  the kernel ANDs conditions: blocks exact `{AF_INET, SOCK_STREAM}`, allows
  `{AF_INET, SOCK_STREAM|SOCK_NONBLOCK}` and `{AF_INET6, SOCK_STREAM}`.
- **Multi-rule OR**: two `OciSyscallRule` entries for `socket` (`arg[0]==16` and `arg[0]==10`)
  — verifies the kernel ORs rules: AF_INET allowed, AF_NETLINK blocked by rule 1,
  AF_INET6 blocked by rule 2.

Failure of any scenario indicates the corresponding seccompiler BPF emission path or
OCI→SeccompCondition translation is wrong at the kernel level, not just at compile time.

### `test_oci_cap_all_known_names_round_trip` (unit)
**Requires:** nothing (unit test in `src/oci.rs`)

Asserts that all 41 Linux capability names (with `CAP_` prefix) map to a non-None value
via `oci_cap_to_flag`. Failure means an OCI bundle specifying that capability will silently
drop it rather than applying it to the container's capability set.

### `test_oci_cap_without_prefix` (unit)
**Requires:** nothing (unit test in `src/oci.rs`)

Verifies that `oci_cap_to_flag` accepts names both with and without the `CAP_` prefix,
and returns `None` for genuinely unknown names.

### `test_oci_signal_names` (unit)
**Requires:** nothing (unit test in `src/oci.rs`)

Verifies the signal name→number table covers all signal names sent by `opencontainers/runtime-tools`
including `SIGWINCH`, `SIGCHLD`, `SIGCONT`, `SIGSTOP`, `SIGQUIT`, `SIGSYS`, and numeric forms.

### `test_oci_kernel_mounts`
**Requires:** root, rootfs

Creates an OCI bundle with proc, sysfs, devpts, mqueue mounts (matching standard runc/containerd
output) and runs `ls /proc/self` inside. Failure indicates the OCI mount-type dispatch
(`oci.rs`) or the `KernelMount` pre_exec loop (`container.rs`) is broken. Primary gate for
`opencontainers/runtime-tools` conformance since nearly every test bundle uses these mounts.

### `test_oci_create_bundle_flag`
**Requires:** root, rootfs

Invokes `pelagos create --bundle <path> <id>` (named flag, OCI-standard form) and verifies the
container reaches "created" state. Failure indicates the `--bundle` CLI flag is not accepted,
which would prevent the `opencontainers/runtime-tools` conformance harness from invoking Pelagos.

### `test_oci_create_pid_file`
**Requires:** root, rootfs

Invokes `pelagos create --bundle <path> --pid-file <path> <id>` and verifies the pid file is
written with a positive integer that matches the PID reported in `state.json`. Failure indicates
`--pid-file` is not written or contains the wrong PID, which breaks containerd / CRI-O integration.

---

### `test_oci_rootfs_propagation`
**Requires:** root, rootfs

Creates an OCI bundle with `linux.rootfsPropagation: "private"` and runs `echo ok` inside it.
Verifies the container starts and completes successfully. Failure indicates the `rootfsPropagation`
field is not parsed, the mapping to `MS_PRIVATE|MS_REC` is wrong, or the `mount(2)` call fails,
which would cause the container to refuse to start whenever a runtime-tools bundle specifies
mount propagation.

---

### `test_oci_cgroups_path`
**Requires:** root, rootfs

Creates an OCI bundle with `linux.cgroupsPath` set to a unique name and runs `echo ok` inside it.
Verifies the container starts and completes successfully. Failure indicates the `cgroupsPath` field
is not wired from OCI config through to `CgroupConfig.path`, which would break runtimes that
rely on predictable cgroup hierarchy placement (e.g. systemd-managed slices).

---

### `test_oci_create_container_hook_in_ns`
**Requires:** root, rootfs

Creates an OCI bundle with a `createContainer` hook script that writes the inode of
`/proc/self/ns/mnt` to a temp file. After `pelagos create`, reads the recorded inode and compares
it to the host's mount namespace inode (`/proc/1/ns/mnt`). Asserts they differ, confirming the
hook executed inside the container's mount namespace. Failure means `createContainer` hooks run
in the host namespace, violating the OCI spec and breaking runtimes that use these hooks to
inject config (e.g. seccomp, apparmor profiles) into the container environment.

---

### `test_oci_start_container_hook_in_ns`
**Requires:** root, rootfs

Creates an OCI bundle with a `startContainer` hook script that writes the inode of
`/proc/self/ns/mnt` to a temp file. After `pelagos start`, reads the recorded inode and compares
it to the host's mount namespace inode. Asserts they differ, confirming the hook executed inside
the container's mount namespace before the user process was exec'd. Failure means `startContainer`
hooks either do not run at all or run in the host namespace, violating the OCI spec.

---

## Rootless Mode Tests

The following tests only execute when the test binary is run **without root** (no `sudo`).
When run as root (as in the standard CI invocation), they print a skip message and exit.
To run these tests:

```bash
cargo test --test integration_tests test_rootless
cargo test --test integration_tests test_user_namespace_explicit
```

### `test_rootless_basic`
**Requires:** non-root user, rootfs

Spawns a container that runs `/bin/id` without any explicit namespace configuration beyond
`MOUNT | UTS`. The rootless auto-configuration adds `Namespace::USER` and a uid_map that
maps `{container 0 → host UID}`. Asserts that the output contains `uid=0`, confirming
that the process appears as root inside the container's user namespace. Failure indicates
that rootless auto-configuration (auto-add USER namespace + uid_map) is not working.

### `test_rootless_loopback`
**Requires:** non-root user, rootfs

Spawns a container with `NetworkMode::Loopback` without root. Verifies that `ping 127.0.0.1`
succeeds inside the container. Rootless auto-config adds USER namespace; combined with
the private NET namespace the process gains the capability to bring up `lo`. Failure
indicates that rootless + loopback networking is broken.

### `test_rootless_bridge_rejected`
**Requires:** non-root user, rootfs

Calls `spawn()` with `NetworkMode::Bridge` as a non-root user. Asserts that `spawn()`
returns an `Err` whose message mentions `root` or `rootless`. Failure indicates that the
rootless bridge-mode guard is not in place.

### `test_user_namespace_explicit`
**Requires:** root

Runs `/usr/bin/id` as root with an explicit `Namespace::USER` and an identity uid/gid map
(`{inside: 0, outside: 0, count: 1}`). No chroot or MOUNT namespace is used — the rootfs
lives under `/home/cb/` which is not traversable from inside a USER namespace with a
single-uid map (DAC_OVERRIDE only applies for inodes whose uid is in the map). Asserts the
container process outputs `uid=0`. Failure indicates a regression in the uid_map writing
path or the MS_PRIVATE MNT_LOCKED skip logic.

---

## Pasta Networking Tests

The following tests verify `NetworkMode::Pasta` (user-mode networking via the `pasta`
binary from the passt project). All tests skip gracefully when `pasta` is not installed.
All require a non-root user — pasta's privilege-dropping (root→nobody via an internal
user namespace) makes it unable to access container namespace file descriptors when run
as root. pasta is designed for rootless mode.

To run these tests:

```bash
# All pasta tests — run without sudo:
cargo test --test integration_tests test_pasta
```

### `test_pasta_interface_exists`
**Requires:** non-root user, rootfs, pasta installed

Spawns a container with `NetworkMode::Pasta`, sleeps 1 second to let pasta attach, then
runs `ip addr show`. Makes two assertions:
1. A non-loopback interface exists — pasta attached its TAP to the container's netns.
2. That interface has an `inet` address that is not 127.x — pasta's `--config-net` flag
   configured the IP inside the netns (without this, the TAP would exist but have no IP).

Failure on (1) means `setup_pasta_network()` is not being called or pasta cannot attach.
Failure on (2) means `--config-net` is not being passed, so the container has a TAP
with no address — no connectivity is possible.

### `test_pasta_rootless`
**Requires:** non-root user, rootfs, pasta installed

Same assertions as `test_pasta_interface_exists` but specifically exercises the rootless
auto-detection path: `Namespace::USER` is not set explicitly — Pelagos adds it automatically
when `getuid() != 0`. Confirms that the USER+NET two-phase unshare and pasta still coexist
correctly when rootless mode is triggered implicitly.

### `test_pasta_rootless_pid_ns_fast_exit_no_race`
**Requires:** non-root user, rootfs, pasta installed

Regression test for #526: rootless pasta combined with `Namespace::PID` and a
fast-exiting command (e.g. `/bin/true`) failed nondeterministically (~56% on the
reporter's hardware) with `pasta exited ... Couldn't open network namespace: No
such file or directory`. Root cause: with `Namespace::PID`, `spawn()`
double-forks — an intermediate process reaps the real container and exits the
instant it does, so a post-fork `kill(pid, SIGSTOP)` from the parent (the old
mechanism) could arrive after the pid — and therefore `/proc/{pid}/ns/*` — was
already gone. Fixed by a pre-fork pipe handshake (mirroring the existing idmap
parent-thread pattern): the child blocks *before* the PID-namespace
double-fork, and a background thread spawned before `self.inner.spawn()` hands
its pid to pasta and only then signals go-ahead — closing the race rather than
narrowing it. Runs `/bin/true` through rootless pasta with `Namespace::PID` 20
times back-to-back and asserts zero failures; before the fix this flaked well
over half the time.

### `test_pasta_connectivity`
**Requires:** non-root user, rootfs, pasta installed, outbound internet access

Spawns a container with `NetworkMode::Pasta` and sends a raw HTTP `HEAD /` to `1.1.1.1:80` with busybox `nc`
(same TLS-free probe as `test_nat_end_to_end_tcp`; `wget` followed Cloudflare's
http->https redirect into a certificate failure). Asserts an `HTTP/1.` reply and prints `CONNECTED`. No `sleep` is needed
because `spawn()` synchronizes pasta setup with the container via a pre-fork pipe handshake
before the container ever execs, ensuring pasta has configured the TAP first. Failure
indicates pasta's packet relay is broken or outbound internet is unavailable in the test
environment.

### `test_pasta_dns`
**Requires:** non-root user, rootfs, pasta installed

Regression test for the missing `/etc/resolv.conf` bug: pasta provides network connectivity
but no DNS configuration. `spawn()` now auto-injects the host's real upstream DNS servers
(filtered to exclude loopback stubs like 127.0.0.53) as a bind-mounted resolv.conf.
Runs `nslookup 1.1.1.1` inside a pasta container; asserts that the output contains
"Server" or the command succeeds (reverse DNS response or NXDOMAIN both confirm DNS is
configured), and asserts the error output does NOT contain "bad address" (which would
indicate resolv.conf was missing). Failure means DNS injection is broken.

---

## PID Namespace Tests

### `test_pid_namespace_repeated_fork`
**Requires:** root, rootfs

Regression test for a bug where `unshare(CLONE_NEWPID)` left the container process outside
the new PID namespace. Only the container's children entered it, so the first forked child
became PID 1. When that child exited, the kernel marked the namespace defunct and every
subsequent `fork()` failed with ENOMEM — even with abundant system memory.

Runs a shell loop that forks an external command (`sleep 0`) five times. All five forks must
succeed and the container must print `FORKS_OK`. Failure indicates the double-fork mechanism
in `pre_exec` (which makes the container process PID 1 in the new namespace) is broken.

### `test_run_injects_default_home`
**Requires:** root, rootfs

Regression for #421. Spawns `pelagos run` (the binary) on the alpine rootfs executing
`/usr/bin/env`, captures the container's output via `pelagos logs`, and asserts it contains
`HOME=/root`. Verifies that pelagos injects a default `HOME` — resolved from the effective
user's `/etc/passwd` home, falling back to `/root` for uid 0 — when neither the image config
nor `--env` provides one, matching containerd/CRI behaviour.

Failure indicates the default-HOME injection regressed: containers get no `HOME`, which
silently breaks any tool that requires it (e.g. Go's `os.UserHomeDir`, tsnet / the Tailscale
Kubernetes operator, which fatals with "neither $XDG_CONFIG_HOME nor $HOME are defined").

---

## Container Linking Tests

### `test_container_link_hosts`
**Requires:** root, rootfs

Starts container A on bridge networking, writes its state (including bridge IP) to
`/run/pelagos/containers/link-test-a/state.json`, then starts container B with
`with_link("link-test-a")`. Reads B's `/etc/hosts` and verifies it contains A's bridge
IP and hostname. Failure indicates that link resolution, hosts file generation, or the
`/etc/hosts` bind-mount injection is broken.

### `test_container_link_alias`
**Requires:** root, rootfs

Same setup as `test_container_link_hosts`, but uses `with_link_alias("link-alias-a", "db")`.
Verifies B's `/etc/hosts` contains both the alias "db" and the original container name
"link-alias-a" on the same line. Failure indicates alias handling in the hosts file
generation is broken.

### `test_container_link_ping`
**Requires:** root, rootfs

Starts container A on bridge (running `sleep`), then starts container B linked to A and
runs `ping -c1 -W2 link-ping-a`. Verifies the ping succeeds, proving both `/etc/hosts`
name resolution and bridge network connectivity work end-to-end. Failure indicates that
the hosts entry is incorrect, the bridge is misconfigured, or containers can't reach each
other.

### `test_container_link_tcp`
**Requires:** root, rootfs

Starts container A on bridge running `echo HELLO_FROM_A | nc -l -p 8080` (a one-shot TCP
server). Registers A's state, then starts container B linked to A. B runs
`nc -w 2 link-tcp-a 8080` to connect by name and capture the response.

Unlike `test_container_link_ping` (ICMP only), this proves TCP connections work across
linked containers — the same protocol used by real services. This test was motivated by
a real bug where iptables `FORWARD policy DROP` (from UFW/Docker) blocked TCP/UDP while
allowing ICMP, making ping succeed but all real traffic fail.

Failure indicates TCP traffic cannot traverse the bridge between containers, possibly
due to missing iptables FORWARD rules in `enable_nat()` or bridge forwarding issues.

### `test_container_link_missing`
**Requires:** root, rootfs

Attempts to spawn a container with `with_link("nonexistent-container-xyz")`. Verifies
that spawn fails with an error message that mentions the missing container name. Failure
indicates that link resolution doesn't properly validate the target container exists before
proceeding with the spawn.

---

## Module: `images`

### `test_layer_extraction`
**Requires:** root

Creates a synthetic tar.gz layer containing two files (one in a subdirectory), extracts
it via `image::extract_layer()`, and verifies the files exist with correct content in
the content-addressable layer store. Failure indicates the tar+gzip extraction pipeline
or layer store layout is broken.

### `test_extract_layer_reextracts_rootless_degraded_layer`
**Requires:** root

Verifies the #384 fix: a rootless (non-`CAP_FSETID`) unpack silently strips setuid/setgid
bits, and the shared content-addressable layer cache must not serve such a degraded layer
to a **root** container (it would break setuid escalation — the NoNewPrivs spec). Builds a
tar.gz with a `0o4755` (setuid-root) file, extracts it as root (suid preserved, no marker),
then simulates a prior rootless-degraded layer (strips the suid bit + writes the
`<digest>.rootless` marker) and extracts again. The second root extraction must **re-extract**
(driven by the marker), restoring the suid bit and clearing the marker. Failure means a
rootless pull would permanently degrade setuid binaries for every root container reusing the
layer.

### `test_extract_layer_uncompressed`
**Requires:** root

Verifies the #441 fix: creates a synthetic **uncompressed** tar layer (no gzip wrapper),
extracts it via `image::extract_layer()` with `application/vnd.oci.image.layer.v1.tar`,
and asserts the file is present with correct content. Failure indicates the uncompressed-tar
branch is missing or broken — images like `quay.io/kubevirt/virt-operator` that ship large
uncompressed layers would fail to pull.

### `test_extract_layer_unsupported_media_type`
**Requires:** root

Calls `image::extract_layer()` with an unrecognised mediaType
(`application/vnd.oci.image.layer.v1.tar+zstd`) and asserts it returns an `io::Error`
with kind `Unsupported` whose message names the bad type. Failure means unknown compression
formats silently misparse blobs as gzip instead of surfacing a clear error.

### `test_extract_layer_gzip_regression`
**Requires:** root

Extracts a gzip layer with the legacy Docker mediaType
(`application/vnd.docker.image.rootfs.diff.tar.gzip`) to confirm the Docker variant is
accepted alongside the OCI `+gzip` type. Failure indicates a regression in the
compressed-layer branch after the #441 fix.

### `test_multi_layer_overlay_merge`
**Requires:** root, rootfs

Creates two temporary layers: bottom (rootfs + `/layer-bottom`) and top (`/layer-top`).
Uses `with_image_layers()` to mount them via overlayfs. Runs `cat` inside the container
to verify both files are visible. Failure indicates multi-layer overlayfs mount construction
or `lowerdir` ordering is broken.

### `test_many_layer_overlay_mounts_through_aliases`
**Requires:** root, rootfs

#612. 90 layers with store-style paths (`.../var/lib/pelagos/layers/<64 hex>`), whose
`lowerdir=` list is far longer than the one page (4096 bytes) the kernel copies in for
mount options (it truncates silently; before the fix the mount failed with ENOENT).
Each layer has a marker file; `ls /` must show all 89, and a file present in the
bottom two layers must show the upper one's content. Failure means the long-lowerdir
aliasing (short symlinks under the runtime dir) is broken: the mount fails, or layers go
missing or out of order. `scripts/test-many-layers.sh` is the end-to-end version
(a 121-layer `pelagos build` + run, and the clear "too many layers" error past the limit).

### `test_multi_layer_overlay_shadow`
**Requires:** root, rootfs

Creates bottom layer with `/shadow-file` containing "bottom-value" and top layer with
`/shadow-file` containing "top-value". Uses `with_image_layers()` to verify the top
layer's file shadows the bottom. Failure indicates overlayfs layer ordering (top-first
lowerdir) is incorrect.

### `test_image_layers_cleanup`
**Requires:** root, rootfs

Spawns a container with `with_image_layers()`, captures the overlay merged-dir path,
waits for exit, then verifies the ephemeral overlay directory (merged + upper + work)
was cleaned up by `wait()`. Failure indicates the cleanup logic for image-layer overlay
dirs is broken.

### `test_pull_and_run_real_image`
**Requires:** root, network access
**Ignored by default** — run with `--ignored`

End-to-end test of the full OCI image pipeline. Pulls `alpine:latest` from Docker Hub
using the `pelagos` binary, loads the manifest, mounts layers via `with_image_layers()`,
and runs `cat /etc/alpine-release` inside the container. Verifies the output is a valid
Alpine version string. Failure indicates a regression anywhere in the chain: registry
pull, layer extraction, manifest persistence, multi-layer overlay mount, or container exec.

---

## Module: `exec`

Tests for `pelagos exec` — running commands inside running containers via
namespace join + `/proc/{pid}/root` chroot.

### `test_exec_basic`
**Requires:** root, rootfs

Starts a `sleep 30` container with UTS+MOUNT namespaces (no PID namespace —
see note below), then spawns an exec'd process (`/bin/cat /etc/os-release`) by
joining the container's mount namespace via `setns()` + `fchdir()` +
`chroot(".")` in a pre_exec callback. Verifies exit code 0 and non-empty output.

Failure indicates that the setns + fchdir + chroot pattern used by `pelagos exec`
is broken — either `setns()` fails, fchdir to the container root fd doesn't
work, or the exec'd process can't see the container's filesystem.

**Note:** PID namespace is omitted because `Namespace::PID` triggers a
double-fork where `container.pid()` returns the intermediate process (which
never execs and stays in the host namespaces), not the actual container. The
real `pelagos exec` CLI gets the correct PID from state.json.

### `test_exec_sees_container_filesystem`
**Requires:** root, rootfs

Starts a container that writes `EXEC_MARKER_12345` to `/tmp/exec-marker` (on
a tmpfs), then exec's `/bin/cat /tmp/exec-marker` via mount namespace join.
Verifies the output matches the marker value.

Failure indicates the exec'd process is not correctly entering the container's
mount namespace — it would see the host's `/tmp` instead of the container's
tmpfs, and the marker file would not exist. The `fchdir(root_fd) + chroot(".")`
technique (same as `nsenter(1)`) is critical here: a plain `chroot("/")` after
`setns(MOUNT)` would chroot to the host root, not the container's.

### `test_exec_environment`
**Requires:** root, rootfs

Starts a container with `FOO=bar_from_container` in its environment, reads
`/proc/{pid}/environ` to discover the env vars, applies them to the exec'd
command (`/bin/sh -c 'echo $FOO'`), and verifies the output is
`bar_from_container`.

Failure indicates that `/proc/{pid}/environ` reading or env propagation to
the exec'd process is broken.

### `test_exec_nonrunning_container_fails`
**Requires:** root

Verifies that `kill(999999, 0)` returns false (PID not alive) and
`/proc/999999/root` does not exist. This is the guard logic `pelagos exec`
uses to reject exec into stopped containers.

Failure indicates a kernel or procfs anomaly where dead PIDs still appear alive.

### `test_exec_joins_pid_namespace`
**Requires:** root, rootfs

Starts a detached container with `pelagos run -d --rootfs alpine /bin/sleep 30`.
The `--rootfs` path always enables `Namespace::PID`, so `state.pid` is the
intermediate process P whose `/proc/P/ns/pid` is the host PID namespace, but
`/proc/P/ns/pid_for_children` points to the container's PID namespace.

Runs `pelagos exec <name> /bin/echo hello-from-exec` to verify basic exec, then runs
`pelagos exec <name> readlink /proc/self/ns/mnt` and asserts it exits 0 and returns
a `mnt:[...]` string.

The `readlink /proc/self/ns/mnt` assertion is the regression test for issue #121:
before the fix, `setns(CLONE_NEWPID)` was skipped in `cmd_exec` so exec'd processes
ran in the host PID namespace. Inside the container's /proc (which is mounted for the
container's PID namespace), `/proc/self` was a dangling 0-byte symlink for processes
not in that namespace, causing `readlink` to fail with exit code 1. VS Code's
`resolveAuthority()` runs exactly this probe and rejects non-zero exit.

Failure indicates `cmd_exec` is no longer calling `setns(CLONE_NEWPID)` in the parent
before fork, or `discover_namespaces` is not finding the PID namespace via the
`pid_for_children` fallback.

---

## Watcher Process Tests (`watcher` module)

### `test_watcher_kill_propagates_to_container`
**Requires:** root, rootfs

Starts a detached container with `pelagos run -d --rootfs alpine /bin/sleep 300`.
Reads `state.pid` (the intermediate process P), then reads P's `PPid` from
`/proc/<P>/status` to find the watcher PID.  Sends `SIGKILL` to the watcher
and polls for up to 3 seconds to verify the container process P also dies.

This tests that `PR_SET_CHILD_SUBREAPER` is effective: when the watcher is
killed, P (and therefore C inside the PID namespace) is re-parented to the
watcher rather than to host init, so the watcher's death triggers P's
`PR_SET_PDEATHSIG` in one hop.

Failure means the container process survives after the watcher is killed —
either the subreaper prctl was not called, or the kernel did not honour it.
A failing test indicates containers would become orphaned on an unexpected
watcher crash (OOM kill, etc.).

### `healthcheck_tests::test_probe_child_pid_is_killable`
**Requires:** root, rootfs

Verifies that a health-probe child process can be SIGKILL'd from outside, which
is the mechanism `run_probe` uses to clean up a timed-out probe.

Starts a container, then spawns a second `Command::new("sleep").args(["300"])`
inside the container's rootfs (via `with_chroot("/proc/{pid}/root")`).  Records
the spawned probe's host PID, sends `SIGKILL` to it, calls `probe.wait()` to
reap the zombie, then asserts `kill(probe_pid, 0)` returns `ESRCH` — confirming
the PID slot was released.

Failure means that after SIGKILL + wait the process still appears alive (e.g.
because zombie reaping didn't work), which would prevent the health monitor from
detecting that a timed-out probe child was successfully cleaned up.

---

## Log Relay Tests (`cli::relay` unit tests)

These tests live directly in `src/cli/relay.rs` and run via `cargo test --bin pelagos`
(no root required).

### `cli::relay::tests::test_relay_captures_stdout_and_stderr`
**Requires:** none (no root, no rootfs)

Spawns `sh -c "printf 'hello stdout'; printf 'hello stderr' >&2"` with piped
stdio, passes the handles to `start_log_relay`, joins the relay thread after
`child.wait()`, and asserts both log files contain the expected strings.

Failure indicates the epoll relay loop is not writing pipe data to the log files
(e.g. fd registration failed, write error was silently dropped, or the thread
exited before draining the pipe).

### `cli::relay::tests::test_relay_large_output`
**Requires:** none (no root, no rootfs)

Spawns `yes x | head -c 65536` (65 536 bytes — 8× the `BUF` read size) and
relays its stdout to a log file. After the relay thread finishes, asserts the
log file is exactly 65 536 bytes.

Failure indicates that multi-cycle relay (where epoll fires multiple times because
data exceeds one read buffer) is losing or truncating data.

### `cli::relay::tests::test_relay_none_handles`
**Requires:** none (no root, no rootfs)

Calls `start_log_relay(None, None, ...)` and joins the thread. Verifies the relay
exits immediately when no pipe fds are registered.

Failure indicates the relay loop hangs or panics when given empty input.

---

## Minimal /dev Tests (`dev` module)

### `test_dev_minimal_devices`
**Requires:** root + rootfs

Spawns a container with `with_dev_mount()` and lists `/dev/`. Asserts that safe
devices (`null`, `zero`, `random`, `urandom`, `full`, `tty`) are present, and
host-specific devices (`sda`, `nvme`, `video`) are absent.

Failure indicates the minimal /dev setup is not populating safe devices, or that
host device nodes are leaking into the container.

### `test_dev_null_works`
**Requires:** root + rootfs

Runs `echo ok > /dev/null && echo pass` inside a container with `with_dev_mount()`.
Asserts that the output contains "pass", confirming `/dev/null` is a functional
device (accepts writes without error).

Failure indicates `/dev/null` is not properly bind-mounted from the host.

### `test_dev_zero_works`
**Requires:** root + rootfs

Runs `head -c 4 /dev/zero | wc -c` inside a container with `with_dev_mount()`.
Asserts that output contains "4", confirming `/dev/zero` produces zero bytes.

Failure indicates `/dev/zero` is not properly bind-mounted from the host.

### `test_dev_symlinks`
**Requires:** root + rootfs

Checks that `/dev/fd`, `/dev/stdin`, `/dev/stdout`, and `/dev/stderr` are
symlinks inside a container with `with_dev_mount()`.

Failure indicates the minimal /dev setup is not creating the standard symlinks
that many programs depend on.

### `test_dev_pts_exists`
**Requires:** root + rootfs

Checks that `/dev/pts` and `/dev/shm` directories exist inside a container
with `with_dev_mount()`.

Failure indicates the minimal /dev setup is not creating the required
subdirectories for PTY allocation and shared memory.

---

## /run tmpfs Tests (`run_mount` module, #559)

Pelagos never mounted a fresh tmpfs over `/run` inside CRI containers, so `/run`
showed whatever the image's own build-time layer content happened to be —
frozen at build time and, on a setgid `root:pelagos` layer store, potentially
owned by the host's own `pelagos` service GID. This broke `sshd` outright
("/run/sshd must be owned by root and not group or world-writable").

### `test_run_mount_explicit_opt_in`
**Requires:** root + rootfs

Spawns a container with the new `with_run_mount()` setter (parity with
`with_dev_mount()`/`with_proc_mount()`/`with_sys_mount()`) on a plain
`with_chroot()` container (no image layers). Asserts `/run` is `root:root`,
mode `755`, and empty.

Failure indicates the explicit `with_run_mount()` opt-in path is not mounting
a fresh tmpfs, or is getting the mode/ownership wrong.

### `test_run_mount_masks_stale_image_content`
**Requires:** root + rootfs

The real #559 repro: bakes a marker file into `/run` in a synthetic image
layer (simulating stale build-time content like a leftover `/run/sshd`), then
spawns a container via `with_image_layers()` (which enables `mount_run`
automatically) and asserts the marker is NOT visible inside the container.

Failure means the regression is back: image-layer `/run` content is leaking
into running containers instead of being masked by a fresh tmpfs.

### `test_run_mount_ordering_with_bind_mount`
**Requires:** root + rootfs

Verifies mount ordering: with `with_run_mount()` active, a bind mount
targeting a deeply nested path under `/run/secrets/kubernetes.io/serviceaccount/`
(simulating a Kubernetes service-account-token projected volume) still
resolves and reads back the correct content. This is the real-workload check
(spire-agent/spire-server/promtail-style mounts under `/run/**`) called out
alongside the sshd repro — not just the symptom case.

Failure would indicate the `/run` tmpfs is mounted AFTER the bind-mount loop
instead of before it, masking legitimate bind mounts under `/run/**`.

---

## Rootless Cgroups

These tests exercise cgroup v2 delegation for non-root users. They skip
automatically if `is_delegation_available()` returns false (no v2, no
delegated controllers, or non-writable cgroup tree).

Run without root:
```bash
cargo test --test integration_tests rootless_cgroups -- --test-threads=1
```

### `test_rootless_cgroup_memory`
**Requires:** non-root + rootfs + cgroup v2 delegation

Sets `with_cgroup_memory(64MB)` on a rootless container and reads
`/sys/fs/cgroup/memory.max` inside it. Asserts the value is `67108864`.

Failure indicates the rootless cgroup path was not created, the memory
controller is not delegated, or the child was not moved into the sub-cgroup.

### `test_rootless_cgroup_pids`
**Requires:** non-root + rootfs + cgroup v2 delegation

Sets `with_cgroup_pids_limit(16)` on a rootless container and reads
`/sys/fs/cgroup/pids.max` inside it. Asserts the value is `16`.

Failure indicates the pids controller is not delegated or the limit was
not written to the sub-cgroup.

### `test_rootless_cgroup_cleanup`
**Requires:** non-root + rootfs + cgroup v2 delegation

Spawns a rootless container with a memory cgroup, waits for it to exit,
then checks that the sub-cgroup directory (`pelagos-{pid}`) under the
user's cgroup slice has been removed.

Failure indicates `teardown_rootless_cgroup()` did not successfully
remove the directory, which would leak cgroup entries over time.

---

## Rootless ID Mapping Tests (`rootless_idmap`)

Tests for multi-UID/GID mapping via `newuidmap`/`newgidmap` helpers and
subordinate ID ranges from `/etc/subuid` and `/etc/subgid`.

```bash
cargo test --test integration_tests rootless_idmap -- --test-threads=1
```

### `test_rootless_multi_uid_maps_written`
**Requires:** non-root + rootfs + newuidmap/newgidmap + subuid/subgid ranges

Spawns a rootless container without explicitly setting UID maps, letting
auto-config detect subordinate ranges and use the helpers. Reads
`/proc/self/uid_map` inside the container and asserts at least 2 mapping
lines are present (container root → host UID, and subordinate range).

Failure indicates the auto-detection of subordinate ranges failed, the
pipe+thread sync mechanism deadlocked, or `newuidmap` did not write
the multi-range mapping.

### `test_rootless_multi_uid_file_ownership`
**Requires:** non-root + rootfs + newuidmap/newgidmap + subuid/subgid ranges

Spawns a rootless container with multi-UID auto-config and runs
`stat -c '%u' /etc/passwd`. Asserts the file is owned by UID 0 (root)
inside the container.

Failure indicates files owned by root in the image are showing up as
`nobody` (65534) due to missing subordinate UID mappings, meaning the
multi-range mapping was not applied.

### `test_rootless_single_uid_fallback`
**Requires:** non-root + rootfs

Spawns a rootless container with an explicit single-UID map (bypassing
auto-config). Runs `id -u` and asserts it prints `0`.

Failure indicates the single-UID fallback path (existing behavior) is
broken, which would be a regression from the multi-UID changes.

### `test_rootless_overlay_mode0_mkdir_succeeds`
**Requires:** non-root + alpine image in local store

Runs a rootless container with `with_image_layers()` and executes `mkdir -m 000
/tmp/mode0test && echo ok`. Asserts the container exits 0 and stdout contains `ok`.

This is the regression test for the dpkg/Debian image build failure: dpkg creates
staging directories with mode=0 as a security measure, and overlayfs copy-up of
those directories fails unless `fuse-overlayfs` has `CAP_DAC_OVERRIDE` (which it
gets when running as uid 0 inside its user namespace).

### `test_rootless_single_uid_overlay_copy_up_avoids_eoverflow`
**Requires:** non-root + rootfs + `fuse-overlayfs` on PATH

Regression test for #522. Spawns a rootless container with an explicit
single-UID/GID map (no subordinate range — the plain-rootless fallback) over
an overlay whose lower dir (the shared alpine-rootfs) contains root-owned
content, and runs `chmod 644 /etc/passwd && echo ok` to force a copy-up of a
file whose owner is unmapped in the container's user namespace. Asserts the
container exits 0 and stdout contains `ok`.

Failure indicates overlay backend selection is again picking native kernel
overlayfs for the single-id-map case: native overlayfs's copy-up path cannot
represent an unmapped owner and fails with EOVERFLOW, which is exactly what
CDI GPU passthrough hit on real (non-subuid-delegated) rootless hosts running
multi-owner base images. The fix prefers fuse-overlayfs (`squash_to_uid/gid=0`)
whenever only a single-id map is available.

Fixed across multiple commits (issue #195):
- Removed a stale CVE-2023-0386 fast-path that incorrectly blocked native overlayfs
- Pre-seeded `resolv.conf`/`/etc/hosts` into overlay upper dir to avoid bind-mount
  EINVAL inside user namespaces (issue #112 pattern)
- Changed rootless `fuse-overlayfs` launch: instead of a pre-fork "launcher"
  process (whose user namespace was a sibling of the container's), `fuse-overlayfs`
  is now forked **inline in `pre_exec`** after `CLONE_NEWUSER+CLONE_NEWNS`, so it
  shares the container's user namespace. This fixes the `fuse_allow_current_process`
  `current_in_userns` check that returned EACCES for sibling namespaces.

Failure indicates that the inline fuse-overlayfs launch was reverted, or that the
`CLONE_NEWUSER` → fuse-overlayfs user-namespace relationship was broken.

### `test_rootless_multi_gid_chown_succeeds`
**Requires:** non-root + rootfs + newuidmap/newgidmap + subgid range

Creates a file inside a rootless container and runs `chown 0:4 /tmp/testfile`
(GID 4 = `adm` in Debian/Ubuntu). Asserts the chown succeeds.

This is the regression test for issue #194: rootless builds with Debian/Ubuntu
fail when dpkg postinst scripts call `chown root:adm` because GID 4 is not
mapped in the user namespace when multi-range GID mapping silently fails.
Failure indicates multi-range GID maps are not being applied, meaning
Debian/Ubuntu builds will fail with EINVAL on any `chown` to GID > 0.

---

## JSON Output Tests

These tests verify the `--format json` flag on all list commands and the
`container inspect` command. They exercise create→list→remove→list cycles
to ensure JSON output is correct and consistent.

### `test_volume_ls_json`
**Requires:** root

Creates a volume, runs `volume ls --format json`, and verifies the JSON array
contains an entry with the correct `name` and `path` fields. Removes the volume
and verifies the entry is gone from the JSON output.

Failure indicates JSON serialization of volumes is broken or the `--format`
flag is not wired correctly to `cmd_volume_ls`.

### `test_rootfs_ls_json`
**Requires:** root

Imports a rootfs entry (symlink to `/tmp`), runs `rootfs ls --format json`,
and verifies the JSON array contains an entry with the correct `name` and
`path` fields. Removes the entry and verifies it is gone from the JSON output.

Failure indicates JSON serialization of rootfs entries is broken or the
`--format` flag is not wired correctly to `cmd_rootfs_ls`.

### `test_ps_json_and_inspect`
**Requires:** root

Writes a synthetic container `state.json` to the containers directory, verifies
`ps -a --format json` includes the container with the correct name. Runs
`container inspect <name>` and verifies the returned JSON object has `name`,
`pid`, and `status` fields. Removes the container via `rm` and verifies it is
gone from the JSON listing.

Failure indicates JSON serialization of container state is broken, the
`--format` flag is not wired correctly, or `container inspect` does not work.

### `test_image_ls_json`
**Requires:** root

Runs `image ls --format json` and verifies the output is a valid JSON array.
If images are present, validates each entry has `reference`, `digest`, and
`layers` fields. If no images exist, verifies the output is `[]`.

Failure indicates JSON serialization of image manifests is broken or the
`--format` flag is not wired correctly to `cmd_image_ls`.

---

## Build Instructions (ENTRYPOINT, LABEL, USER)

### `test_parse_entrypoint_json`
**Requires:** neither root nor rootfs (parser-only)

Parses `ENTRYPOINT ["python3", "-m", "http.server"]` and verifies it produces
`Instruction::Entrypoint` with the correct argument list. Also checks that CMD
on the next line is parsed independently.

Failure indicates the ENTRYPOINT JSON-form parser is broken.

### `test_parse_entrypoint_shell_form`
**Requires:** neither root nor rootfs (parser-only)

Parses `ENTRYPOINT /usr/bin/myapp --flag` (shell form) and verifies it is
wrapped in `/bin/sh -c ...` like CMD shell form.

Failure indicates shell-form ENTRYPOINT wrapping is broken.

### `test_parse_label_quoted_and_unquoted`
**Requires:** neither root nor rootfs (parser-only)

Parses `LABEL maintainer="Jane Doe"` and `LABEL version=2.0`, verifying both
quoted and unquoted value forms produce correct key-value pairs.

Failure indicates LABEL value parsing or quote stripping is broken.

### `test_parse_user_with_gid`
**Requires:** neither root nor rootfs (parser-only)

Parses `USER 1000:1000` and verifies the full string is captured as-is
(parsing uid:gid is the runtime's responsibility, not the parser's).

Failure indicates USER instruction parsing is broken.

### `test_image_config_labels_serde_roundtrip`
**Requires:** neither root nor rootfs (serialization-only)

Creates an `ImageConfig` with labels, serializes to JSON, deserializes, and
verifies labels survive the round-trip. Also verifies that missing `labels`
key in JSON deserializes to an empty HashMap (serde default).

Failure indicates the `labels` field has broken serde attributes.

### `test_image_config_user_field`
**Requires:** neither root nor rootfs (serialization-only)

Verifies `ImageConfig.user` and `ImageConfig.entrypoint` round-trip through
JSON correctly, and that missing `user` key defaults to empty string.

Failure indicates the `user` or `entrypoint` field serde default is broken.

### `test_full_remfile_with_all_instructions`
**Requires:** neither root nor rootfs (parser-only)

Parses a Remfile using every supported instruction type (FROM, LABEL, ENV,
USER, WORKDIR, COPY, RUN, ENTRYPOINT, CMD, EXPOSE) and verifies the complete
instruction list has 10 entries of the correct variant types.

Failure indicates a regression in any instruction parser.

### `test_parse_env_multi_var`
**Requires:** neither root nor rootfs (parser-only)

Regression for #420. Parses an `ENV` line with several `KEY=VALUE` pairs across a
line continuation (one value containing a colon, `0.0.0.0:8080`) plus a second
`ENV` mixing a double-quoted value with spaces and a following bare pair. Asserts
the result is one `Instruction::Env` per pair with exact keys/values.

Failure indicates the ENV parser regressed to first-pair-only — the pre-fix bug
that assigned the entire rest of the line to the first variable (e.g. an unusable
`BIND_ADDR`) and left the other variables unset, causing app CrashLoopBackOff.

### `test_parse_arg_instruction`
**Requires:** neither root nor rootfs (parser-only)

Parses a Remfile containing ARG before FROM (Docker compat) and ARG after FROM,
verifying both produce correct `Instruction::Arg` variants with names and defaults.
Also exercises `substitute_vars` with `$VAR`, `${VAR}`, and `$$` escape sequences.

Failure indicates the ARG parser or variable substitution engine is broken.

### `test_remignore_filtering`
**Requires:** neither root nor rootfs

Creates a temporary directory with a `.remignore` file excluding `*.log` and `build/`.
Populates the directory with matching and non-matching files, then runs a filtered copy.
Verifies excluded files (`debug.log`, `build/output`) are absent and kept files
(`app.rs`, `src/lib.rs`) are present in the destination.

Failure indicates `.remignore` pattern loading or the filtered copy logic is broken.

### `test_parse_add_instruction`
**Requires:** neither root nor rootfs (parser-only)

Parses a Remfile with ADD instructions for both local archive and URL sources.
Verifies both produce correct `Instruction::Add` variants with src/dest fields.

Failure indicates the ADD parser is broken.

### `test_add_local_tar_extraction`
**Requires:** neither root nor rootfs

Creates a temporary `.tar.gz` archive containing two files (one in a subdirectory),
extracts it using the same tar+flate2 pipeline that ADD uses, and verifies both files
are present with correct contents.

Failure indicates the ADD archive extraction logic is broken.

### `test_parse_multi_stage_remfile`
**Requires:** neither root nor rootfs (parser-only)

Parses a two-stage Remfile (`FROM alpine:3.19 AS builder` + `FROM alpine:3.19` +
`COPY --from=builder`). Verifies:
- First `FROM` has alias `"builder"`
- Second `FROM` has no alias
- `COPY --from=builder` has correct `from_stage` field
- Regular `COPY` has `from_stage: None`

Failure indicates multi-stage `FROM ... AS` or `COPY --from=` parsing is broken.

---

## Port Proxy

### `test_port_proxy_localhost_connectivity`
**Requires:** root, alpine-rootfs, `nc` on host

Spawns a bridge+NAT container running a one-shot TCP server on port 80,
forwarded from host port 19190. Connects from **localhost** (127.0.0.1)
to verify the userspace TCP proxy handles localhost traffic that nftables
DNAT in PREROUTING cannot intercept.

Failure indicates the userspace TCP proxy (`start_port_proxies()`) is broken
or not relaying localhost connections to the container.

### `test_port_proxy_cleanup_on_teardown`
**Requires:** root, alpine-rootfs

Spawns a container with a port forward that exits immediately, waits for it,
then verifies the proxy port is no longer bound (a fresh `TcpListener::bind`
on the same port should succeed).

Failure indicates the proxy runtime is not shut down during teardown, leaving
orphaned listener tasks holding the port.

---

### `test_port_proxy_multiple_connections`
**Requires:** root, alpine-rootfs

Spawns a container with port 19192→8080 running a static-response server
(`while true; do echo PONG | nc -l -p 8080; done`). Makes 5 sequential
connections from the host through the async proxy; each connection reads the
response and verifies it contains "PONG".

Failure indicates the tokio accept loop exits prematurely after the first relay
task completes, or that `copy_bidirectional` does not propagate server-side EOF
cleanly (causing subsequent connections to hang or return empty data).

### `test_bridge_duplicate_host_port_rejected`
**Requires:** root, alpine-rootfs

Starts a bridge-networked container with host port 19876 forwarded to container port 80.
While that container is running, attempts to start a second container with the same host
port. Asserts the second spawn returns an error whose message names the conflicting port.

Failure indicates `enable_port_forwards` is not checking the existing port-forward registry
for live conflicts, allowing two containers to race for the same nftables DNAT rule and TCP
proxy binding (silent misbehaviour: only the first or last container gets traffic).

### `test_pasta_duplicate_host_port_rejected`
**Requires:** root, alpine-rootfs, pasta installed

Pre-binds host port 19877 with a `TcpListener`, then attempts to spawn a pasta-networked
container forwarding that port. Asserts spawn returns an error.

Failure indicates `setup_pasta_network` is not checking port availability before spawning
pasta, meaning pasta's port-bind failure ("Couldn't listen on requested ports", exit 1) is
silently swallowed and the container starts with no working port forwarding.

### `test_bridge_duplicate_host_port_rejected_cli`
**Requires:** root, alpine-rootfs

Same conflict scenario as `test_bridge_duplicate_host_port_rejected` but exercises the
`pelagos run -d` CLI path (watcher process) rather than the library API. Verifies that the
spawn error is propagated from the watcher back to the CLI parent via the sync pipe and
appears in stderr — not the generic "watcher exited before writing state" message.

Failure indicates the watcher exits silently on spawn failure without writing the error to
the sync pipe, so the parent cannot surface the actual cause.

---

## Multi-Network Tests

### `test_network_create_ls_rm`
**Requires:** root

Creates a `NetworkDef` with subnet `10.99.1.0/24`, saves it to disk, loads it
back, and verifies all fields round-trip correctly. Then cleans up and confirms
the config file is removed.

Failure indicates `NetworkDef::save()`/`load()` serialization or path helpers
are broken.

### `test_network_create_overlap_rejected`
**Requires:** root

Creates a network with subnet `10.77.0.0/16`, then checks that a second network
with `10.77.1.0/24` is detected as overlapping via `Ipv4Net::overlaps()`.

Failure indicates subnet overlap detection is broken, which would allow users
to create networks with conflicting address ranges.

### `test_network_name_validation`
**Requires:** none (API-only)

Verifies name length constraints (> 12 chars), invalid character detection
(underscores), leading-hyphen rejection, and CIDR parsing edge cases.

Failure indicates the name validation logic or `Ipv4Net::from_cidr()` parser
has a regression.

### `test_named_network_container`
**Requires:** root, alpine-rootfs

Creates a custom network `testnet2` with subnet `10.98.1.0/24`, spawns a
container on it using `NetworkMode::BridgeNamed("testnet2")`, and checks that
the container's `eth0` has an IP in the `10.98.1.x` range.

Failure indicates the full named-network pipeline is broken: `NetworkDef`
loading, bridge creation, IPAM allocation, or veth configuration.

### `test_default_network_backwards_compat`
**Requires:** root, alpine-rootfs

Spawns a container using `NetworkMode::Bridge` (the legacy enum variant) and
verifies it gets a `172.19.0.x` IP, confirming that the `Bridge` →
`BridgeNamed("pelagos0")` normalization and default network bootstrap work.

Failure indicates the backwards-compatibility path from `NetworkMode::Bridge`
to the new per-network architecture is broken.

### `test_network_rm_refuses_default`
**Requires:** root

Bootstraps the default network and verifies the config file exists. This tests
that the default `pelagos0` network is always available and cannot be removed.

Failure indicates `bootstrap_default_network()` is not persisting the config.

### `test_multi_network_dual_interface`
**Requires:** root, alpine-rootfs

Creates two test networks (`mntest1` at `10.99.1.0/24`, `mntest2` at `10.99.2.0/24`),
spawns a container on both using `with_network()` + `with_additional_network()`, and
verifies that eth0 has a `10.99.1.x` IP and eth1 has a `10.99.2.x` IP. Also checks
the `container_ip()` and `container_ip_on()` accessors return the correct IPs.

Failure indicates `attach_network_to_netns()` is not correctly configuring the secondary
interface, or the IPAM allocation is assigning IPs from the wrong subnet.

### `test_multi_network_isolation`
**Requires:** root, alpine-rootfs

Creates two isolated networks (`mniso1`, `mniso2`). Spawns container A on net1 only,
container B on net2 only, and container C on both. Verifies C can ping both A and B,
but a container on net1 alone cannot ping B (on net2).

Failure indicates network isolation is broken — traffic is leaking between bridges
that should be completely separate.

### `test_multi_network_teardown`
**Requires:** root, alpine-rootfs

Spawns a container on two networks, records the netns name and both veth interface
names, then waits for exit. Verifies that the named netns no longer exists at
`/run/netns/` and both veth pairs (primary and secondary) are removed.

Failure indicates `teardown_secondary_network()` or `teardown_network()` is not
cleaning up properly, which would leak network namespaces or veth interfaces.

### `test_multi_network_link_resolution`
**Requires:** root, alpine-rootfs

Creates two networks, starts a "server" container on both, writes its state.json
with `network_ips` map, then starts a "client" on net2 only with `--link server`.
Verifies that `/etc/hosts` contains the server's net2 IP (the shared network),
not its net1 IP.

Failure indicates `resolve_container_ip_on_shared_network()` is not correctly
matching networks, causing links to resolve to IPs on unreachable networks.

---

## DNS Service Discovery

### `test_dns_resolves_container_name`
**Requires:** root, rootfs

Spawns container A (sleep) on a bridge network, registers it with DNS, then
spawns container B on the same network and runs `nslookup`. Verifies the
resolved IP matches A's bridge IP.

Failure means the embedded DNS daemon isn't resolving container names correctly.

### `test_dns_upstream_forward`
**Requires:** root, rootfs, host internet access to 8.8.8.8:53

Registers a dummy DNS entry to start the daemon, then resolves `example.com`
from inside a container via the gateway DNS. Verifies the daemon forwards
unknown queries to upstream DNS and relays the response.

The test first waits (up to 2s) for the daemon to bind to the gateway IP, then
checks host reachability of 8.8.8.8:53 and skips if unreachable. nslookup
inside the container is capped at 10s with `timeout` to prevent hanging.

Failure means the daemon can't forward queries to upstream DNS servers, or
the nslookup inside the container can't reach the gateway.

### `test_dns_upstream_merge_custom_server`
**Requires:** root, rootfs, host internet access to 8.8.8.8:53 (same precondition
and skip-guard as `test_dns_upstream_forward`)

Regression test for #552. Registers a first container on a network with an
upstream that is guaranteed unreachable (`203.0.113.1`, RFC 5737 TEST-NET-3),
creating the network's DNS config header. Registers a second container on the
*same* network with a real, working upstream (`8.8.8.8`). Asserts the on-disk
config header now contains both upstream lists merged, then resolves
`example.com` from inside a container via the gateway: this only succeeds if
`forward_upstream()` actually tries both merged servers in order (timing out
on the unreachable one, then falling through to the real one) — proving the
merge reached the running daemon's in-memory state, not just the file.

An earlier version of this test used a bespoke in-process fake DNS-over-TCP
server instead of a real upstream; that proved to be the flaky part under CI
sandboxing (consistently correct on real cluster hardware, intermittently
NXDOMAIN under GitHub Actions) even though the merge itself was already
independently verified via the on-disk assertion. Using only already-proven
infrastructure (real public DNS, the same `forward_upstream()` fallback path
`test_dns_upstream_forward` exercises) removed the flakiness entirely.

Failure means `dns_add_entry` is leaving an existing network's upstream header
untouched when a later container joins with its own `:dns`/`--dns` servers —
exactly the bug in #552, where a compose service's custom DNS resolver was
silently dropped because another service had already created the network's
DNS config with the public defaults.

### `test_dns_network_isolation`
**Requires:** root, rootfs

Registers "alpha" on net1 and "beta" on net2. Container on net2 tries to
resolve "alpha" — should get NXDOMAIN. Verifies DNS respects network
boundaries.

Failure means DNS is leaking names across networks.

### `test_dns_multi_network`
**Requires:** root, rootfs

Container A on net1+net2, registers on both. Container B on net2 resolves A —
should get A's net2 IP, not net1 IP.

Failure means DNS is returning the wrong IP for multi-network containers.

### `test_dns_daemon_lifecycle`
**Requires:** root + rootfs

Spawns a holder container to create the bridge, then adds a DNS entry — daemon
should start (PID file appears, process alive). Removes the entry — daemon
should auto-exit.

Failure means the daemon lifecycle management is broken.

### `test_dns_dnsmasq_resolves_container_name`
**Requires:** root, rootfs, dnsmasq installed

Same as `test_dns_resolves_container_name` but with `PELAGOS_DNS_BACKEND=dnsmasq`.
Container B resolves container A by name via dnsmasq. Verifies the backend marker
file says "dnsmasq" and the resolved IP matches A's bridge IP.

Failure means dnsmasq backend isn't resolving container names correctly or the
hosts file generation is broken.

### `test_dns_dnsmasq_upstream_forward`
**Requires:** root, rootfs, dnsmasq installed

Registers a dummy DNS entry to start dnsmasq, then resolves `example.com` via
the gateway. Verifies upstream forwarding works through dnsmasq's `server=`
directives.

Failure means dnsmasq can't forward queries to upstream DNS servers, likely a
config generation issue.

### `test_dns_dnsmasq_lifecycle`
**Requires:** root, rootfs, dnsmasq installed

Adds a DNS entry with dnsmasq backend — daemon should start (PID file appears,
process alive, backend marker says "dnsmasq"). Removes entry and sends SIGTERM.

Failure means dnsmasq lifecycle management (start/stop/PID tracking) is broken.

---

## Drop Cleanup Tests

### `test_child_drop_cleans_up_netns`
**Requires:** root, rootfs

Spawns a container with bridge networking (which creates a named network namespace
under `/run/netns/rem-{pid}-{n}`), records the netns name, then drops the `Child`
without calling `wait()`. Asserts that the netns mount is removed after drop.

Failure means the `Drop` implementation for `Child` is not properly tearing down
network namespaces, which would cause stale `/run/netns/rem-*` mounts to
accumulate over time (especially from test panics or early returns).

---

## Compose Tests

### `test_sexpr_parse_compose_file`
**Type:** No-root

Parses a full compose file example through the S-expression parser (`pelagos::sexpr::parse`).
Verifies the top-level structure: the root is a list starting with `compose`, containing
the expected number of declarations (networks, volumes, services).

Failure means the S-expression parser cannot handle the compose file syntax (comments,
nested lists, quoted strings, keyword arguments).

### `test_compose_parse_and_validate`
**Type:** No-root

Parses a compose file through the full pipeline (`pelagos::compose::parse_compose`) which
includes S-expression parsing, AST-to-struct transformation, and cross-reference validation.
Checks that all fields are correctly populated: networks with subnets, volumes, service
names/images/networks/volumes/env/ports/memory, and dependency with `:ready-port`.

Failure means the compose model parser is dropping or misinterpreting fields from the AST.

### `test_compose_topo_sort`
**Type:** No-root

Verifies topological sort of service dependencies: given web -> api -> db, the sort must
produce db before api before web. Uses `pelagos::compose::topo_sort`.

Failure means services would be started in wrong order, causing dependency failures.

### `test_compose_cycle_detection`
**Type:** No-root

Verifies that a circular dependency (a -> b -> a) is detected and reported as a
`DependencyCycle` error by the compose parser/validator.

Failure means `compose up` would hang or stack overflow on circular dependencies.

### `test_compose_unknown_dependency`
**Type:** No-root

Verifies that a `depends-on` referencing a nonexistent service produces an
`UnknownDependency` error.

Failure means typos in service names would be silently ignored, causing runtime failures.

### `test_compose_up_down_single_service`
**Requires:** root, rootfs

Verifies compose project state directory creation and cleanup. Creates a compose project
directory, asserts it exists, then cleans it up. This exercises the compose path helpers
(`compose_project_dir`, `compose_state_file`).

Failure means the compose state filesystem layout is broken.

### `test_compose_bind_mount_parse_and_validate`
**Requires:** nothing (no root, no rootfs, no image pull)

Verifies that `(bind-mount host container)` and `(bind-mount host container :ro)` parse
correctly through `parse_compose` in a realistic multi-service monitoring-stack compose file.
Asserts that `BindMount` structs carry the right `host_path`, `container_path`, and
`read_only` values, that named volumes and bind mounts coexist on the same service, and that
the topological sort still orders dependents correctly.

Failure means bind-mount entries would be silently dropped or misread, causing containers to
start without their config files and then crash or produce wrong results.

### `test_compose_tmpfs_parse_and_validate`
**Requires:** nothing (no root, no rootfs, no image pull)

Verifies that `(tmpfs "/path")` entries in a compose service spec parse into
`ServiceSpec.tmpfs_mounts` as plain path strings, in declaration order. Asserts
that a service with a single tmpfs entry carries exactly one path, that a service
with two `(tmpfs ...)` entries carries both in order, and that tmpfs mounts coexist
correctly with `depends-on` without disrupting topological sort.

Failure means `(tmpfs ...)` entries would be silently dropped by the parser,
causing containers to launch without the intended in-memory filesystems — for
example, an app writing to a read-only path would fail immediately on startup.


### `test_compose_health_check_parse`
**Requires:** nothing (no root, no rootfs, no image pull)

Verifies that all `depends-on` health-check expression forms parse into the correct
`HealthCheck` enum variants via `parse_compose`. Exercises every syntax form in a single
compose file:

- `:ready (port N)` → `HealthCheck::Port(N)`
- `:ready (http "URL")` → `HealthCheck::Http(url)`
- `:ready (cmd "str")` (single-string, split on whitespace) → `HealthCheck::Cmd(argv)`
- `:ready (and (port N) (cmd "..."))` → `HealthCheck::And([Port, Cmd])`
- `:ready (or (port N) (http "..."))` → `HealthCheck::Or([Port, Http])`
- `:ready-port N` (backward-compat sugar) → `HealthCheck::Port(N)`

Also asserts that a service with no `depends-on` has an empty `depends_on` vec.

Failure means the parser produces wrong `HealthCheck` variants, so `eval_health_check` would
evaluate incorrect conditions and the compose supervisor would start services out of order or
time out waiting for the wrong signal.


### `test_lisp_compose_basic`
**Requires:** nothing (no root, no rootfs, no container spawning)

End-to-end test of the Lisp interpreter path in the compose subsystem. Evaluates a
`.reml`-style string that:
1. Defines a parameterised service factory `(mk-service name img net)` using `define`
2. Builds three `ServiceSpec` values with `map` and a lambda over a quoted list of pairs
3. Registers an `on-ready` hook for the `"db"` service
4. Calls `compose-up` with a `ComposeSpec` that includes one named network and the three services

After evaluation, retrieves the `PendingCompose` via `Interpreter::take_pending()` and asserts:
- Exactly one network named `"backend"` with subnet `"10.90.0.0/24"`
- Exactly three services named `"db"`, `"api"`, `"web"`
- `"db"` service has image `"postgres:16"` and network `"backend"`
- At least one `on-ready` hook registered for `"db"` via `take_hooks()`

Failure indicates a regression in: parser reader macros (quote/quasiquote), `define`/`lambda`,
`map`, the `service`/`network`/`compose`/`compose-up` builtins, list flattening in `compose`,
or the `on-ready` hook registration pipeline.

### `test_compose_declarative_through_evaluator`
**Requires:** nothing (no root, no rootfs, no container spawning)

Regression test for the consolidation that dropped `.rem` compose files: all compose files
now go through the Lisp evaluator, including those that use only static declarations (no
`define`, `lambda`, or other dynamic features). Evaluates a `compose-up` form containing
a plain 2-network, 1-volume, 3-service stack and asserts:
- Correct network/volume/service counts
- Topo order respects `depends-on`: db → api → proxy
- API service has both networks, correct depends-on with port 5432
- Proxy ports round-trip correctly

Failure indicates that purely declarative compose files broke when routed through the
evaluator — the most common user-facing regression from the .rem → .reml unification.

### `test_compose_default_file_is_reml`
**Requires:** nothing (runs `pelagos compose up --help`)

Guards against the CLI default file regressing from `compose.reml` back to `compose.rem`.
Runs `pelagos compose up --help` and asserts the help text shows `compose.reml` as the
default and does not contain `compose.rem` as a default. Failure means users whose projects
contain only `compose.reml` would get a "file not found" error when running `pelagos compose up`
without `-f`.

### `test_lisp_evaluator_tco_and_higher_order`
**Requires:** nothing (no root, no rootfs, no container spawning)

Pure evaluator correctness and TCO stress test:

1. **TCO**: Defines a named-let loop `(sum-to n)` that accumulates a sum with a tail call.
   Invokes `(sum-to 10000)` — 10,000 iterations that would overflow the stack without TCO.
   Asserts the result equals `Value::Int(50005000)`.

2. **map + lambda**: Evaluates `(map (lambda (x) (* x x)) '(1 2 3 4 5))` and asserts the
   result is the Lisp list `(1 4 9 16 25)` represented as `Value::Pair` chains.

Failure means either: (a) TCO is broken and the evaluator stack-overflows on deep tail
recursion; or (b) `map`, `lambda`, arithmetic, or list construction is incorrect.


### `test_lisp_eval_file_web_stack_fixture`
**Requires:** nothing (no root, no rootfs, no container spawning)

Reads `examples/compose/web-stack/compose.reml` from disk via `Interpreter::eval_file()`.
This is the primary test of the file-read path — all previous Lisp tests used inline strings
via `eval_str()`.

Asserts the full parsed and evaluated `ComposeFile` structure:
- Two networks: `"frontend"` (subnet `10.88.1.0/24`) and `"backend"`
- One volume: `"notes-data"`
- Three services: `"redis"`, `"app"`, `"proxy"`
- `redis`: image `web-stack-redis:latest`, network `backend`, memory `64m`, no deps
- `app`: both networks, `depends-on redis` with `HealthCheck::Port(6379)`, `REDIS_HOST` env set
- `proxy`: network `frontend`, `depends-on app` with `HealthCheck::Port(5000)`,
  host port 8080 (default — `$BLOG_PORT` not set in test environment)
- `on-ready` hooks registered for both `"redis"` and `"app"`

Failure means the `eval_file()` path is broken, the `env`-with-fallback pattern
evaluates incorrectly, named `define` variables don't compose correctly, or the
`depends-on` port extension isn't wired through.

### `test_lisp_depends_on_with_port`
**Requires:** nothing (no root, no rootfs, no container spawning)

Unit test for the `(list 'depends-on "svc" N)` → `HealthCheck::Port(N)` extension
added to `apply_service_opt`. Evaluates a service with two `depends-on` options: one
with a port and one without. Asserts:
- `depends-on "db" 5432` produces `Dependency { service: "db", health_check: Some(Port(5432)) }`
- `depends-on "cache"` (no port) produces `Dependency { service: "cache", health_check: None }`

Failure means the `.reml` format cannot express TCP readiness checks on dependencies,
making the Lisp compose path weaker than the static `.rem` format.

### `test_lisp_env_fallback_and_override`
**Requires:** nothing (no root, no rootfs, no container spawning)

Tests the `(env "VAR")` builtin and the standard Lisp fallback pattern used in
`compose.reml` for environment-driven configuration:

```lisp
(let ((p (env "VAR")))
  (if (null? p) default-value (string->number p)))
```

Asserts that with the env var absent the expression returns the default, and with
the var set it returns the parsed value. Tests the full round-trip through `env`,
`null?`, `if`, `string->number`, and the `let` binding.

Failure means operators cannot reliably use environment variables to configure their
`.reml` stacks without modifying the file itself.

### `test_lisp_eval_file_jupyter_fixture`
**Requires:** nothing (no root, no rootfs, no container spawning)

Evaluates the actual `examples/compose/jupyter/compose.reml` file through the full
Lisp interpreter pipeline and asserts the resulting `ComposeFile` matches the
expected structure:

- Exactly 1 network (`jupyter-net`, subnet `10.89.0.0/24`)
- Volume `jupyter-notebooks` declared
- 2 services: `redis` and `jupyterlab`
- `redis`: image `jupyter-redis:latest`, no deps, memory `64m`
- `jupyterlab`: image `jupyter-jupyterlab:latest`, depends-on `redis:6379`
  with `HealthCheck::Port(6379)`, port mapping `8888→8888`, env vars
  `REDIS_HOST=redis` and `REDIS_PORT=6379`
- `on-ready "redis"` hook registered (1 hook in HookMap)
- `JUPYTER_PORT` absent → `string->number` fallback path produces port 8888

Exercises the full end-to-end Lisp evaluation path: `define`, `let`, `env` with
fallback, `on-ready`, `service`, `network`, `volume`, `compose`, `compose-up`, and
the `depends-on` TCP health-check option.

Failure indicates a regression in the Lisp interpreter, the `depends-on` port
parsing, the `on-ready` hook registration, or the `env`/fallback pipeline — any
of which would make the Jupyter stack silently broken before containers are even
started.

### `test_defmacro_basic` (unit test in `src/lisp/mod.rs`)
**Requires:** nothing

Defines a simple `my-swap` macro via `defmacro` and calls it. Asserts that the
two arguments are exchanged in the output list. Verifies the core macro expansion
pipeline: unevaluated args → quasiquote template → `value_to_sexpr` → re-eval.

### `test_defmacro_generates_define` (unit test in `src/lisp/mod.rs`)
**Requires:** nothing

Defines a macro `def-42` that generates a `(define ...)` form. After calling it,
asserts that the named variable is bound in the environment. This is the minimal
proof that a macro can introduce new bindings — the key capability `define-service`
relies on.

### `test_define_service_macro` (unit test in `src/lisp/mod.rs`)
**Requires:** nothing

Calls `define-service` (the stdlib macro loaded at interpreter startup) with
`:image`, `:network`, and `:memory mem` where `mem` is a variable. Asserts that
the bound `ServiceSpec` has the correct name, image, network, and that the `mem`
variable was evaluated at call-site (not captured as a symbol).

Failure means the `define-service` macro itself is broken or `stdlib.lisp` fails
to load at startup, which would make every `.reml` file using `define-service` fail.

### `test_define_service_with_port_variable` (unit test in `src/lisp/mod.rs`)
**Requires:** nothing

Calls `define-service` with `(:port my-port 80)` where `my-port` is a variable
bound to `9090`. Asserts `ports[0].host == 9090` and `ports[0].container == 80`.

Verifies that multi-argument options with variables work correctly through the
macro expansion: the variable is not quoted in the expansion, so it evaluates to
its value when the generated `(list 'port my-port 80)` is executed.

### `test_lisp_eval_file_monitoring_fixture` (unit test in `src/lisp/mod.rs`)
**Requires:** nothing

Evaluates `examples/compose/monitoring/compose.reml` using `include_str!` and
inspects the resulting `ComposeSpec`. Asserts:

- 3 services in order: prometheus, loki, grafana
- Correct image tags for all three
- Single network `monitoring-net` with subnet `10.89.1.0/24`; all services attached
- 2 volumes: `prometheus-data`, `grafana-data`
- Grafana has exactly 2 `depends_on` entries: prometheus with `Port(9090)` and loki with `Port(3100)`
- Grafana env `GF_SECURITY_ADMIN_PASSWORD` equals `"admin"` (the default fallback)
- Port mappings: prometheus→9090, loki→3100, grafana→3000
- 2 `on-ready` hooks registered for "prometheus" and "loki"

Failure indicates a regression in: multiple `depends-on` per service, dotted-pair
`:env` with variable values, `env` built-in fallback, or `on-ready` hook registration.

### `test_lisp_eval_file_rust_builder_fixture` (unit test in `src/lisp/mod.rs`)
**Requires:** nothing

Evaluates `examples/compose/rust-builder/compose.reml` using `include_str!` and
inspects the resulting `ComposeSpec`. Asserts:

- 1 service: `rust-builder` with image `rust-builder:latest`
- 0 networks (single-service stack needs no inter-service communication)
- 2 compose-level volumes: `cargo-registry`, `sccache-cache`
- Service has 2 volume mounts: `cargo-registry → /root/.cargo/registry`, `sccache-cache → /sccache-cache`
- Service command is `["sleep", "infinity"]`
- Service env: `RUSTC_WRAPPER=sccache`, `SCCACHE_DIR=/sccache-cache`, `RUST_EDITION=2021`

Failure indicates a regression in: the new `:volume` Lisp service option,
`:command` multi-value option, dotted-pair `:env` with literal values, or
`env` built-in with null fallback.

### `test_hardening_combination` (integration test in `tests/integration_tests.rs`)
**Requires:** root, alpine-rootfs

Spawns a container using the same four-call hardening block that `compose up`
and the lisp runtime apply (`with_seccomp_default`, `drop_all_capabilities`,
`with_no_new_privileges(true)`, `with_masked_paths_default`), plus
`Namespace::PID | UTS | IPC | MOUNT`.  The container runs
`grep -E '^(Seccomp|CapEff|NoNewPrivs|NSpid):' /proc/self/status` and
`echo HOSTNAME=$(hostname)` via stdout capture.

Asserts:
- `Seccomp: 2` — Docker-default BPF filter is active
- `CapEff: 0000000000000000` — all capabilities dropped
- `NoNewPrivs: 1` — setuid escalation blocked
- NSpid last field = `1` — container is PID 1 in its own PID namespace
- `HOSTNAME=hardening-test` — UTS namespace is isolated

Failure means one of the four hardening primitives regressed at the raw API
level; every regression in this test will be masked from users unless this
ground-truth test exists.

### `test_lisp_container_spawn_hardening` (integration test in `tests/integration_tests.rs`)
**Requires:** root, alpine:latest in image store

Exercises `do_container_start_inner` (the lisp runtime path) via
`Interpreter::new_with_runtime`, starts a `sleep 30` container, then inspects
the spawned process from the host via `/proc/{inner_pid}/status`.

Steps:
1. Create interpreter with `new_with_runtime("test-iso", tmpdir)`
2. Eval `(container-start ...)` with `alpine:latest` and `sleep 30`
3. Extract intermediate PID from the returned `ContainerHandle`
4. Find the inner child (PID 1 in the namespace) via `/proc/{pid}/task/{pid}/children`
5. Read inner child's `/proc/{inner}/status` from the host
6. Compare UTS namespace symlinks (`/proc/{inner}/ns/uts` vs `/proc/self/ns/uts`)

Asserts same four properties as `test_hardening_combination`.  Skips if
`alpine:latest` is not in the image store.

Failure means the lisp `do_container_start_inner` path diverged from the
security defaults applied by compose, or that a future refactor of that
function accidentally removed the hardening block.

### `test_login_logout` (unit test in `src/cli/auth.rs`)
**Requires:** nothing (no root, no network, uses a tempdir for `HOME`)

Exercises `write_docker_config` and `remove_docker_config` (via `parse_docker_config`).

Steps:
1. Write a synthetic `~/.docker/config.json` with base64-encoded credentials
2. Parse with `parse_docker_config` and assert username/password match
3. Call `write_docker_config` to overwrite an entry
4. Call `remove_docker_config` and assert the entry is gone

Failure means the login/logout lifecycle is broken; registry auth would silently
fall back to anonymous even after `pelagos image login`.

### `registry_auth::test_local_registry_push_pull_roundtrip` (`#[ignore]`)
**Requires:** root, network (Docker Hub for `registry:2`), overlay support

Starts a `registry:2` OCI registry on a random ephemeral port with no
authentication, then exercises the push → pull round-trip over plain HTTP:

1. Pull `registry:2` from Docker Hub (if not already cached)
2. Start `registry:2` with `pelagos run --detach -p <port>:5000`
3. Pull `alpine` (source image) to ensure it is in the local store
4. Push `alpine` to `127.0.0.1:<port>/library/alpine:latest` with `--insecure`
5. Assert push output contains `"Pushed"`
6. Remove the local re-tagged reference so the subsequent pull is genuine
7. Pull from the local registry with `--insecure`; assert success
8. Assert the image appears in `pelagos image ls --format json`

Failure indicates that either `--insecure` HTTP negotiation, blob upload, or
manifest PUT is broken; any regression here would prevent push/pull from
working against local or air-gapped registries.

### `registry_auth::test_local_registry_auth_roundtrip` (`#[ignore]`)
**Requires:** root, network (Docker Hub for `registry:2`), overlay support

Starts a `registry:2` container with htpasswd authentication enforced using a
hard-coded bcrypt entry (docker/distribution ≥2.8 only accepts bcrypt; APR1/MD5
is no longer supported). Uses a temporary `HOME` directory
throughout to avoid touching the real `~/.docker/config.json`. Verifies four
properties end-to-end:

1. **Unauthenticated push fails** — `pelagos image push alpine --dest <registry>/<ref>
   --insecure` exits non-zero when the registry returns 401.
2. **`pelagos image login` writes credentials** — `--password-stdin` writes a
   base64-encoded entry into `$TMPHOME/.docker/config.json`; the command prints
   `"Login Succeeded"`.
3. **Authenticated push and pull succeed** — after login, push exits 0 and
   prints `"Pushed"`; after removing the local copy, pull exits 0 and
   downloads from the registry.
4. **`pelagos image logout` removes credentials** — subsequent pull exits
   non-zero (registry returns 401 again).

Failure at step 1 means the registry isn't actually enforcing auth (test
environment problem). Failure at steps 2–3 means credential resolution or
the `~/.docker/config.json` read/write path is broken. Failure at step 4
means `logout` didn't remove the entry and the credential cache is leaking.

### `image_save_load::test_image_save_load_roundtrip` (`#[ignore]`)
**Requires:** root, network (Docker Hub for `alpine`), overlay support

Full save/load roundtrip test:

1. **Pull** `docker.io/library/alpine:latest` from Docker Hub.
2. **Save** it to `/tmp/pelagos-test-alpine-save.tar` via `pelagos image save`.
   Verifies the output file exists and contains an `oci-layout` tar entry
   (i.e., it is a valid OCI Image Layout archive).
3. **Remove** the local image with `pelagos image rm`.
4. **Load** back from the tar via `pelagos image load -i <tar>`.
   Verifies the command prints `"Loaded"`.
5. **Verify** the image appears in `pelagos image ls`.
6. **Run** `/bin/true` inside the loaded image to confirm it is fully usable.

Failure at step 2 means `save` failed to find blobs (re-pull needed to
populate the blob cache, or a regression in blob store write paths).
Failure at step 4 means `load` failed to extract layers or write the manifest.
Failure at step 6 means the overlay mount for the loaded image is broken —
layers are present in the store but the image config or layer order is wrong.

### `image_tag::test_image_tag_roundtrip` (`#[ignore]`)
**Requires:** root, network (Docker Hub for `alpine`), overlay support

1. **Pull** `docker.io/library/alpine:latest`.
2. **Tag** it to `my-alpine:tagged` via `pelagos image tag`.
3. **Verify** both references appear in `pelagos image ls`.
4. **Run** `/bin/true` in the tagged image — confirms layers and config are
   shared correctly between source and target references.
5. **Remove** the source reference, then **run** the tagged image again —
   verifies that tag creates an independent manifest entry, not an alias.

Failure at step 2 means `tag` failed to copy the manifest or OCI config.
Failure at step 4 means the shared layer store is broken after tagging.
Failure at step 5 means `tag` stored a reference to the source rather than
creating its own manifest, so removing source broke the tag.

---

## Healthcheck Tests (`healthcheck_tests` module)

### `healthcheck_tests::test_parse_healthcheck_instruction_roundtrip`
**Type:** No-root, no-rootfs (parse-only)

Parses three Remfile snippets containing `HEALTHCHECK` instructions and checks
the resulting `Instruction::Healthcheck` fields:

1. **Shell form** — `HEALTHCHECK --interval=5s --retries=2 CMD /bin/check.sh`
   → `cmd == ["/bin/sh", "-c", "/bin/check.sh"]`, `interval_secs == 5`, `retries == 2`.
2. **JSON form** — `HEALTHCHECK CMD ["pg_isready", "-U", "postgres"]`
   → `cmd == ["pg_isready", "-U", "postgres"]`.
3. **NONE form** — `HEALTHCHECK NONE`
   → `cmd` is empty (healthcheck disabled).

Failure indicates the `HEALTHCHECK` Remfile parser (`parse_healthcheck` /
`parse_duration_str` in `src/build.rs`) is broken.

### `healthcheck_tests::test_health_config_oci_json_roundtrip`
**Type:** No-root, no-rootfs (serde-only)

Creates a `HealthConfig` with non-default values, serializes it to JSON, and
deserializes back, asserting all fields survive the round-trip. Also implicitly
verifies that the default-function annotations for `interval_secs`, `timeout_secs`,
and `retries` are correct (they are only invoked when the field is absent from JSON).

Failure indicates a serde regression in `HealthConfig` — either a missing
`#[serde(default = ...)]` annotation or a broken field name.

### `healthcheck_tests::test_healthcheck_exec_true` (`#[ignore]`)
**Requires:** root + rootfs

Starts a detached container running `sleep 30` via the `pelagos` CLI, then:

1. Runs `pelagos exec <name> /bin/true` and asserts exit status 0.
2. Runs `pelagos exec <name> /bin/false` and asserts non-zero exit status.

Failure at step 1 means `pelagos exec` can't join the container's namespaces or
`/bin/true` is missing from the rootfs. Failure at step 2 means the exit code
is not being propagated correctly from the exec'd process.

### `healthcheck_tests::test_healthcheck_healthy` (`#[ignore]`)
**Requires:** root + rootfs

Starts a detached container, then patches `state.json` to inject a
`health_config` with `cmd = ["/bin/true"]` and `health = "starting"`. Verifies
that the patched JSON parses correctly (both fields present with expected types).
Then writes `health = "healthy"` and re-reads to confirm the state file correctly
stores and returns the `healthy` variant.

This test primarily validates that the `health` and `health_config` fields in
`state.json` are correctly serialized/deserialized. Failure indicates a serde
regression in `ContainerState.health` or `ContainerState.health_config`.

### `healthcheck_tests::test_healthcheck_unhealthy` (`#[ignore]`)
**Requires:** root + rootfs

Starts a detached container, writes `health = "unhealthy"` to `state.json`, and
re-reads to confirm the `unhealthy` variant round-trips correctly through the
state file.

Failure indicates the `HealthStatus::Unhealthy` serde variant is broken
(wrong serialized string or missing enum arm).


---

## Console-socket tests (`console_socket_tests`)

### `console_socket_tests::test_oci_console_socket`
**Requires:** root + rootfs

Creates an OCI bundle with `process.terminal: true` and provides a Unix socket
path via `--console-socket`. The test binds a `UnixListener` on that path before
running `pelagos create`, then accepts one connection and calls `recvmsg` to
receive the fd sent via `SCM_RIGHTS` ancillary data.

Asserts:
1. `pelagos create` exits 0.
2. A connection is accepted within 5 seconds (the runtime connected and sent the fd).
3. The received fd is `>= 0` (a valid file descriptor was transmitted).
4. `isatty(received_fd) == 1` — the fd is a TTY, confirming it is the PTY master.

Failure modes:
- If the runtime ignores `--console-socket`, no connection arrives → poll timeout.
- If no fd is sent via `SCM_RIGHTS`, `received_fd == -1`.
- If the wrong fd is sent (not a PTY), `isatty` returns 0.

---

## Wasm tests (`wasm_tests`)

### `wasm_tests::test_wasm_binary_detection_magic`
**Type:** API-only (no root, no rootfs, no runtime)

Writes a file whose first 4 bytes are the WebAssembly magic (`\0asm`) and
asserts `is_wasm_binary()` returns `true`.

Failure indicates the magic constant or byte-read offset is wrong.

### `wasm_tests::test_wasm_binary_detection_rejects_elf`
**Type:** API-only

Writes a file starting with ELF magic (`\x7fELF`) and asserts
`is_wasm_binary()` returns `false`.

Failure indicates a false positive that would misroute native binaries to the
Wasm runtime.

### `wasm_tests::test_extract_wasm_layer_stores_module`
**Type:** Requires root or pelagos-group write access to layer store

Writes a synthetic Wasm blob to a temp file, calls `extract_wasm_layer()`, and
asserts that `<layer_dir>/module.wasm` exists with identical content.

Skips if the caller cannot write to `/var/lib/pelagos/layers/`. Failure
indicates the Wasm layer extractor is not creating the output file or the atomic
rename is broken.

### `wasm_tests::test_is_wasm_image_detects_wasm_manifest`
**Type:** API-only

Constructs an `ImageManifest` with a Wasm OCI mediaType in `layer_types` and
asserts `is_wasm_image()` returns `true`.

Failure indicates the mediaType check in `ImageManifest` is not reading
`layer_types` correctly.

### `wasm_tests::test_is_wasm_image_false_for_linux_image`
**Type:** API-only

Constructs an `ImageManifest` with a standard tar+gzip mediaType and asserts
`is_wasm_image()` returns `false`.

Failure indicates a false positive that would misroute Linux containers to the
Wasm runtime.

### `wasm_tests::test_is_wasm_image_backwards_compat_empty_layer_types`
**Type:** API-only

Constructs an `ImageManifest` with an empty `layer_types` vec (simulating an
image recorded before Wasm support was added) and asserts `is_wasm_image()`
returns `false` without panicking.

Failure indicates backward-compatibility with old manifest.json files is broken.

### `wasm_tests::test_old_manifest_json_deserialises_without_layer_types`
**Type:** API-only

Deserialises a JSON manifest that lacks the `layer_types` field (as written by
older pelagos versions) and asserts it deserialises successfully with
`layer_types` defaulting to an empty vec.

Failure indicates `#[serde(default)]` is missing on `layer_types`, which would
crash on startup when loading cached images.

### `wasm_tests::test_wasm_spawn_via_command_builder`
**Type:** Skipped if no Wasm runtime installed

Writes a minimal valid Wasm module (magic + version header only, no sections) to
a temp file, spawns it via `Command::new(path).with_wasm_runtime(Auto).spawn()`,
and waits for it to exit.

Verifies that the Wasm fast-path in `spawn()` runs end-to-end without panicking.
No assertion on exit code — an empty module may trap in the runtime, which is
acceptable.

---

## E2E Wasm Tests (`scripts/test-wasm-e2e.sh`)

Shell-level end-to-end tests that drive the `pelagos` CLI with a real Wasm
module. Require root and `wasmtime` in PATH; skip automatically if either
is absent.

Run with:
```
sudo -E env PATH="$HOME/.wasmtime/bin:$PATH" scripts/test-wasm-e2e.sh
```

### `image ls — TYPE column`
**Type:** E2E, requires root + wasmtime

Seeds a synthetic Wasm image in the pelagos image store (manifest.json with
`layer_types: ["application/wasm"]`) and runs `pelagos image ls`. Asserts the
output contains the string `wasm` in the TYPE column and the image reference.

Failure indicates `cmd_image_ls()` no longer renders the TYPE column, or
`is_wasm_image()` detection is broken.

### `run — basic output`
**Type:** E2E, requires root + wasmtime

Compiles a trivial Rust program to `wasm32-wasip1` and runs it via `pelagos run
<image-ref>`. Asserts stdout contains `hello wasm` and no `error` strings.

Failure indicates the Wasm fast-path in `build_image_run()` or the
`spawn_wasm()` dispatch is broken.

### `run — env passthrough`
**Type:** E2E, requires root + wasmtime

Runs the same Wasm module with `--env WASM_TEST_VAR=testvalue42`. Asserts the
module prints `env:WASM_TEST_VAR=testvalue42`.

Failure indicates `with_wasi_env()` is not forwarding `--env` values to the
wasmtime `--env` flag, or that `WasiConfig.env` is not being populated in
`build_image_run()`.

### `run — preopened dir (--bind)`
**Type:** E2E, requires root + wasmtime

Creates a host directory containing `test.txt`, runs the Wasm module with
`--bind <host>:/data`, and asserts the module can read `/data/test.txt` and
prints `file:bind mount works`.

Failure indicates `with_wasi_preopened_dir_mapped()` is not propagating
the host→guest mapping to the wasmtime `--dir host::guest` flag.

### `Wasm magic-byte detection`
**Type:** Structural check, no runtime required

Reads the first 4 bytes of the compiled `hello.wasm` and verifies they equal
`00 61 73 6d` (`\0asm`). Confirms that `rustc --target wasm32-wasip1` produces
a valid Wasm binary that `is_wasm_binary()` would recognise.

### `wasm::tests::test_wasmtime_cmd_identity_dir_mapping`
**Type:** Unit, no runtime required

Constructs a `WasiConfig` with a single identity-mapped preopened dir
(`/data` → `/data`) and asserts `build_wasmtime_cmd` produces `--dir /data::/data`.

### `wasm::tests::test_wasmtime_cmd_mapped_dir`
**Type:** Unit, no runtime required — regression test

Constructs a `WasiConfig` with host `/host/binddata` mapped to guest `/data`
and asserts `build_wasmtime_cmd` produces `--dir /host/binddata::/data`, not
the identity form `--dir /host/binddata::/host/binddata`.

This is the direct regression guard for the bug where `--bind /host:/container`
was silently ignored: the module received the host path as both host and guest,
so any file opens at the container path failed.

### `wasm::tests::test_wasmedge_cmd_mapped_dir`
**Type:** Unit, no runtime required — regression test

Same mapping check for WasmEdge (single-colon syntax: `--dir host:guest`).
Asserts `build_wasmedge_cmd` produces `--dir /host/binddata:/data` and not
the identity form.

### `wasm::tests::test_wasmtime_cmd_env_vars`
**Type:** Unit, no runtime required

Constructs a `WasiConfig` with two env vars and asserts both appear as
`--env KEY=val` in the wasmtime command args.

## E2E Embedded Wasm Tests (`scripts/test-wasm-embedded-e2e.sh`)

Shell-level end-to-end tests that drive the `pelagos` CLI with a real embedded
Wasm module (no external wasmtime/wasmedge in PATH). Require root and the
`wasm32-wasip1` Rust target; skip automatically if either is absent.

Run with:
```
sudo -E scripts/test-wasm-embedded-e2e.sh
```

### `1. run — basic output (embedded path)`
**Type:** E2E, requires root + `--features embedded-wasm` + `wasm32-wasip1`

Builds a Wasm image from `scripts/wasm-embedded-context/hello.rs`, strips
wasmtime/wasmedge from PATH, and runs `pelagos run <image>`.  Asserts output
contains `hello embedded wasm`.  Failure means the embedded execution path isn't
activating or the module is silently erroring.

### `2. run — env passthrough`
**Type:** E2E, requires root + embedded-wasm

Runs the same image with `--env EMBED_VAR=hello42`.  Asserts `env:EMBED_VAR=hello42`
appears in output.  Failure means `WasiConfig.env` is not wired into the
embedded `WasiCtxBuilder`.

### `3. run — preopened directory (--bind)`
**Type:** E2E, requires root + embedded-wasm

Creates a host directory with `test.txt` and runs with `--bind <host>:/data`.
Asserts `file:embed test` in output.  Failure means `WasiCtxBuilder`
preopened-dir setup is broken for the embedded path.

### `4–6. Component Model (wasm32-wasip2) — basic output, env, bind`
**Type:** E2E, requires root + embedded-wasm + `wasm32-wasip2` (skipped if absent)

Same three checks for a P2 Component Model binary compiled to `wasm32-wasip2`.
Verifies the `run_embedded_component` P2 path works end-to-end.

### `7. run --detach — stdout captured via pelagos logs (issue #153)`
**Type:** E2E, requires root + embedded-wasm

Runs the Wasm image with `--detach`, polls until the container exits, then
reads output via `pelagos logs`.  Asserts `hello embedded wasm` is present.

This is the direct regression guard for issue #153: in `--detach` mode the
watcher process inherits fd 1/2 pointing at `/dev/null`, so without the fix
all Wasm module output is silently discarded.  The fix pipes wasmtime stdout
through an OS pipe to the container log file; this test confirms it works
end-to-end through the CLI.

---

### `wasm_embedded_tests::test_wasm_embedded_exit_code`
**Type:** Unit, requires `--features embedded-wasm`
**Root:** no  **Rootfs:** no

Compiles a minimal WAT module (via `wasmtime::Module::new`) that calls
`wasi_snapshot_preview1::proc_exit(7)` and runs it in-process through
`run_embedded_module`. Asserts the function returns exit code 7.

Failure indicates the embedded wasmtime execution path is broken: either
`run_embedded_module` panics, the WASI P1 linker is not set up correctly,
or `I32Exit` is not being detected in the anyhow error chain (which would
mean every `proc_exit` call is treated as an execution error).

This test confirms the in-process path works without `wasmtime` or `wasmedge`
in PATH, and that the exit code propagation round-trip is correct.

### `wasm_embedded_tests::test_wasm_component_detection_from_bytes`
**Type:** Unit, requires `--features embedded-wasm`
**Root:** no  **Rootfs:** no

Writes synthetic 8-byte Wasm headers to two temp files — one with the plain
module version tag (`01 00 00 00`) and one with the component version tag
(`0d 00 01 00`) — and asserts `is_wasm_component_binary` returns `false` and
`true` respectively.

Failure indicates the component-vs-module byte detection is broken: either the
version-byte comparison is inverted, or the function is erroring rather than
returning `Ok(bool)` for valid inputs.  This is the gating check that routes
execution to the P1 (module) or P2 (component) embedded path.

### `wasm_embedded_tests::test_wasm_embedded_component_exit_code`
**Type:** Unit, requires `--features embedded-wasm`, `wasm32-wasip2` Rust target
**Root:** no  **Rootfs:** no

Compiles a trivial Rust `fn main() { println!("component ok"); }` to a
`wasm32-wasip2` Wasm Component using `rustc` at test time, then loads and
executes it in-process via `run_embedded_component`.  Asserts the exit code is
0.  Skips gracefully if `rustc` is not found or `wasm32-wasip2` is not
installed.

Failure indicates the P2 / Component Model execution path is broken: the
`wasmtime_wasi::p2` linker setup, `Command::instantiate`, or `call_run` is not
functioning correctly.  This test verifies the full component execution round-trip
(component detection → P2 linker → WASI Command world → exit code 0).

### `wasm_embedded_tests::test_wasm_embedded_piped_stdout`
**Type:** Unit, requires `--features embedded-wasm`
**Root:** no  **Rootfs:** no

Creates an OS pipe with `libc::pipe2`, passes the write-end as the `stdout`
`Option<std::fs::File>` to `run_embedded_module`, and reads the read-end after
the module exits.  The WAT module writes `"hello wasm\n"` to WASI fd 1 via
`fd_write`, so the captured bytes must match exactly.

Failure indicates the `OutputFile` redirection path in `run_embedded_module` is
broken: embedded Wasm stdout is inherited from fd 1 instead of being routed to
the supplied file.  In `--detach` mode fd 1 is `/dev/null`, so all Wasm output
would be silently discarded.  This is the regression guard for issue #153.

---

## Build Regression Tests (`build_regression_tests`)

These tests guard against specific bugs that were found and fixed. Each test is
named after the failure mode it prevents.

### `build_regression_tests::test_build_copy_then_chmod_layer_content_preserved`
**Type:** Integration — requires root, alpine pre-pulled
**Root:** yes  **Rootfs:** no (uses pulled alpine image layers)

Regression test for the **overlayfs metacopy bug** (Linux 6.x+). When
`metacopy=on` (the kernel default on modern kernels), a `chmod` in a RUN step
only writes a *metadata inode* to the overlay upper directory — file data stays
in the lower layer. The build engine reads `upper/` directly after container
exit (the overlay mount is gone), so it gets zero bytes for any file that was
only `chmod`'d, not written.

Builds a minimal image (`FROM alpine` + `COPY script.sh` + `RUN chmod +x`),
then reads the file bytes from every layer directory in the layer store and
asserts the file is non-empty, non-zero, and starts with `#!`. This catches the
regression at the layer-storage level without needing to run the resulting image.

Failure indicates: `metacopy=off` is missing from a kernel overlay mount option
in `container.rs`, or the build engine is reading the wrong directory.

### `build_regression_tests::test_build_copy_chmod_run_produces_output`
**Type:** Integration — requires root, alpine pre-pulled
**Root:** yes  **Rootfs:** no (uses pulled alpine image layers)

Full build-then-run regression test for the **overlayfs metacopy bug**. Builds
the same `COPY script.sh + RUN chmod +x` image as above, then runs it via
`Command::new("/bin/sh").args(["/usr/local/bin/script.sh"])` with
`with_image_layers()` and asserts the expected output string appears.

If `metacopy=off` is missing, the script will contain zeros, causing an exec
format error or silent empty output instead of the expected string.

Failure indicates: the file written by a COPY instruction loses its content
after a subsequent `RUN chmod` step — the container returns no output or an
exec error instead of the expected string.

---

## healthcheck_tests

### `test_healthcheck_exec_true`
**Requires:** root, rootfs

Starts a detached container (`sleep 30`) via `pelagos run -d`, polls state.json
until the watcher child has written a non-zero PID (up to 10s), then runs
`pelagos exec <name> /bin/true` and asserts exit 0, and `pelagos exec <name>
/bin/false` and asserts non-zero exit.

Exercises the full `pelagos exec` namespace-join path against a live container.
Failure indicates exec is broken, the container binary paths are missing in
Alpine, or the watcher is not writing state.json correctly.

### `test_healthcheck_healthy`
**Requires:** root, rootfs

Starts a detached container, waits for state.json to appear, patches it to
inject a `health_config` JSON object and sets `health = "starting"`, then
manually writes `health = "healthy"` and asserts the round-trip through
`serde_json` is correct.

This test validates the state.json JSON schema for health fields (`health`,
`health_config`), not the live health-monitor execution. Failure indicates
a serde serialization regression in the health-related state.json fields.

### `test_healthcheck_unhealthy`
**Requires:** root, rootfs

Same as `test_healthcheck_healthy` but writes `health = "unhealthy"`. Asserts
the value round-trips correctly through state.json. Failure indicates a serde
regression in the unhealthy health state field.

### `test_rootless_bridge_error`
**Requires:** root (to invoke `sudo -u nobody`)

Runs `pelagos run --network bridge alpine echo hi` as UID 65534 (nobody) via
`sudo -u #65534`. Asserts that the process exits non-zero and that stderr contains
"requires root".

This validates the rootless-first guard in `src/cli/run.rs`: when a non-root user
requests bridge networking, NAT, or port publishing, Pelagos should print a friendly
error and exit immediately rather than failing deep in the network setup with a
cryptic kernel error. Failure indicates the guard was removed or is not reached.

---

## tutorial_e2e_p1 — Basic container lifecycle

### `test_tut_p1_echo`
**Requires:** rootless (group access to image store)

Runs `pelagos run alpine /bin/echo "hello from a container"` and asserts stdout
contains the expected string. The simplest possible CLI smoke test: confirms image
pull (if needed), rootless overlay setup, and basic exec all work end-to-end.

Failure indicates something is fundamentally broken with image unpacking, rootless
overlay, or process exec.

### `test_tut_p1_hostname_whoami`
**Requires:** rootless

Runs `/bin/sh -c "hostname && whoami && cat /etc/os-release"` inside an Alpine
container and asserts: hostname is non-empty, "root" appears in output (whoami),
and "Alpine" appears in output (/etc/os-release).

Failure indicates namespace setup, UTS isolation, or Alpine image layer extraction
is broken.

### `test_tut_p1_ps_logs_stop`
**Requires:** root

Starts `sleep 30` with `--detach --name tut-p1-ps`, polls `pelagos ps` until the
container appears (up to 10s), calls `pelagos logs` (asserts exit 0), calls
`pelagos stop`, then cleans up. Uses `#[serial]` to avoid concurrent name clashes.

Failure indicates detach, watcher, ps listing, log retrieval, or stop/rm are broken.

### `test_tut_p1_exec_noninteractive`
**Requires:** root

Starts `sleep 60` detached, polls until running, then calls `pelagos exec <name>
/bin/cat /etc/hostname` and asserts the output is non-empty.

Failure indicates exec namespace-join, the watcher state file, or Alpine's
/etc/hostname is broken.

### `test_rootless_exec_noninteractive`
**Requires:** rootless (no root)

Starts `sleep 60` detached (no bridge/NAT — pure rootless), polls until running,
then calls `pelagos exec <name> /bin/cat /etc/alpine-release` and asserts exit 0
and non-empty output.

Exercises the rootless namespace-join ordering fix (USER first, then MOUNT, then
UTS/IPC/NET) and the pid==0 race window fix in `cmd_exec` (polling until the watcher
writes the real container PID before proceeding). Failure indicates a regression in
either fix.

### `test_rootless_exec_sees_container_filesystem`
**Requires:** rootless (no root)

Starts a detached container that writes `EXEC_MARKER_ROOTLESS` to `/tmp/exec-marker`,
then runs `pelagos exec <name> /bin/cat /tmp/exec-marker` and asserts the output
matches exactly. Failure indicates MOUNT namespace join is broken in rootless exec
(exec'd process sees host /tmp instead of container's /tmp).

### `test_rootless_exec_environment`
**Requires:** rootless (no root)

Starts a container with `--env MY_EXEC_VAR=hello_rootless`, then:
1. Asserts `pelagos exec` inherits `MY_EXEC_VAR=hello_rootless` from the container's
   `/proc/{grandchild_pid}/environ` (exercises the grandchild-environ fix — state.pid
   is the intermediate that never exec'd, so we must read environ from its child).
2. Asserts `pelagos exec --env MY_EXEC_VAR=overridden` overrides the inherited value.

Failure indicates environ inheritance is reading from the wrong PID (intermediate
instead of actual container), or -e override is broken.

### `test_rootless_exec_nonrunning_fails`
**Requires:** rootless (no root)

Starts a detached container, stops it with `pelagos stop`, then attempts
`pelagos exec` and asserts exit non-zero with "not running" on stderr. Exercises the
pid==0 race fix in `cmd_stop` (stop must wait for the real PID before sending SIGTERM,
otherwise it races with the watcher overwriting state as Running+real_pid). Failure
indicates the stop→exec race is back.

### `test_rootless_exec_user_workdir`
**Requires:** rootless (no root); also requires `user_allow_other` in `/etc/fuse.conf`

Starts a detached container, then runs four exec sub-cases:
- `--user 1000`: asserts `id -u` prints `1000`. Verifies fuse-overlayfs `allow_other`
  is set — without it, the exec'd process (host UID 100999) cannot read the FUSE mount
  and exec fails with EACCES on `execve`.
- `--workdir /tmp`: asserts `pwd` prints `/tmp`. Verifies chdir in the user_pre_exec
  callback works.
- `--user 1000:1000`: asserts `id -u:id -g` is `1000:1000`. Verifies GID application
  via `with_gid()`.
- `--user 1000` write: writes a file to `/tmp` and reads it back. Exercises a distinct
  failure mode from exec: without `allow_other`, fuse-overlayfs returns EACCES even for
  writes on world-writable tmpfs paths when the caller's host UID doesn't match the
  FUSE mount owner.

Failure indicates either: (a) fuse-overlayfs was not mounted with `allow_other` (setup.sh
not run, or `user_allow_other` not in `/etc/fuse.conf`); or (b) `--user`/`--workdir`
flag parsing in exec.rs is broken.

### `test_tut_p1_auto_rm`
**Requires:** rootless

Runs `pelagos run --rm --name tut-p1-rm alpine /bin/echo "vanish"`, asserts exit 0
and "vanish" in stdout, then asserts that `/run/pelagos/containers/tut-p1-rm/` does
not exist after exit.

Failure indicates the `--rm` auto-cleanup path in the watcher is not removing the
container state directory on exit.

---

## tutorial_e2e_p2 — Image build

### `test_tut_p2_simple_build`
**Requires:** rootless (group access to layer store)

Builds the image from `scripts/tutorial-e2e/p2-simple/` (FROM alpine, RUN apk add,
COPY server.sh, RUN chmod, CMD). Runs the resulting image and asserts "Hello from
pelagos!" appears in stdout. Cleans up the image tag after the test.

Failure indicates the build engine (COPY, RUN chmod, CMD exec) or image run is broken.

### `test_tut_p2_image_save_load`
**Requires:** rootless

Builds `tut-p2-simple:latest`, saves it with `pelagos image save -o <tmpfile>`,
removes the local copy, then loads it back with `pelagos image load -i <tmpfile>`,
runs it, and asserts "Hello from pelagos!" in stdout.

Failure indicates the OCI archive save/load round-trip is broken — either the tar
format is wrong or the image store is not updated correctly on load.

### `test_tut_p2_multistage_go_build`
**Requires:** rootless, network access (Go module proxy) — `#[ignore]` (slow)

Builds `scripts/tutorial-e2e/p2-go/` (two-stage: `golang:1.22-alpine` builder
→ Alpine final). Runs the image and asserts "Hello from Go!" in stdout.

Failure indicates multi-stage build (`COPY --from=builder`), Go compilation inside
a container, or static binary execution in the final Alpine stage is broken.

---

## tutorial_e2e_p3 — Isolation

### `test_tut_p3_read_only`
**Requires:** root

Runs with `--read-only` and attempts `echo test > /readonly.txt`. Asserts non-zero
exit (write rejected by read-only rootfs).

Failure indicates `--read-only` is not applied or the overlayfs upper layer is still
writable.

### `test_tut_p3_memory_oom`
**Requires:** root

Runs with `--memory 64m --tmpfs /tmp` and attempts to allocate 200 MB via `dd`.
Asserts the process exits non-zero OR stdout does not contain "done".

Failure indicates the cgroup v2 memory limit is not enforced.

### `test_tut_p3_cap_drop`
**Requires:** root

Runs with `--network loopback --cap-drop ALL` and attempts `ip link set lo mtu 1280`.
Asserts the output contains "denied", "Operation not permitted", or "RTNETLINK".

Failure indicates capability dropping (`--cap-drop ALL`) is not applied correctly.

### `test_tut_p3_seccomp`
**Requires:** root

Runs with `--security-opt seccomp=default` and attempts `unshare --user echo hi`.
Asserts the output contains a permission error or "blocked by seccomp".

Failure indicates the default seccomp profile is not applied or `unshare` syscall
is missing from the blocked list.

### `test_tut_p3_network_loopback`
**Requires:** rootless

Runs with `--network loopback` and attempts `ping -c1 8.8.8.8`. Asserts the ping
fails (no external internet access in loopback mode).

Failure indicates the loopback network mode provides unintended external connectivity.

### `test_tut_p3_network_bridge_nat_port`
**Requires:** root

Starts a detached container with `--network bridge --nat --publish 18080:80` running
an nc loop that serves a static HTTP response. Polls `curl http://localhost:18080`
until it returns "Hello from pelagos" (up to ~5s). Uses `#[serial]`.

Failure indicates bridge creation, NAT (nftables MASQUERADE), or TCP DNAT port
forwarding is broken.

---

## tutorial_e2e_p4 — Compose

### `test_tut_p4_compose_lifecycle`
**Requires:** root

Runs `compose up -f stack.reml -p tut-p4-lifecycle`, polls `pelagos ps` until both
`tut-p4-lifecycle-db` and `tut-p4-lifecycle-app` appear, asserts both appear in
`compose ps`, then runs `compose down` and asserts both are gone from `ps`.
Uses `#[serial]`.

Failure indicates compose up/down, scoped container naming, or the supervisor
lifecycle is broken.

### `test_tut_p4_compose_depends_on`
**Requires:** root

Runs the same two-service stack with `depends-on (db :ready-port 6379)`. Asserts
both services are running after `compose up` completes. Uses `#[serial]`.

Failure indicates the TCP readiness polling or topological ordering (Kahn's
algorithm) in the compose supervisor is broken.

### `test_tut_p4_compose_dns`
**Requires:** root

Starts the two-service stack, then runs `pelagos exec <app-container> /bin/sh -c
"nslookup db 2>&1 || getent hosts db 2>&1 || echo DNS_FAIL"`. Asserts the output
does not contain "DNS_FAIL" and contains an IP address.

Failure indicates the DNS daemon (pelagos-dns) is not registering compose service
names, the container's /etc/resolv.conf is misconfigured, or the DNS TCP readiness
wait in depends-on is exposing a race with DNS registration.

---

## Compose cap-add Tests

### `test_compose_cap_add_chown`
**Requires:** root, rootfs

Mirrors the compose `spawn_service` hardening block (`drop_all_capabilities` +
`with_seccomp_default` + `with_no_new_privileges` + `with_masked_paths_default`)
and then restores `CAP_CHOWN` via `with_capabilities(Capability::CHOWN)`.  Runs
`chown nobody /tmp` inside the container and asserts exit 0 and `OK` on stdout.

Failure indicates that the compose `cap-add` wiring — calling `with_capabilities`
after `drop_all_capabilities` in `spawn_service` — is broken or that `CAP_CHOWN`
is not correctly parsed from the capability name string.

### `test_compose_cap_add_chown_denied_without_cap`
**Requires:** root, rootfs

Same hardening block as `test_compose_cap_add_chown` but without any
`with_capabilities` call — `CAP_CHOWN` remains dropped.  Runs
`chown nobody /tmp && echo OK || echo EPERM` and asserts the output contains
`EPERM` and does not contain `OK`.

Failure indicates that `drop_all_capabilities` is not actually dropping
`CAP_CHOWN`, meaning the security boundary that `cap-add` is supposed to opt
into is not enforced.

### `test_default_caps_hex_value`
**Requires:** root, rootfs

Runs a container with exactly `Capability::DEFAULT_CAPS` and reads `CapEff`
from `/proc/self/status`.  Asserts the value is `00000000a80425fb` — the OCI
default 14-cap set (CHOWN, DAC_OVERRIDE, FOWNER, FSETID, KILL, SETGID, SETUID,
SETPCAP, NET_BIND_SERVICE, NET_RAW, MKNOD, AUDIT_WRITE, SYS_CHROOT, SETFCAP).

Failure means the `DEFAULT_CAPS` constant was modified without updating this
test — any bit added or removed changes the hex value.

### `test_default_caps_allows_chown_denies_sys_admin`
**Requires:** root, rootfs

Runs a container with `DEFAULT_CAPS` and executes `chown nobody /tmp` and
`mount -t tmpfs none /mnt`.  Asserts `CHOWN=OK` (in the OCI default set) and
`MOUNT=FAIL` (CAP_SYS_ADMIN is NOT in the default set).

Failure indicates either: CHOWN was removed from `DEFAULT_CAPS` (breaking standard
images), or SYS_ADMIN was accidentally added (a major privilege-escalation attack
surface — mount, namespace ops, etc.).

### `test_cap_drop_all_zeros_caps`
**Requires:** root, rootfs

Runs a container with `drop_all_capabilities()` (the `(cap-drop "ALL")` path)
and asserts `chown` fails — even CHOWN, which is in `DEFAULT_CAPS`, must be
absent after explicit drop-all.

Failure indicates `drop_all_capabilities()` is not zeroing the effective cap
set, so `(cap-drop "ALL")` would silently leave capabilities in place.

### `test_cap_drop_individual_removes_only_that_cap`
**Requires:** root, rootfs

Runs a container with `DEFAULT_CAPS & !Capability::CHOWN`.  Asserts `chown`
fails (`CHOWN=FAIL`) but the process completes normally (`ALIVE`), proving that
a single-cap drop removes only that capability without becoming drop-all.

Failure in either direction: if `CHOWN=OK`, the cap-drop didn't apply; if
`ALIVE` is missing, the implementation accidentally dropped all caps.

---

## `auto_resolv_conf` module

### `test_auto_resolv_conf_loopback`
**Requires:** root, alpine-rootfs

Spawns a container with `Namespace::MOUNT` + chroot but **no** `with_dns()` call
and reads `/etc/resolv.conf` inside the container.  Asserts the output contains
at least one `nameserver` line.

The auto-inject path reads the host's nameservers via `host_upstream_dns()` (which
filters loopback stub addresses like `127.0.0.53`) and writes them to a
per-container temp file bind-mounted inside the container's private MOUNT namespace.
The host file is never shared directly — container writes go to the temp copy only.

Failure indicates the auto-injection is not populating `auto_dns`, so glibc
containers (Ubuntu, Debian) would have no DNS resolution out of the box.

### `test_explicit_dns_skips_auto_resolv`
**Requires:** root, alpine-rootfs, `Namespace::MOUNT`

Spawns a container with `with_dns(&["1.2.3.4"])` and reads `/etc/resolv.conf`.
Asserts the content contains `1.2.3.4` (the explicitly configured server).

The auto-inject condition requires `auto_dns.is_empty() && dns_servers.is_empty()`,
so an explicit `with_dns()` call bypasses it entirely.

Failure indicates either: the explicit DNS path is broken, or the auto-inject
is running in addition to and overwriting the explicit configuration.

### `test_no_mount_ns_no_auto_resolv`
**Requires:** root, alpine-rootfs

Spawns a container **without** `Namespace::MOUNT`.  Asserts the container exits 0.
The auto-inject condition requires `Namespace::MOUNT` — without it no DNS injection
is attempted, and the container shares the host's mount namespace where
`/etc/resolv.conf` is already visible.

Failure indicates the auto-inject is running unconditionally, which would attempt
to create a DNS temp file and bind-mount in a shared mount namespace, potentially
corrupting the host's view of `/etc/resolv.conf`.

---

## Container Restart (`pelagos start`)

### `test_container_restart_after_exit`
**Requires:** root, alpine-rootfs

Runs `/bin/true` in detached mode, waits for the container to reach `"exited"` status,
verifies `spawn_config` was written to `state.json`, then calls `pelagos start` and
waits for the restarted container to also exit.

Failure indicates: `SpawnConfig` was not persisted on first run, `pelagos start` returns
a non-zero exit code, or the restarted container fails to launch/exit cleanly.

### `test_container_restart_runs_same_command`
**Requires:** root, alpine-rootfs

Runs `/bin/sh -c "echo run1 > /shared/marker.txt"` with a bind-mounted host directory.
After the container exits, removes the marker file, calls `pelagos start`, and asserts
the marker file is re-created by the restarted container.

Failure indicates: `SpawnConfig` did not preserve the bind mount or the command arguments,
so the restarted container ran a different command or without the correct mount.

### `test_container_start_running_fails`
**Requires:** root, alpine-rootfs

Starts a long-lived container (`/bin/sleep 30`), waits until its PID is recorded, then
asserts that `pelagos start` returns a non-zero exit code.

Failure indicates the "already running" guard in `cmd_start` is broken and `pelagos start`
incorrectly accepts or restarts a live container.

### `test_container_restart_preserves_tmpfs`
**Requires:** root, alpine-rootfs

Runs a container with `--tmpfs /tmp` in detached mode, lets it exit, then checks that
`state.json` contains `spawn_config.tmpfs = ["/tmp"]`.  Restarts the container via
`pelagos start` and waits for it to exit again.

Failure indicates: `SpawnConfig.tmpfs` was not saved by `build_spawn_config` (field was
missing from the struct or not populated), or was not passed through by
`spawn_config_to_run_args`, causing the restarted container to fail to mount tmpfs.

### `test_container_start_multiple_names`
**Requires:** root, alpine-rootfs

Runs two containers (`/bin/true`) in detached mode, waits for both to exit, then calls
`pelagos start name1 name2` and verifies both containers reach `"exited"` status again.

Failure indicates the multi-name dispatch in `main.rs` (the `Start { id: Vec<String> }` arm)
or the loop in `cmd_start` is broken — only one container would restart, both would fail,
or `pelagos start` would reject the second argument.

## Native Container Labels (`pelagos run --label`)

### `test_run_with_labels_appear_in_inspect`
**Requires:** root, alpine-rootfs

Starts a detached container with `--label env=staging --label managed=true`, waits until
the container PID is recorded, then runs `pelagos container inspect` and asserts the
JSON output contains `labels.env == "staging"` and `labels.managed == "true"`.

Failure indicates: labels are not being parsed from CLI args, not written to `state.json`,
or `container inspect` does not include them in its JSON output.

### `test_ps_filter_label`
**Requires:** root, alpine-rootfs

Starts two containers with different `tier=web` and `tier=db` labels, then runs
`pelagos ps --format json --filter label=tier=web` and asserts exactly one container
is returned and it is the one with `tier=web`.

Failure indicates the label filter in `cmd_ps` / `apply_filters` is broken — either
the wrong containers are returned or the JSON output is malformed.

## pivot_root auto-mount-namespace (`with_chroot` auto-adds `Namespace::MOUNT`)

### `test_no_mount_ns_no_auto_resolv` (updated)
**Requires:** root, alpine-rootfs

Spawns a container with `with_chroot` but without explicitly requesting `Namespace::MOUNT`
and asserts that the container succeeds and exits 0.

`with_chroot()` now automatically adds `Namespace::MOUNT` (matching runc behavior — runc
always creates a private mount namespace when rootfs is configured, regardless of whether
config.json requests one).  This means OCI bundles without a `"mount"` namespace entry in
`linux.namespaces` still work correctly.

Failure indicates the auto-add of `Namespace::MOUNT` in `spawn()` / `spawn_interactive()`
is broken — containers with rootfs configured would fail to get a private mount namespace,
causing pivot_root(2) to run in the host mount namespace.

### `test_overlay_kernel_support_detected`
**Requires:** none (no root, no rootfs)

Reads `/proc/filesystems` and asserts the string "overlay" appears in it.  This is the
same check `kernel_supports_overlayfs()` performs before forking a container with image
layers, so that a missing `CONFIG_OVERLAY_FS` produces a clear error message rather than
a cryptic "Invalid argument (os error 22)".

Failure means the running kernel lacks overlayfs support.  On a development machine this
would also mean `pelagos run image:tag` fails immediately with the message "kernel does not
support overlayfs (CONFIG_OVERLAY_FS not compiled in)".  On Alpine's `virt` kernel (common
in VM guests) this is the expected root cause of issue #100.

### `test_pivot_root_old_root_inaccessible`
**Requires:** root, alpine-rootfs

Starts a container with a chroot rootfs and asserts that `/.pivot_root_old` does not
exist inside the container after startup.  `do_pivot_root()` creates this directory
temporarily to pass to `pivot_root(2)` and immediately unmounts and removes it.  If it
persists, the old root was not properly detached.

Failure indicates `do_pivot_root()` is not cleaning up after itself — either the
`umount2(MNT_DETACH)` or `rmdir` failed silently, leaving the old root accessible.

### `test_exec_mnt_ns_inode_stored`
**Requires:** root, alpine-rootfs

Spawns a container in detached mode (`pelagos run -d --rootfs ...`) and reads the
resulting `state.json`.  Asserts that `mnt_ns_inode` is present and non-zero.  Then
calls `pelagos exec` into the running container and asserts it succeeds — the inode
check must pass transparently for a live container (stored inode equals live inode).

Failure indicates either:
- `mnt_ns_inode` is not being written to `state.json` at spawn time (storage missing)
- The inode check in `cmd_exec` is incorrectly rejecting a live container (false reject)

### `test_exec_detects_pid_reuse`
**Requires:** root, alpine-rootfs

Spawns a container in detached mode, polls until `state.json` has a real PID, then
tampers with `mnt_ns_inode` in `state.json` by setting it to the bogus value
`999_999_999`.  Calls `pelagos exec` and asserts it fails with an error message
containing "no longer running".

Simulates the scenario where a short-lived container exits and its PID is recycled by
an unrelated process: the mount-namespace inode of the recycled process will differ from
the stored inode, so `verify_pid_not_recycled` must catch this before any `setns(2)`
call is made.

Failure indicates the inode check in `cmd_exec` is not firing — `pelagos exec` would
silently enter the wrong process's namespaces.

### `test_build_pasta_dns_public_fallback`
**Requires:** rootless (non-root), pasta installed, `docker.io/library/alpine:latest` pulled

True CLI-level regression test for issue #102: `pelagos build` RUN steps with pasta
networking failing DNS resolution.

Runs `pelagos build --network pasta --no-cache -t <tag> -f <Remfile>` where the Remfile
is `FROM alpine\nRUN cat /etc/resolv.conf`. Asserts the build succeeds and the combined
stdout+stderr contains `8.8.8.8`, confirming the public DNS fallback is injected by
`execute_run()` in `build.rs`.

This is a true regression test: a revert of the `execute_run()` fix would cause the
build's `/etc/resolv.conf` to contain only the host's private DNS (e.g. `192.168.105.1`),
failing the assertion. Only the library-level mechanism test would pass in that scenario.

### `test_build_run_pasta_dns_bind_mount_works`
**Requires:** rootless (non-root), pasta installed, alpine image pulled

Library-level mechanism test for the DNS bind-mount path used by pasta-mode build RUN steps.

Constructs an explicit DNS list (public DNS 8.8.8.8/1.1.1.1), then runs a container
with `with_image_layers()` + `with_network(Pasta)` + `with_dns()` and checks that
`/etc/resolv.conf` inside the container contains `nameserver 8.8.8.8`.

Complements `test_build_pasta_dns_public_fallback`: if this passes but the CLI test fails,
the DNS bind-mount mechanism works but `execute_run()` is not injecting DNS. If this fails,
the underlying bind-mount mechanism itself is broken.

Failure indicates the DNS bind-mount mechanism isn't working for image-layer containers
with pasta networking.

### `test_copy_dot_src`
**Requires:** root, `docker.io/library/alpine:latest` pulled

Regression test for issue #103: `COPY . /dest/` (bare dot, no trailing slash) failed with ENOENT.

`Path::new(".").file_name()` returns `None`; the fallback `unwrap_or(".")` produced a resolved
destination of `/dest/.` instead of `/dest/`, and `create_dir_all` on the non-existent parent
then raised ENOENT.  The fix treats `src == "."` as contents mode, identical to `src.ends_with('/')`.

Builds a Remfile with `COPY . /tmp/ctx/`, runs the resulting image, and asserts that a sentinel
file written to the build context appears at `/tmp/ctx/sentinelfile` inside the container.

Failure indicates `execute_copy()` does not handle the bare-dot case and the ENOENT regression
has returned.

### `test_from_local_tag`
**Requires:** root, `docker.io/library/alpine:latest` pulled

Regression test for issue #104: `FROM <local-tag>` failed because `normalise_image_reference()`
unconditionally prepended `docker.io/library/`, producing a ref that does not match the on-disk
path written by `pelagos build -t <local-tag>`.

Builds a base image tagged `pelagos-test-local-base:latest` (with a sentinel file `/marker`),
then builds a derived image whose Remfile begins with `FROM pelagos-test-local-base`.  Asserts the
second build succeeds and the sentinel from the base image is visible inside the derived container.

Failure indicates the local-ref lookup is missing and `FROM <local>` unconditionally hits the
registry normalisation path, which does not know about locally built images.

### `test_from_stage_alias_with_build_arg`
**Requires:** root, `docker.io/library/alpine:latest` pulled

Regression test for issue #105: `FROM ${VAR}` where the variable value resolves to a prior
stage's alias, with the value supplied via `--build-arg`.

Before the fix, `completed_stages` was only consulted for `COPY --from` lookups; the FROM
base-image resolution always went straight to the image store.  After substitution
`base_ref = "stage0"` failed `image::load_image` because no image named `stage0` is stored,
even though `stage0` is a completed build stage.

Builds a two-stage Remfile where stage 1's `FROM ${NEXT_IMAGE}` is seeded by
`--build-arg NEXT_IMAGE=base_stage`.  Asserts the build succeeds and the file laid down in
stage 0 is visible in the final container.

Failure indicates: `FROM <stage-alias>` does not check `completed_stages` before the image
store, or `sub_vars` is not seeded from `--build-arg` at `execute_build` entry.

### `test_from_stage_alias_with_arg_default`
**Requires:** root, `docker.io/library/alpine:latest` pulled

Companion to `test_from_stage_alias_with_build_arg`: same Dockerfile pattern but without any
`--build-arg`.  The `ARG NEXT_IMAGE=base_default` instruction inside stage 0 supplies the
default.  After stage 0's instruction loop processes the ARG, `sub_vars` must contain the
key so that stage 1's `FROM ${NEXT_IMAGE}` can be substituted.

Asserts the build succeeds and the file from stage 0 is visible in the resulting image.

Failure indicates: `sub_vars` is not updated by ARG processing inside a stage's body, so
inter-stage FROM substitution fails when the caller provides no `--build-arg` override.

### `test_run_shell_vars_survive_arg_substitution`
**Requires:** root, `docker.io/library/alpine:latest` pulled

Regression test for #546. Builds a Remfile with a declared `ARG GREETING=hello` and a RUN
step that assigns and reads its own local shell variable (`LOCAL`, not declared anywhere).
Asserts the resulting image's output contains both the ARG's value (now passed to RUN as a
real environment variable, not textual substitution) and the script's own local variable
intact.

Failure indicates RUN's command text is being textually substituted again — before the fix,
`LOCAL` (an undeclared variable) would have been silently emptied at parse time, before the
shell ever ran the script.

### `test_run_arg_name_collision_shell_var_wins`
**Requires:** root, `docker.io/library/alpine:latest` pulled

Regression test for #546's "worse" case: a RUN script's own shell variable (`FOO`) whose name
collides with a declared `ARG FOO=buildtime`. The script reassigns `FOO=runtime` before using
it. Asserts the resulting image's output reflects the script's own runtime-assigned value,
not the ARG's build-time value.

Failure indicates RUN text is being substituted before the shell runs it — before the fix,
the ARG's build-time value would silently clobber the script's own same-named variable.

### `test_copy_chown_flag_parsed`
**Requires:** root, `docker.io/library/alpine:latest` pulled

Regression test for issue #106: `COPY --chown=root:root --from=<stage> <src> <dest>` failed
with "COPY source not found: --chown=root:root" because the parser consumed `--chown=` as the
source path.

The COPY parser previously handled only a single leading `--from=` flag via `strip_prefix`.
Any other flag (or flags in a different order) bypassed the check and fell through as `<src>`.
The fix replaces the single check with a loop that strips all `--key=value` flags (`--from=`,
`--chown=`, `--chmod=`) before extracting `<src> <dest>`.

Builds a two-stage Remfile where stage1 does `COPY --chown=root:root --from=stage0 /file /file`
and asserts the build succeeds and the copied file is readable in the resulting container.

Failure indicates: the flag-stripping loop is missing or does not handle `--chown=`, causing
it to be mis-parsed as the source path.

### `test_pasta_teardown_logs_output`
**Requires:** nothing (no root, no pasta, no alpine)

Regression test for issue #107: pasta's stdout and stderr were unconditionally discarded via
`Stdio::null()`, making TAP setup failures completely opaque.  pasta may write error messages
to stdout, stderr, or both depending on the error path and version, so both must be captured.

Exercises the merged output-capture infrastructure: spawns a real child process that writes
known sentinel strings to both stdout and stderr (simulating pasta writing an error on either
channel), then verifies that the merged reader thread collects both.

Does not require a pasta binary or container network namespace — it tests only the
pipe/thread mechanics that `setup_pasta_network` and `teardown_pasta_network` use.

Failure indicates: one or both pipes are still `Stdio::null()`, the merged reader thread is
not spawned correctly, or teardown does not join the thread to collect output.

### `test_pasta_root_bind_mount`
**Requires:** root, `pasta` in PATH, `unshare` in PATH, tun kernel module loaded (`/dev/net/tun` exists)

Regression test for issue #107 (root-mode pasta, v0.38.0 bind-mount fix).

**History of failures:**
- v0.36.0: `pasta <PID>` — EPERM on `/proc/<pid>/ns/user` (privilege-drop dance to nobody)
- v0.37.0: `pasta --netns /proc/<pid>/ns/net --runas 0` — EPERM on `/proc/<pid>/ns/net`
  (Yama `ptrace_scope=1` blocks cross-process `/proc/<pid>/ns/` access, confirmed on both
  Alpine linux-lts 6.12.x aarch64 and Arch Linux x86_64 with default kernel settings)
- fd-passing (`pasta --netns /proc/self/fd/N`): ENXIO — pasta cannot open namespace files
  via `/proc/self/fd` symlinks (pasta limitation; `nsenter` handles this but pasta does not)

**Fix (v0.38.0):** pelagos bind-mounts `/proc/<pid>/ns/net` onto a file in
`/run/pelagos/pasta-ns/` before spawning pasta.  The bind-mounted file lives on tmpfs and
is openable by pasta without any `/proc/<pid>/ns/` cross-process permission check.
`teardown_pasta_network` unmounts and removes the file after killing pasta.

Replicates the exact `setup_pasta_network` code path: spawns `unshare --net sleep 30`,
bind-mounts its netns, invokes pasta with the bind-mount path, polls
`/proc/<pid>/net/dev` for a non-loopback TAP interface for up to 5 seconds.

Failure indicates: `setup_pasta_network` is not using bind-mount, the bind-mount path
is not passed to pasta, or `--runas 0` is absent.

### `test_ps_json_flag_produces_valid_json`
**Requires:** root

Verifies that `pelagos ps --json` and `pelagos ps --json --all` each produce a valid JSON
array.  Does not require any containers to be running — an empty array `[]` is acceptable.

Failure indicates: the `--json` flag is not wired up to `cmd_ps`, or `cmd_ps` does not emit
JSON when the flag is set.

### `test_ps_json_and_format_json_identical`
**Requires:** root

`pelagos ps --json --all` and `pelagos ps --format json --all` must produce byte-for-byte
identical stdout.

Failure indicates: the two flags take different code paths or one of them is broken.

### `test_image_ls_json_flag_produces_valid_json`
**Requires:** root

Verifies that `pelagos image ls --json` produces a valid JSON array.  An empty array is
acceptable if no images are stored.

Failure indicates: `--json` is not wired up on `ImageCmd::Ls`.

### `test_network_ls_json_flag_produces_valid_json`
**Requires:** root

Verifies that `pelagos network ls --json` produces a valid JSON array.

Failure indicates: `--json` is not wired up on `NetworkCmd::Ls`.

### `test_volume_ls_json_flag_produces_valid_json`
**Requires:** root

Verifies that `pelagos volume ls --json` produces a valid JSON array.

Failure indicates: `--json` is not wired up on `VolumeCmd::Ls`.

### `test_run_finds_image_built_with_bare_tag`
**Requires:** root, `docker.io/library/alpine:latest` pre-pulled

Regression test for issue #109. `pelagos build -t myapp` stores the manifest as
`myapp:latest` (execute_build appends `:latest` to bare tags). Previously `pelagos run myapp`
tried only the raw ref `myapp` and the normalised registry form — never `myapp:latest` — so
the run failed immediately after a successful build.

The fix moves the `:latest` fallback into `image::load_image` itself: when a bare ref (no `:`
or `@`) is not found, `load_image` automatically retries with `<ref>:latest`.

This test calls `execute_build` with a bare tag, then asserts:
1. `manifest.reference == "myapp:latest"` — build stored the canonical form
2. `load_image("myapp")` succeeds — bare-tag lookup works
3. `load_image("myapp:latest")` succeeds — canonical form still works

Failure indicates: `load_image` no longer falls back to `<ref>:latest` for bare refs.

### `test_pasta_stdin_not_contaminated`
**Requires:** root, pasta installed, `docker.io/library/alpine:latest` pre-pulled

Regression test for issue #110 (v0.41.0 fix). During build RUN steps using `NetworkMode::Pasta`,
pelagos's own RUST_LOG debug output (written to pelagos's stderr fd 2 via env_logger) was aliasing
the container's stdin fd in certain host environments (vsock-invoked builds on pelagos-mac), causing
`curl | bash` RUN steps to fail with exit 127 as bash tried to execute the log line as a command.

The v0.40.0 fix (combining pasta's stdout+stderr into a single pipe) was insufficient because the
contaminating source was pelagos's own log output, not pasta's stdout.

The v0.41.0 fix applies two guards:
1. `container.rs` pre_exec: explicitly opens `/dev/null` from the host filesystem and dup2s it
   to fd 0 at the start of pre_exec (before namespace setup), overriding any incorrect fd
   inherited due to fd aliasing during Command setup.
2. `build.rs` execute_run: uses `Stdio::Piped` (not `Inherit`) for container stderr, so the
   container's fd 2 is a fresh write-only pipe isolated from pelagos's own fd 2. A relay thread
   forwards the pipe to pelagos's stderr so build output remains visible.

The test sets `RUST_LOG=debug` before building to maximise log output (reproducing the failure
mode), runs `cat /dev/stdin | wc -c` in a RUN step, and asserts the byte count is 0. A non-zero
count indicates pelagos's log output or pasta's pipes leaked into the container's stdin.

Failure indicates the stdin isolation fix (pre_exec null redirect or stderr Piped) was reverted.

### `test_build_run_path_isolated_from_host`
**Requires:** root, `docker.io/library/alpine:latest` pre-pulled

Regression test for issue #110 (v0.42.0 fix). Without `env_clear()` in `execute_run`, the container
process inherited the parent pelagos process's full environment. In unusual invocation environments
(vsock daemon, minimal init, macOS VM), the parent's `PATH` could be absent, incorrect, or differ
from what the image config specifies, causing "command not found" (exit 127) in RUN steps — most
visibly in the **first non-cached RUN step** of a subsequent build invocation where the cached-step
overlay stack is used.

The fix is calling `env_clear()` before applying `config.env` in `execute_run`, so the container
receives **only** the environment variables declared in the image config, matching Docker/runc
behaviour.

The test poisons the parent process `PATH` to a garbage value (`/nonexistent-poison-path`) and then
builds a one-step image that runs `ls /usr/bin/env`. If `env_clear()` is absent, the container
inherits the poisoned `PATH`, `ls` is not found (no PATH lookup), and the build fails. With the fix,
the container's `PATH` comes from the Alpine image config (`/usr/local/sbin:/usr/local/bin:...`),
`ls` is found, and `/found.txt` contains "ok".

Failure indicates `env_clear()` was removed from `execute_run` in `build.rs`.

### `test_build_run_path_fallback_when_config_env_empty`
**Requires:** root, `docker.io/library/alpine:latest` pre-pulled

Regression test for issue #110 (v0.43.0 fix). When a base image has an empty `config.env`
(e.g. ubuntu:22.04 from ECR mirrors where `parse_image_config` returns an empty `Vec` because
the OCI config JSON has a null or absent `Env` field), `execute_run` must still inject the
OCI-standard default `PATH` so that shell utilities are findable.

The test creates a fake `ImageManifest` using Alpine's layers but with `config.env = []`, then
builds a two-step image: `chmod 644 /etc/hostname && printenv PATH > /out.txt`. It asserts:
1. The build succeeds — `chmod` was found, meaning PATH was set in the container's environment.
2. `/out.txt` contains a `/`-prefixed path — `printenv PATH` printed the injected fallback PATH.

Failure (build exit 127) indicates `execute_run` does not inject the PATH fallback when
`config.env` is empty, causing every standard utility to be unfindable in the container.

### `test_env_path_expands_base_image_value`
**Requires:** root, `public.ecr.aws/docker/library/ubuntu:22.04` pre-pulled

Root-cause regression test for issue #110 (v0.44.0). The `substitute_vars` function was
expanding `${PATH}` (and other base-image env vars) to the empty string because `sub_vars`
only contained ARG/ENV values declared in the Remfile — not the base image's inherited env.

The devcontainer node feature (and many other tools) use the pattern:
```
ENV PATH="${NVM_DIR}/versions/node/v18/bin:${PATH}"
```
Before the fix, `${PATH}` → `""`, so `config.env.PATH` became `"/nvm/bin:"` with no standard
system directories. The next `RUN chmod ...` then fails with "not found" (exit 127) because
`/bin` is not in PATH.

After the fix, `sub_vars` is pre-populated with base image env vars after `FROM` is processed,
so `${PATH}` expands to the ubuntu base image's `PATH=/usr/local/sbin:...`.

The test builds a Remfile that has `ENV PATH="${NVM_DIR}/versions/node/v18/bin:${PATH}"` and
a subsequent `RUN chmod`. It asserts:
1. The build succeeds (chmod found because PATH includes `/bin`).
2. `/out.txt` contains a standard system directory like `/usr/bin` or `/bin`.

Failure indicates `sub_vars` is not seeded with base image env vars, causing `${PATH}` to
expand to empty string and breaking any `ENV PATH=...${PATH}` pattern.

### `test_build_run_tmp_is_world_writable`
**Requires:** root, `public.ecr.aws/docker/library/ubuntu:22.04` pre-pulled

Regression test for issue #111 (v0.46.0). `/tmp` inside a RUN step container must have
mode 1777 (world-writable + sticky bit). Tools like `apt-key` (invoked by `apt-get update`)
require this; if `/tmp` is mode 755, they fail with "Couldn't create temporary file
/tmp/apt.conf.*" (exit 100).

The root cause: `COPY src /tmp/dest` calls `create_dir_all` which creates the staging `/tmp`
with the process umask (755). This layer entry shadows the base image's `/tmp` (1777). Fixed
in v0.46.0 by `fix_staging_dir_perms()` in `build.rs`, which sets mode 0o1777 on the staging
`/tmp` before packaging the layer.

The test builds a Remfile that runs `stat -c '%a' /tmp` and `touch /tmp/canary.txt`.
It asserts:
1. The build succeeds (file creation in `/tmp` did not fail).
2. `/tmp-mode.txt` contains `1777` — the sticky + world-writable mode.

Failure indicates `fix_staging_dir_perms` is not setting `/tmp` to 0o1777 in `build.rs`.

### `test_build_copy_to_tmp_visible_in_run`
**Requires:** root, `public.ecr.aws/docker/library/ubuntu:22.04` pre-pulled

Regression test for issue #111 v0.45.0 regression: files COPY'd into `/tmp` must be visible
to subsequent RUN steps.

v0.45.0 fixed `/tmp` writability by mounting a fresh tmpfs over `/tmp` in `execute_run`. This
shadowed all overlayfs content in `/tmp`, making COPY'd files invisible to the next RUN step.

The correct fix (v0.46.0) removes the tmpfs mount and instead fixes permissions via
`fix_staging_dir_perms()` — the COPY layer's `/tmp` gets mode 1777, so the base image's `/tmp`
is not shadowed by a 755 entry, and RUN steps see both the correct permissions and the COPY'd content.

The test builds a Remfile that COPYs a sentinel file to `/tmp/sentinel.txt` then RUNs
`cat /tmp/sentinel.txt`. Failure would indicate a tmpfs is mounted on `/tmp` in `execute_run`,
hiding overlay content.

### `test_build_tmp_writable_after_copy`
**Requires:** root, `public.ecr.aws/docker/library/ubuntu:22.04` pre-pulled

Regression test for issue #111 v0.47.0 fix: `/tmp` must be mode 1777 (world-writable + sticky)
in RUN steps that follow a COPY instruction writing into `/tmp`.

Root cause: `copy_dir_recursive` used `create_dir_all` (mode 755 from umask) for directories and
never called `set_permissions`. When `create_layer_from_dir` stored the COPY layer via
`copy_dir_recursive`, the staging `/tmp` (set to 1777 by `fix_staging_dir_perms`) ended up as 755
in the layer store, shadowing the base image's `/tmp` (1777). This caused `apt-key`'s `mkstemp`
on `/tmp/apt.conf.*` to fail with EACCES (world-write bit missing), blocking `apt-get update` in
devcontainer feature builds.

Fix (v0.47.0): `copy_dir_recursive` now calls `set_permissions` after creating each destination
directory, preserving all 12 permission bits (including the sticky bit) from the source.

Mirrors the devcontainer feature install pattern: COPY into `/tmp/dev-features/`, then
`chmod -R 0755 /tmp/dev-features/node` followed by a write to `/tmp`. Asserts `/tmp-mode.txt`
contains `1777`. Failure indicates `copy_dir_recursive` is not preserving directory permissions.

### `test_build_copy_from_stage_tmp_writable`
**Requires:** root, `public.ecr.aws/docker/library/ubuntu:22.04` pre-pulled

Regression test for issue #111 v0.48.0 fix: `COPY --from=<stage>` into `/tmp` must also
produce a layer where `/tmp` has mode 1777.

v0.47.0 added `fix_staging_dir_perms` to `execute_copy` but not `execute_copy_from_stage`.
The devcontainer feature Dockerfile uses `COPY --from=<stage> /tmp/build-features/ /tmp/...`
which goes through `execute_copy_from_stage`. Without the fix, `/tmp` ended up at mode 755
in the layer store, blocking `apt-key` with EACCES in the subsequent `apt-get update`.

Two-stage Remfile: stage 0 (`FROM scratch`) places a file at `/tmp/build-features/probe.txt`;
stage 1 (`FROM ubuntu`) uses `COPY --from=0` to pull it out, then `stat -c '%a' /tmp`.
Asserts `/tmp-mode.txt` contains `1777`. Failure indicates `fix_staging_dir_perms` is absent
from `execute_copy_from_stage` in `build.rs`.

### `test_build_apt_install_ca_certificates`
**Requires:** root, `public.ecr.aws/docker/library/ubuntu:22.04` pre-pulled, `pasta` installed

Regression test for issue #112: `apt-get install ca-certificates` failed with EBUSY during
`update-ca-certificates`. The root cause: pelagos unconditionally bind-mounted the host's
`/etc/ssl/certs/ca-certificates.crt` into pasta overlay containers. The bind-mount target
cannot be renamed over — `update-ca-certificates` renames a `.crt.new` file onto it, which
fails with EBUSY.

Fix (v0.51.0): for overlay-based pasta containers (all build-engine RUN steps), the parent
process pre-seeds the overlay upper dir with a plain-file copy of the host CA cert before
fork. A plain file in the upper dir can be freely renamed over. The bind-mount is now only
performed for non-overlay (static rootfs) pasta containers where `update-ca-certificates`
would not be called.

Remfile: `FROM ubuntu:22.04 RUN apt-get update && apt-get install -y ca-certificates`.
Asserts exit code 0 and that the output contains "done." (the final `update-ca-certificates`
success message). Failure indicates the bind-mount-over-overlay EBUSY regression has returned.

### `test_run_applies_image_env_path`
**Requires:** root, `docker.io/library/alpine:latest` pre-pulled

Regression test for issue #114: `pelagos run` must propagate the image's OCI config
`Env` (set by Dockerfile `ENV` instructions) to the container process. Previously,
`apply_cli_options` in `run.rs` unconditionally called `cmd.env("PATH", default)` after
the image env was applied, clobbering any custom `PATH` from the image config.

Builds a one-layer alpine image with `ENV PATH=/issue-114-sentinel:...`, then spawns a
container running `echo $PATH`. Asserts the output contains `/issue-114-sentinel`.
Also verifies that `manifest.config.env` records the sentinel path after the build, which
confirms the build engine stores ENV correctly. Failure indicates the unconditional PATH
override has been re-introduced in `apply_cli_options`, or the image-config env application
order has been broken.

### `test_exec_applies_image_env_path`
**Requires:** root, `docker.io/library/alpine:latest` pre-pulled

Regression test for issue #115: `pelagos exec` must apply the image's OCI config `Env`
(Dockerfile `ENV` instructions) to the exec'd process environment, not rely solely on
reading the running container's `/proc/<pid>/environ`.

Previously, `cmd_exec` read the container's live `/proc/<pid>/environ` as the base env.
This is unreliable: containers started before issue #114 was fixed had the wrong PATH in
their environ, and in general the running container's environ may diverge from the image
config. The fix loads `manifest.config.env` from `state.spawn_config.image` and uses that
as the authoritative base (matching Docker's `exec` semantics). For rootfs-based containers
with no image manifest, the fallback to `/proc/<pid>/environ` is retained.

Flow: builds an alpine image with `ENV PATH=/issue-115-sentinel:...`, starts it in detached
mode, runs `pelagos exec <name> /bin/sh -c 'echo $PATH'`, asserts the sentinel appears.
Failure indicates `cmd_exec` no longer loads the image manifest config env.

## `-a`/`--attach` with `--detach` (issue #117)

### `test_detach_attach_stdout_streams_output`
**Requires:** root, alpine-rootfs

Runs `pelagos run -d -a STDOUT --name <n> ... /bin/sh -c 'echo sentinel-stdout'` and
asserts that "sentinel-stdout" appears in the caller's captured stdout, and that the
container name does NOT appear in stdout (it goes to stderr in attach mode).

Failure indicates: `-a STDOUT` is not setting up the attach pipe in `run_detached`, or the
tee relay in `relay.rs` is not writing to the pipe write-end, or the parent relay thread is
not reading from the pipe read-end.

### `test_detach_attach_stderr_streams_output`
**Requires:** root, alpine-rootfs

Runs `pelagos run -d -a STDERR ... /bin/sh -c 'echo sentinel-stderr >&2'` and asserts that
"sentinel-stderr" appears in the caller's captured stderr.

Failure indicates that `-a STDERR` is not teeing container stderr to the caller's stderr,
or the stderr attach pipe is not wired up in the relay.

### `test_detach_attach_sig_proxy_compat`
**Requires:** root, alpine-rootfs

Runs `pelagos run -d -a STDOUT -a STDERR --sig-proxy=false ... /bin/sh -c 'echo Container started'`
and asserts the command is accepted and "Container started" appears in stdout.

This exercises the Docker CLI compatibility pattern used by the VS Code devcontainer CLI.
Failure indicates that `--sig-proxy` is not accepted (clap parse error) or that the
combination of `-a STDOUT -a STDERR --sig-proxy=false` breaks the attach relay.

### `test_start_returns_promptly`
**Requires:** root, alpine image (pulled from registry)
**Module:** `issue_118_start_returns_promptly`

Runs `pelagos run --detach`, stops the container, then calls `pelagos start` with
`stdout(Stdio::piped())` and asserts that the process exits within 2 seconds.  After
the process exits, polls `state.json` to confirm the container reaches `status: running`
with a real PID within 5 seconds.

This test reproduces the exact mechanism of the hang described in issue #118: before the
fix the watcher child inherited the write-end of the stdout pipe and never closed it, so
the caller (SSH session, vsock relay, `Command::output()`) would block until the container
itself exited.  With the fix the watcher redirects its inherited stdio to `/dev/null` after
`setsid()`, releasing the pipe immediately when the parent exits.

Failure indicates either: (a) the watcher still inherits and holds the stdout pipe open
(reintroduction of issue #118), or (b) `spawn_config` is not being saved so `pelagos
start` cannot reconstruct the RunArgs.

### `test_etc_hosts_localhost_present`
**Requires:** root, alpine rootfs
**Module:** `issue_120_etc_hosts`

Spawns a container that runs `cat /etc/hosts` and asserts the output contains
`127.0.0.1 localhost` and `::1 ip6-localhost`.

Failure indicates that `/etc/hosts` is not being created (or is empty) in containers
with a MOUNT namespace + chroot, which causes `getaddrinfo("localhost")` to fail with
`ENOTFOUND` — breaking any software (e.g. VS Code Remote server's Node.js listener)
that resolves `localhost` at startup.

### `test_etc_hosts_hostname_alias`
**Requires:** root, alpine rootfs
**Module:** `issue_120_etc_hosts`

Spawns a container with `with_hostname("mycontainer")` that runs `cat /etc/hosts` and
asserts the output contains `127.0.1.1 mycontainer`.

Failure indicates that the hostname alias is missing from `/etc/hosts`, which would cause
`getaddrinfo(hostname)` to fail inside the container — matching Docker's behaviour of
always providing a `127.0.1.1` alias for the container's hostname.

### `test_run_foreground_state_written_before_output_issue_124`
**Requires:** root, network (alpine image pull)
**Module:** `issue_124_run_state_ordering`

Spawns `pelagos run` (foreground, no `--detach`) with stdout piped. Reads until
the container's first output line (`echo ready`) appears, then immediately reads
`state.json` and asserts `pid > 0`.

Failure indicates that container output reached the caller before `state.json`
was written with the real PID — the ordering bug described in issue #124.  Any
tool using container stdout as a readiness signal would call `pelagos exec` and
see `pid=0`, causing exec-into to fail.

### `test_run_detached_state_ready_on_return_issue_124`
**Requires:** root, network (alpine image pull)
**Module:** `issue_124_run_state_ordering`

Runs `pelagos run --detach` and immediately reads `state.json` the moment the
command returns.  Asserts `pid > 0`.

Failure indicates the parent returned (printed the container name) before the
watcher had written state with the real PID — the sync-pipe guarantee is broken.
A concurrent `pelagos exec` immediately after `pelagos run --detach` would see
`pid=0` and fail.

### `test_compose_down_kills_shell_entrypoint_descendants`
**Requires:** root, alpine image
**Module:** `compose_shutdown_fixes`

Starts a compose stack with a single service whose entrypoint is
`sh -c 'sleep 9999 & wait'` — a shell that backgrounds a child process and then
waits, simulating a shell-script wrapper that does not forward signals.  After
`compose up`, the test locates the backgrounded `sleep` process by scanning
`/proc` for any process in the container's process group (PGID == container PID).
It then calls `compose down` and asserts that the sleep process is no longer alive.

Failure indicates that `setpgid(0, 0)` in the container's pre_exec is not
making the container a process group leader, or that `compose down` is using
`kill(pid, sig)` instead of `kill(-pid, sig)` — leaving orphaned descendants
behind after shutdown (issue #169).

### `test_compose_no_pull_fails_immediately`
**Requires:** root
**Module:** `compose_shutdown_fixes`

Runs `compose up --no-pull` with a service that references an image tag that is
not present in the local layer store.  Asserts that the command exits non-zero
and that the error output contains `"not found locally"`.

Failure indicates that `--no-pull` is not wired up, the pre-fork image presence
check is not running, or the error message changed shape (issue #160).

### `test_compose_up_detects_stale_supervisor`
**Requires:** root, alpine image
**Module:** `compose_shutdown_fixes`

Runs `compose up` to start a sleep service, then SIGKILL-s the supervisor process
to simulate a crash.  Immediately re-runs `compose up` with the same config and
asserts it succeeds without requiring a manual `compose down` first.

Failure indicates that `cmd_compose_up_reml` is not detecting the dead supervisor
PID in the project state file, or that `cleanup_stale_project` is failing to
remove lingering containers and project state before starting fresh (issue #161).

### `test_dns_stale_config_removed_on_bind_failure`
**Requires:** root (writes to `/run/pelagos/dns/`)
**Module:** `dns`

Writes a DNS config file for a fictitious network whose gateway IP (192.0.2.1,
RFC 5737 TEST-NET) has no corresponding network interface on the host.  Starts
`pelagos-dns` pointing at the config dir and asserts that the stale file is
deleted and the daemon logs a "stale config" removal message rather than the
generic "failed to bind" error.

Failure indicates that EADDRNOTAVAIL on bind is not triggering the stale-config
cleanup path, meaning the daemon will spam "failed to bind" on every SIGHUP for
the lifetime of any unrelated compose stack (issue #168).

### `test_pull_nonexistent_image_error`
**Requires:** network access (no root)
**Module:** `images`
**Ignored by default:** yes (network)

Pulls two image references that do not exist on Docker Hub and asserts the error
says "image not found" rather than the opaque "Not authorized" that Docker Hub
returns for missing public-library images (issue #206).  Covers two sub-cases:

- No colon in the reference (`definitely-does-not-exist-xyz123456`): error must
  include a colon hint, because it looks like a name-tag typo.
- Explicit colon (`definitely-does-not-exist-xyz123456:latest`): "image not
  found" only, no hint.

Failure indicates `is_dockerhub_library_not_found()` is not matching, Docker Hub
changed its 401-for-nonexistent behavior, or the error text was changed.

### `test_pull_does_not_retain_blob`
**Requires:** root (writes to `/var/lib/pelagos/`)
**Module:** `images`

Extracts a synthetic layer tarball via `image::extract_layer()` and asserts
that the blob file does NOT exist in the blob store afterward.  Overlay mounts
use the unpacked layer directory directly; retaining the compressed blob would
double the on-disk cost of every pulled image.

Failure indicates the pull path is persisting the compressed tarball after
extraction, which would waste ~50% extra disk space per image (issue #127).

### `test_system_df_shows_components`
**Requires:** root (reads `/var/lib/pelagos/`)
**Module:** `system_prune`

Runs `pelagos system df` and asserts the output contains all expected component
headers: `Component`, `layers/`, `blobs/`, `images/`, `volumes/`,
`build-cache/`, and `Total`.

Failure indicates `system df` is missing rows or the column formatting is broken.

### `test_system_prune_removes_orphan_layers`
**Requires:** root (writes to `/var/lib/pelagos/layers/`)
**Module:** `system_prune`

Creates a synthetic layer directory with a digest not referenced by any local
image manifest, runs `pelagos system prune`, and asserts the directory was
removed.

Failure indicates orphan layer pruning is broken — layers from deleted images
will accumulate on disk indefinitely (issue #126).

### `test_system_prune_keeps_referenced_layers`
**Requires:** root (reads `/var/lib/pelagos/`)
**Module:** `system_prune`

Pulls alpine, runs `pelagos system prune` (without `--all`), and asserts that
the alpine image's layer directories still exist afterward.

Failure indicates the prune command is incorrectly removing layers that are
referenced by a local image manifest — running containers would fail to start.

### `test_system_prune_removes_blobs`
**Requires:** root (writes to `/var/lib/pelagos/blobs/`)
**Module:** `system_prune`

Writes a dummy file to the blob store, runs `pelagos system prune`, and asserts
the file was removed.

Failure indicates blob pruning is broken — build blobs will accumulate on disk
(issue #126).

### `cli::system::tests::test_prune_orphan_layers_keep_set` (unit test)
**Requires:** none (uses temp directory)
**Module:** `cli::system`

Creates two synthetic layer directories in a temp dir, builds a keep-set
containing only one of them, runs the orphan-removal loop, and asserts the
non-kept directory is removed while the kept one survives.

The `--all` flag's behavior (removing referenced-but-idle layers) is tested via
this unit test rather than an integration test because running `prune --all` on a
shared layer store destroys layers needed by other integration tests and requires
expensive re-pulls from external registries.

Failure indicates the keep-set filtering logic in `prune_orphan_layers` is broken.

### `test_system_prune_volumes_removes_unused_volume`
**Requires:** root (writes to `/var/lib/pelagos/volumes/`)
**Module:** `system_prune`

Creates a named volume via `pelagos volume create`, runs
`pelagos system prune --volumes`, and asserts the volume directory was removed.

Failure indicates volume pruning is broken — unused volumes will persist even
when the user explicitly requests `--volumes` cleanup (issue #126).

### `test_run_auto_pulls_missing_image`
**Requires:** root, internet access
**Module:** `auto_pull`

Removes the alpine image from the local store (all known reference forms), then
runs `pelagos run --rm alpine /bin/echo auto-pull-ok` without a prior pull.
Asserts the command succeeds, stdout contains `auto-pull-ok`, and stderr
contains the "Unable to find image" notice that confirms the auto-pull path was
taken.

Failure indicates the auto-pull path in `build_image_run` is broken — either
the pull was not attempted, the image was not re-loaded after the pull, or the
pull itself failed (network issue in CI). Covers issue #189.

### `test_compose_bind_and_network_service_stays_alive`
**Requires:** root, internet access (ECR image pull)
**Module:** `compose_bind_network`

Starts a compose project with a single service that has **both** a bind-mount
and a bridge network. Waits 2 seconds after `compose up`, then checks that the
service is still listed as `running` in `pelagos ps`.

Failure indicates the bind+network combination causes immediate container exit
(regression for issue #227). The bug caused the container to die silently
within 2 seconds with no logged error, because the waiter thread did not log
the exit status and the supervisor did not detect the early exit before printing
"All services started". This test also exercises the new warning logging added
in the waiter thread (`compose: service 'x' killed by signal N` or `exited with
code N`).

### `test_compose_bind_is_read_write`
**Requires:** root, internet access (ECR image pull)
**Module:** `compose_bind_network`

Starts a compose project whose service uses `(list 'bind ...)` (no `-rw` suffix)
and a command that writes a file to the bind-mounted path. After the service
reaches `running` state, verifies the file exists on the host side.

Failure indicates the `bind` option is read-only (regression for issue #228):
before the fix, `apply_service_opt` hardcoded `read_only: true` for `"bind"`,
causing writes inside the container to fail with "Read-only file system".

---

## pelagos-dockerd integration tests (mod `dockerd_integration`)

These tests start `pelagos-dockerd` on a temp Unix socket, launch containers
via the pelagos CLI, and hit the Docker HTTP API to verify the inotify-based
log-follow and wait handlers introduced in issue #214.

### `test_dockerd_logs_follow_terminates_on_exit`
**Requires:** root, internet (alpine pull)
**Module:** `dockerd_integration`

Starts a container that prints two lines then exits after ~1s. Issues
`GET /containers/{id}/logs?stdout=true&follow=true` and measures how long until
the HTTP body closes. Asserts:
- Stream closes within 3s (not hanging indefinitely)
- Both "before" and "after" lines are present in the received data

Failure indicates the inotify `CLOSE_WRITE` on the log file is not waking the
background follow task, causing the stream to hang until a client disconnect or
daemon shutdown. Regression for the polling implementation's behavior of never
closing the stream until the next 200ms tick saw the state change.

### `test_dockerd_logs_follow_streams_real_time`
**Requires:** root, internet (alpine pull)
**Module:** `dockerd_integration`

Starts a container that emits one line every 200ms indefinitely. Streams logs
for 2 seconds and counts received lines. Asserts ≥6 lines were delivered.

Failure indicates the follow stream is batching output with a fixed delay
(200ms+ polling sleep) rather than delivering lines as inotify `MODIFY` events
arrive. Expected ~10 new lines in 2s at 200ms/line; the ≥6 threshold absorbs
scheduling jitter.

### `test_dockerd_wait_returns_exit_code`
**Requires:** root, internet (alpine pull)
**Module:** `dockerd_integration`

Starts a container that exits after 1s with code 42. Issues
`POST /containers/{id}/wait` and measures the wall-clock time until it returns.
Asserts:
- Returns within 3s (not blocking until the next 500ms poll tick)
- Response body contains the exit code 42

Failure indicates the inotify watch on `state.json` is not firing or not being
consumed, leaving the wait handler in the 500ms polling fallback path (which
would close within ~1.5s but signals a regression in the inotify path).

### `test_dockerd_logs_partial_line_across_writes`
**Requires:** root, internet (alpine pull)
**Module:** `dockerd_integration`

Container writes "hello" (no newline), sleeps 300ms, then writes " world\n" — two writes, two MODIFY events. Decodes raw docker frames (not just text lines) and asserts that "hello world" appears in a single frame payload, and that no frame contains only "hello".

Failure indicates `frames_from_bytes` is emitting partial lines as complete frames rather than buffering in `line_buf` until the newline arrives.

### `test_dockerd_logs_no_trailing_newline`
**Requires:** root, internet (alpine pull)
**Module:** `dockerd_integration`

Container runs `printf 'no-newline'` and exits without ever writing `\n`. Asserts that the combined payload of all docker frames contains "no-newline".

Failure indicates the `line_buf` flush at the end of the background follow task is not running, causing the last (partial) line of any container's output to be silently dropped.

### `test_dockerd_logs_follow_already_exited`
**Requires:** root, internet (alpine pull)
**Module:** `dockerd_integration`

Container writes 5 numbered lines and exits. Test waits 2s (well past exit) before issuing `follow=true`. Asserts all 5 lines received and stream closes within 3s.

Failure indicates the follow task hangs indefinitely when CLOSE_WRITE fired before the inotify watch was set up — the 1s fallback timeout must detect the already-exited state.

### `test_dockerd_logs_large_initial_drain`
**Requires:** root, internet (alpine pull)
**Module:** `dockerd_integration`

Container writes exactly 500 numbered lines as fast as possible, then exits. After a 3s wait, requests `follow=true`. Asserts exactly 500 lines received, in order (`line1`…`line500`).

Failure indicates the pre-`into_event_stream` drain loop drops bytes, produces incorrect frame boundaries on large reads, or `frames_from_bytes` mishandles 65536-byte read chunks.

### `test_dockerd_logs_follow_client_disconnect`
**Requires:** root, internet (alpine pull)
**Module:** `dockerd_integration`

Starts a fast-writing container. Records pelagos-dockerd fd count (via `/proc/{pid}/fd`). Issues a 1s follow connection and disconnects. Waits 2s. Checks fd count is within 5 of baseline, and that a second follow connection still works.

Failure (fd leak) indicates `tx.send().is_err()` is not being detected, leaving the background inotify task running and its inotify fd open after client disconnect.

### `test_dockerd_logs_concurrent_follows`
**Requires:** root, internet (alpine pull)
**Module:** `dockerd_integration`

Starts a container writing one line per 150ms. Opens two simultaneous follow connections in parallel threads, each running for 2s. Asserts both receive ≥6 lines and share a common prefix sequence.

Failure indicates a resource conflict between concurrent inotify instances, one stream starving the other, or incorrect per-connection state.

### `test_dockerd_logs_follow_backpressure`
**Requires:** root, internet (alpine pull)
**Module:** `dockerd_integration`

Starts a fast-writing container (~10 KB/s). Connects with `curl --limit-rate 100` (100 bytes/sec) for 3s. Measures pelagos-dockerd RSS growth. Asserts growth <5 MB.

Failure indicates the bounded mpsc channel (capacity 8) is not blocking the producer — without backpressure the producer would buffer the full 3s of unread output in memory.

## nfnetlink_native

### `test_nft_nat_create_delete`
**Requires:** root
**Module:** `nfnetlink_native`

Calls `nft_create_nat_masquerade` to install a NAT masquerade table and chains natively via nfnetlink (no `nft` binary). Verifies via `nft list` that the table exists, the postrouting chain has a masquerade rule, and the forward chain has accept rules. Then calls `nft_delete_ip_table` and verifies the table is gone.

Failure indicates the nfnetlink message encoding for NEWTABLE/NEWCHAIN/NEWRULE (masquerade or forward accept) is wrong, or that `nft_delete_ip_table` (DELTABLE) fails silently when it shouldn't.

### `test_nft_dns_input_rule`
**Requires:** root
**Module:** `nfnetlink_native`

Calls `nft_add_dns_input_chain` to install a DNS INPUT chain that accepts UDP port 53 on a named bridge. Verifies via `nft list chain` that the chain contains a port 53 accept rule. Calls `nft_remove_dns_input_chain` and verifies the input chain no longer exists.

Failure indicates the iifname match, UDP dport match, or verdict accept expression encoding is wrong, or that flush/delete-chain operations fail.

### `test_nft_dnat_rules`
**Requires:** root
**Module:** `nfnetlink_native`

Calls `nft_install_dnat` to install a DNAT port-forward rule (TCP host:18080 → container:80) natively. Verifies via `nft list chain` that the prerouting chain contains the expected DNAT rule. Calls `nft_flush_prerouting` and verifies no rules remain. Cleans up with `nft_delete_ip_table`.

Failure indicates the DNAT expression encoding (proto match, dport match, immediate IP/port load, nat DNAT) is wrong, or that flush-chain (DELRULE without handle) fails.

### `test_nft_iptables_filter_compat`
**Requires:** root, iptables-nft `ip filter` table present
**Module:** `nfnetlink_native`

Guards on `ip filter` table existence (iptables-nft must be active). Calls `nft_add_filter_forward_compat` to add a CIDR-scoped chain to `ip filter` with a jump rule in FORWARD. Verifies the jump exists via `nft list chain` or `nft_find_jump_handles`. Calls `nft_remove_filter_forward_compat` and verifies the jump handles are empty.

Failure indicates GETRULE DUMP parsing or DELRULE-by-handle encoding is wrong, or that the iptables-nft forward chain add/remove sequence leaves stale rules.

### `test_stats_no_stream`
**Requires:** root, alpine-rootfs
**Module:** `stats`

Starts a detached container (no cgroup limits), runs `pelagos stats --no-stream <name>`,
and asserts the output contains the column header (NAME, CPU %, MEM) and the container
name on a data row. Cleans up the container after the assertions.

Failure indicates the stats command cannot discover a running container via state files,
crashes during cgroup probing, or produces output missing expected columns or the container name.

### `test_network_rm_uses_native_netlink`
**Requires:** root
**Module:** `native_netlink_teardown`

Creates a named network via `pelagos network create`, then removes it via `pelagos network rm`.
Verifies the command exits 0 and the config directory is gone. Exercises the `netlink::link_del`
and `nfnetlink::nft_delete_ip_table` paths that replaced the `ip`/`nft` shell-outs in
`cmd_network_rm`. Both calls are expected to return non-fatal "not found" errors (no container
ran on this network, so no bridge or nft table was created); the test confirms the command
handles those gracefully and still removes the config.

Failure indicates `cmd_network_rm` is crashing on non-fatal link_del/nft errors, or the
config directory cleanup is broken.

### `test_netns_del_roundtrip`
**Requires:** root
**Module:** `native_netlink_teardown`

Calls `netlink::netns_create` then `netlink::netns_del` and asserts the `/run/netns/<name>`
bind-mount is present after create and absent after del.

Failure indicates `netns_del`'s `umount2(MNT_DETACH)` or `unlink` is broken, or the path
construction is wrong.

### `test_cleanup_removes_stale_netns`
**Requires:** root
**Module:** `native_netlink_teardown`

Creates a `/run/netns/rem-0-tcln` entry (PID=0 is always dead per `pid_alive`'s `pid <= 0`
guard), runs `pelagos cleanup`, and asserts the entry is gone.

Failure indicates `cli/cleanup.rs::cleanup_netns` is not calling `netlink::netns_del`
correctly, or the stale-PID detection logic is broken.

### `test_network_rm_deletes_live_bridge`
**Requires:** root + rootfs
**Module:** `native_netlink_teardown`

Creates a named network, runs a short-lived container on it (which instantiates the kernel
bridge interface `rm-brdel`), waits for the container to exit, verifies the bridge still
exists (teardown only removes the veth, not the bridge), then calls `pelagos network rm` and
asserts the bridge interface is gone.

Failure indicates `cmd_network_rm`'s `link_del(&net.bridge_name)` call is not deleting a
live bridge, which would leave orphaned bridge interfaces after network removal.

## `rm_multi_name_and_stale_state` module

### `test_rm_accepts_multiple_names`
**Requires:** root
**Module:** `rm_multi_name_and_stale_state`

Starts two containers, then calls `pelagos rm -f name1 name2` in a single invocation.
Asserts that both containers are gone from `pelagos ps` after the command succeeds.

Failure indicates that `pelagos rm` is not accepting multiple names (like `docker rm` does),
so users who pass more than one name will silently fail to remove all but the first.

### `test_failed_spawn_no_ghost_state`
**Requires:** root
**Module:** `rm_multi_name_and_stale_state`

Starts a container on host port 19801, then attempts to start a second container binding
the same host port (which should fail). Asserts that the failed-spawn container has no
`state.json` leftover and does not appear in `pelagos ps`.

Failure indicates the watcher is not cleaning up the state directory on `cmd.spawn()` error,
leaving ghost containers with `status=running, pid=0` visible in `pelagos ps` until manually
removed.

---

## `supplemental_groups` — Supplemental GIDs / fsGroup (#289)

### `test_additional_gids_appear_in_proc_status`
**Requires:** root, rootfs
**Module:** `supplemental_groups`

Spawns a container as UID/GID 1000 with `with_additional_gids(&[1337])` and reads
`/proc/self/status` inside it. Asserts that `1337` appears in the `Groups:` line.

Failure means `setgroups(2)` is not being called in the container pre_exec hook, so
non-root container processes would fail with `EACCES` when reading files owned by
a supplemental group (e.g., Kubernetes service account tokens chowned to `root:<fsGroup>:640`).

### `test_multiple_additional_gids`
**Requires:** root, rootfs
**Module:** `supplemental_groups`

Spawns a container with three supplemental GIDs (100, 1337, 2000) and asserts all three
appear in the `Groups:` line of `/proc/self/status`.

Failure indicates that only a subset of supplemental GIDs is being applied, which would
cause selective permission failures when a workload depends on more than one supplemental group.

---

## `pelagos-cri` unit tests — CRI log relay (#290)

These run via `cargo test -p pelagos-cri` (no root, no rootfs).

### `test_relay_logs_from_dir_e2e`
**Type:** unit/e2e (no root, no rootfs)
**Module:** `pelagos-cri::runtime::tests`

Full end-to-end test of the `relay_logs_from_dir` loop. Creates a temp directory
mimicking a pelagos container dir (`stdout.log`, `stderr.log`, `state.json`).
Verifies catch-up (line written before the relay starts), streaming (line written
while the relay is running), stderr tagging, RFC3339 timestamp format, and that
the relay exits promptly after state.json is set to `"exited"`.

Failure indicates the relay loop is not polling correctly, not writing CRI log
format, or not terminating on container exit — meaning `kubectl logs` would not work.

---

## DNS resolv.conf injection (#293)

### `test_dns_search_in_resolv_conf`
**Requires:** root, rootfs
**Module:** `dns_resolv_conf`

Spawns a container with `with_dns(&["1.1.1.1"])` and `with_dns_search(&["cluster.local", "svc.cluster.local"])`.
Reads `/etc/resolv.conf` inside the container and asserts both `nameserver 1.1.1.1` and
`search cluster.local svc.cluster.local` appear.

Failure indicates the `search` line is not being written to resolv.conf, meaning cluster
DNS search domains injected by kubelet would not take effect.

### `test_dns_options_in_resolv_conf`
**Requires:** root, rootfs
**Module:** `dns_resolv_conf`

Spawns a container with `with_dns(&["8.8.8.8"])` and `with_dns_options(&["ndots:5", "timeout:2"])`.
Asserts `nameserver 8.8.8.8` and `options ndots:5 timeout:2` appear in `/etc/resolv.conf`.

Failure indicates DNS options are not being written, meaning Kubernetes `ndots:5` would not
be applied — causing all short names to bypass the search path and fail to resolve.

### `test_dns_full_resolv_conf`
**Requires:** root, rootfs
**Module:** `dns_resolv_conf`

Spawns a container with the full Kubernetes-style DNS config: nameserver `10.96.0.10`,
three search domains (`default.svc.cluster.local`, `svc.cluster.local`, `cluster.local`),
and option `ndots:5`. Asserts all three sections appear in `/etc/resolv.conf`.

This is the canonical regression test for issue #293: if any of the three fields are
missing, cluster DNS would be broken even if the others are present.

### `test_cri_sandbox_dns_fields_roundtrip`
**Type:** unit (no root, no rootfs)
**Module:** `pelagos-cri::runtime::tests`

Constructs a `CriSandbox` with dns_servers, dns_searches, and dns_options populated.
Serializes to JSON and deserializes back; asserts all three DNS fields round-trip correctly.

Failure indicates the serde `#[serde(default)]` annotations or field names are broken,
meaning persisted sandbox state would lose DNS config on restart.

### `test_cli_dns_search_option_flags`
**Requires:** root, rootfs
**Module:** `dns_resolv_conf`

Regression test for #293 (round 2). Invokes `pelagos run` via CLI with `--dns 10.43.0.10`,
`--dns-search default.svc.cluster.local`, `--dns-search cluster.local`, and `--dns-option ndots:5`.
Reads `/etc/resolv.conf` in the container and asserts all three sections appear.

This test exercises the CLI wiring, not just the library. The original #293 fix placed
`dns_search`/`dns_option` wiring inside the non-sandbox `else` block in `cmd_run`, so they were
silently ignored for CRI containers (which always use `--sandbox`). A passing library test would
not have caught this — only a CLI-level test does.

## Cgroup Placement (issue #297)

### `test_with_cgroup_path_places_process`
**Requires:** root, rootfs
**Module:** `cgroup_placement`

Spawns a library-level container (no PID or CGROUP namespace: `Namespace::UTS | Namespace::MOUNT`)
with `with_cgroup_path("pelagos-test-cgroup/cgroup-placement-test")`. Reads `/proc/self/cgroup`
from inside the container and asserts it contains "cgroup-placement-test". Without the CGROUP
namespace, the container sees the full host cgroup path — making this a simple positive test for
the path-based cgroup assignment.

Failure indicates `with_cgroup_path()` is not honoured by `create_cgroup_no_task()`.

### `test_with_cgroup_path_nested`
**Requires:** root, rootfs
**Module:** `cgroup_placement`

Same as above but with a three-level nested path
(`pelagos-test-cgroup/level2/cgroup-nested-test`) to validate slash-separated paths that mirror
the kubepods hierarchy (e.g. `kubepods/besteffort/podUID/containerID`).

Failure indicates nested cgroup paths are not being created correctly.

### `test_cli_cgroup_path_flag`
**Requires:** root, rootfs
**Module:** `cgroup_placement`

Runs `pelagos run --detach --cgroup-path pelagos-test-cgroup/cli-test /bin/sleep 30` via the
CLI. After 300ms (time for the watcher to write state.json), reads the container's intermediate
PID from state.json, finds the grandchild (real container) PID from
`/proc/<intermediate>/task/<intermediate>/children`, then reads `/proc/<grandchild>/cgroup` from
the HOST and asserts it contains "cli-test".

This test validates the full end-to-end cgroup placement path including the PID-namespace
double-fork. The CLI always adds `Namespace::PID` and `Namespace::CGROUP`. The fundamental
challenge: writing from inside the CGROUP namespace loses visibility of the host-root-anchored
cgroup path, and writing from inside the PID namespace makes the kernel resolve the PID in the
wrong namespace table (ESRCH). The fix writes from the host-side parent process after spawn(),
using `find_container_pid()` to get the grandchild's host PID.

Failure would indicate the SPIRE-conformant cgroup placement is broken and workload attestation
would fail because `/proc/<pid>/cgroup` would not match the kubepods hierarchy pattern.

## PID Namespace Mode (`pid_namespace` module)

### `test_isolated_pid_namespace_by_default`
**Requires:** root, rootfs
**Module:** `pid_namespace`

Runs `pelagos run --detach /bin/sleep 30` (no `--no-pid-ns`) and reads the grandchild's
NSpid from `/proc/<container_pid>/status` on the HOST. Asserts that NSpid has exactly two
entries and the in-namespace PID is 1.

Validates that the default behavior (Namespace::PID included) performs the PID namespace
double-fork correctly. Failure indicates Namespace::PID is being ignored.

### `test_no_pid_ns_flag_uses_host_pid_namespace`
**Requires:** root, rootfs
**Module:** `pid_namespace`

Runs `pelagos run --detach --no-pid-ns /bin/sleep 30`. Without Namespace::PID there is no
double-fork: `state.pid` IS the container process. Reads `/proc/<state.pid>/status` from the
host and asserts NSpid has exactly one entry (host namespace only, no isolation).

This is the regression test for issue #299 (hostPID: true / namespace_options.pid = NODE not
respected). Failure would mean the SPIRE agent cannot attest workloads via SO_PEERCRED because
the container is in an isolated PID namespace and PID 0 is returned instead of the real PID.

## CRI Container ID Format (`pelagos-cri` unit tests)

### `test_generate_id_is_64_char_hex`
**Requires:** nothing (unit test in pelagos-cri)
**Module:** `runtime::tests`

Calls `generate_id()` and asserts the result is exactly 64 lowercase hex characters.
This is the de facto standard used by containerd and CRI-O; SPIRE, Fluentd, Fluent Bit,
OTel, Datadog, and Falco all hardcode `[a-f0-9]{64}` regexes to extract container IDs
from cgroup paths.

Failure indicates that the ID format regressed back to a shorter form (e.g. 32-char UUID
simple string) which would silently break workload attestation and log correlation in every
Kubernetes observability/security tool.

### `test_generate_id_is_unique`
**Requires:** nothing (unit test in pelagos-cri)
**Module:** `runtime::tests`

Generates 20 IDs and inserts them into a HashSet, asserting all 20 are distinct.
Catches obvious bugs such as a zero-initialized RNG or a seeded PRNG that always
produces the same output.

## Privileged Mode and CRI Security/Resource Wiring (`mod privileged_mode`)

### `test_privileged_mode_library_api`
**Requires:** root, alpine-rootfs
**Module:** `privileged_mode`

Spawns a container using the `Command` builder with `.with_privileged()`. Reads `/proc/self/status`
inside the container and asserts that `CapEff` is non-zero and equals `CapPrm` (all capabilities
retained). This verifies that privileged mode suppresses capability dropping and leaves the full
capability set in place.

Failure indicates that `with_privileged()` is not properly bypassing capability management in the
spawn path — the CRI privileged container feature (required by tools like kubeadm, CNI plugins)
would be silently broken.

### `test_privileged_mode_cli_flag`
**Requires:** root, alpine-rootfs
**Module:** `privileged_mode`

Runs `pelagos run --privileged --network loopback --no-pid-ns /bin/ash -c "grep CapEff /proc/self/status"`.
Parses the hex `CapEff` value and asserts it is ≥ `(1<<41)-1` (all 41 kernel capabilities set).
This is the CLI-level regression test for issue #306.

Failure means the `--privileged` flag is accepted by the CLI but not actually wired to
`Command::with_privileged()`, leaving Kubernetes privileged containers running with the
default (restricted) capability set.

### `test_cap_drop_all_cap_add_net_bind_service_cli`
**Requires:** root, alpine-rootfs
**Module:** `privileged_mode`

Runs `pelagos run --cap-drop ALL --cap-add NET_BIND_SERVICE --network loopback --no-pid-ns`.
Parses `CapEff` and asserts it equals exactly `0x400` (only `CAP_NET_BIND_SERVICE`, bit 10).
This tests both the CRI capability wiring (issue #304) and the existing `--cap-drop`/`--cap-add`
CLI mechanics end-to-end.

Failure means that capabilities are not being wired correctly from CRI
`LinuxContainerSecurityContext.capabilities` through to the container process.

### `test_memory_limit_cli`
**Requires:** root, alpine-rootfs, cgroups v2
**Module:** `privileged_mode`

Runs `pelagos run --detach --memory 67108864 --network loopback --no-pid-ns /bin/sleep 30`.
Reads the container's cgroup path from state.json, then reads
`/sys/fs/cgroup/<cgroup_name>/memory.max` and asserts it equals 64 MiB exactly.
This is the CLI regression test for issue #305 (CRI resource limits wiring).

If `cgroup_name` is empty in state.json (cgroups unavailable in test environment), the test
prints a skip message and returns without failing. Failure means `--memory` is not being
passed through the CRI `LinuxContainerResources.memory_limit_in_bytes` → `--memory` path,
so kubelet-requested memory limits for Kubernetes pods are silently ignored.

### `test_cap_drop_all_with_non_root_user`
**Requires:** root, alpine-rootfs
**Module:** `privileged_mode`

Regression test for issue #308: `--cap-drop ALL --user 1000` previously failed with EINVAL.

Root cause: `capset()` ran at step 4.86 (before `setuid()`), zeroing `CAP_SETUID`.
When `setuid(1000)` then ran it got EPERM, which became EINVAL via the spawn error pipe
(`io::Error::other()` has no `raw_os_error`).

Fix: `PR_CAPBSET_DROP` only at step 4.86; `PR_SET_KEEPCAPS` set before `setuid()`
so the permitted set survives the UID switch; `capset()` moved to step 8.6
(after `setuid()`).

Runs `pelagos run --cap-drop ALL --user 1000 --network loopback --no-pid-ns`
and asserts:
1. The process exits successfully (no EINVAL).
2. `CapEff` from `/proc/self/status` is exactly 0 (all caps dropped).

Failure means the capset/setuid ordering regression has returned.

## CRI Phase 2 Security Context (`mod cri_phase2_security`)

### `test_read_only_rootfs_cli`
**Requires:** root, alpine-rootfs
**Module:** `cri_phase2_security`

Runs `pelagos run --read-only --tmpfs /tmp` and attempts to write to `/etc/`. Asserts the write
is blocked. Verifies CRI `securityContext.readOnlyRootFilesystem = true` → `--read-only` wiring
(issue #311). Failure means kubelet-requested read-only rootfs is silently ignored.

### `test_no_new_privs_cli`
**Requires:** root, alpine-rootfs
**Module:** `cri_phase2_security`

Runs `pelagos run --security-opt no-new-privileges` and reads `NoNewPrivs` from
`/proc/self/status`. Asserts value is 1. Verifies CRI `securityContext.noNewPrivs = true` →
`--security-opt no-new-privileges` wiring (issue #311).

### `test_seccomp_default_cli`
**Requires:** root, alpine-rootfs
**Module:** `cri_phase2_security`

Runs `pelagos run --security-opt seccomp=default` and reads `Seccomp` from `/proc/self/status`.
Asserts value is 2 (filter mode). Verifies CRI `securityContext.seccomp.profileType =
RuntimeDefault` → `seccomp=default` wiring (issue #311).

### `test_seccomp_unconfined_cli`
**Requires:** root, alpine-rootfs
**Module:** `cri_phase2_security`

Runs `pelagos run --security-opt seccomp=none` and reads `Seccomp` from `/proc/self/status`.
Asserts value is 0 (disabled). Verifies CRI `securityContext.seccomp.profileType = Unconfined`
→ `seccomp=none` wiring (issue #311). Note: pelagos uses `none` (not `unconfined`) to disable seccomp.

### `test_masked_path_cli`
**Requires:** root, alpine-rootfs
**Module:** `cri_phase2_security`

Runs `pelagos run --masked-path /proc/kcore` and uses `stat -c '%t:%T'` to verify the device
is `1:3` (major:minor in hex = `/dev/null`). Verifies CRI `securityContext.maskedPaths` →
`--masked-path` wiring (issue #311). Failure means sensitive kernel paths are exposed to containers.

## CRI Phase 3 Compatibility (`mod cri_phase3_compat`)

### `test_no_ipc_ns_shares_host_ipc`
**Requires:** root, alpine-rootfs
**Module:** `cri_phase3_compat`

Runs `pelagos run --no-ipc-ns` and verifies that `readlink /proc/self/ns/ipc` inside the
container matches the host's IPC namespace inode. Verifies CRI
`namespace_options.ipc = NODE (2)` → `--no-ipc-ns` wiring (issue #313).
Failure means `hostIPC: true` pods share an isolated IPC namespace instead of the host's.

### `test_isolated_ipc_ns_by_default`
**Requires:** root, alpine-rootfs
**Module:** `cri_phase3_compat`

Baseline: without `--no-ipc-ns`, the container IPC namespace inode differs from the host.
Ensures the positive test is meaningful — if this fails, IPC isolation is broken entirely.

### `test_oom_score_adj_cli`
**Requires:** root, alpine-rootfs
**Module:** `cri_phase3_compat`

Runs `pelagos run --oom-score-adj 500` and reads `/proc/self/oom_score_adj` inside the
container. Asserts value is 500. Verifies CRI `resources.oom_score_adj` → `--oom-score-adj`
wiring (issue #313). Failure means kubelet OOM priority assignments are silently ignored.

### `test_memory_swap_limit_cli`
**Requires:** root, alpine-rootfs, cgroups v2 with swap accounting
**Module:** `cri_phase3_compat`

Runs `pelagos run --detach --memory 64m --memory-swap 128m` and reads `memory.swap.max`
from the container's cgroup directory. Asserts it equals 128 MiB. Skips if
`memory.swap.max` is not present (swap accounting disabled in kernel). Verifies CRI
`resources.memory_swap_limit_in_bytes` → `--memory-swap` wiring (issue #313).

## CRI Phase 4 Compatibility (`mod cri_phase4_compat`)

### `test_cpuset_cpus_cli`
**Requires:** root, alpine-rootfs
**Module:** `cri_phase4_compat`

Runs `pelagos run --cpuset-cpus 0` and reads `Cpus_allowed_list` from `/proc/self/status`.
Asserts value is `"0"` (pinned to CPU 0). Verifies CRI `resources.cpuset_cpus` →
`--cpuset-cpus` wiring (issue #315). Failure means NUMA pinning for low-latency workloads
is silently ignored.

### `test_stop_signal_cli`
**Requires:** root, alpine-rootfs
**Module:** `cri_phase4_compat`

Starts a detached container with `--stop-signal SIGQUIT` that traps SIGQUIT and prints
`QUIT_RECEIVED`. Calls `pelagos stop` and checks logs for the trap output. Verifies CRI
`config.stop_signal` → `--stop-signal` wiring (issue #315). Failure means containers
configured with custom stop signals (nginx SIGQUIT, postgres SIGINT) receive SIGTERM and
may not shut down cleanly.

### `test_selinux_label_accepted_cli`
**Requires:** root, alpine-rootfs
**Module:** `cri_phase4_compat`

Runs `pelagos run --selinux-label system_u:system_r:container_t:s0 /bin/true`. Asserts the
command exits successfully. On non-SELinux systems the label is silently ignored; this test
verifies the flag is accepted and doesn't crash. Verifies CRI
`securityContext.selinux_options` → `--selinux-label` wiring (issue #315).

## `cri_uid_hardening::test_uid_u32_max_rejected`
**Requires root, requires alpine-rootfs.**
Passes `--user 4294967295` (u32::MAX = `(uid_t)-1`) to `pelagos run` and asserts the
command exits with an error. On Linux `setuid((uid_t)-1)` returns EINVAL; in some runtime
implementations this silently leaves the process as root (CVE-2024-40635 class). Verifies
the UID overflow guard in `resolve_uid` (issue #317).

## `cri_uid_hardening::test_negative_uid_rejected`
**Requires root, requires alpine-rootfs.**
Passes `--user -1` to `pelagos run` and asserts rejection. Negative UIDs are not valid on
Linux; `u32::parse("-1")` fails and the string is not a valid `/etc/passwd` name, so the
error is caught in `resolve_uid`. Verifies defence against malformed input (issue #317).

## `cri_uid_hardening::test_valid_uid_boundary_accepted`
**Requires root, requires alpine-rootfs.**
Passes `--user 0` and then `--user 65534` (nobody) to `pelagos run` and asserts both
succeed. Verifies that the UID overflow guard does not mistakenly reject legitimate boundary
values (issue #317).

## `registry_mirror::test_mirror_fallback_to_origin_on_404`
**No root required.**
Binds a local TCP listener, writes a `registries.toml` pointing `docker.io` at it, and
verifies that `mirrors_for("docker.io")` returns the configured endpoint. The listener
serves a single HTTP 404 to simulate an unavailable mirror. Verifies that the mirror
config is loaded from `$PELAGOS_REGISTRIES` and that the fallback path is wired up
(issue #319).

## `registry_mirror::test_rewrite_reference_substitutes_host`
**No root required.**
Unit-style test: asserts that `rewrite_reference` replaces the origin registry host with
the mirror host:port for both http and https endpoints (issue #319).

## `registry_mirror::test_mirrors_for_no_config`
**No root required.**
Points `$PELAGOS_REGISTRIES` at a nonexistent path and asserts `mirrors_for` returns an
empty vec rather than panicking (issue #319).

## `registry_mirror::test_mirrors_for_reads_toml`
**No root required.**
Writes a real TOML file with two mirror endpoints for `docker.io` and asserts both are
returned in order (issue #319).

## `registry_mirror::test_mirrors_for_unknown_registry`
**No root required.**
Configures a mirror only for `docker.io`, then queries `ghcr.io`, and asserts the result
is empty — verifies per-registry scoping (issue #319).

## `cgroup_parent_stats::test_cgroup_path_places_container_in_cgroup`
**Requires root.**
Runs a detached container with `--cgroup-path pelagos-test-placement` and asserts that
`/sys/fs/cgroup/pelagos-test-placement` exists. Failure means `--cgroup-path` is not
honoured or the cgroup is not created, so the CRI cgroup CPU path has nothing to read.

## `cgroup_parent_stats::test_cgroup_path_written_to_state_json`
**Requires root.**
Runs a detached container with `--cgroup-path` and asserts `cgroup_name` in `state.json`
is non-null and contains the requested path. Failure means `PelagosContainerState.cgroup_name`
deserializes as `None`, causing `read_container_cpu_nanos` to fall back to `/proc/{pid}/stat`
(returns 0 for init-wrapper containers), breaking `usageCoreNanoSeconds` (issue #327).

## `cgroup_parent_stats::test_cgroup_cpu_accounting_nonzero_after_work`
**Requires root.**
Starts a CPU-burning container, waits 1.5 s, reads `cpu.stat usage_usec` (cgroup v2) or
`cpuacct.usage` (cgroup v1) from the path in `state.json`, and asserts the result is >0 ns.
This is the exact path `read_container_cpu_nanos` uses in the CRI. Failure means
`usageCoreNanoSeconds` is 0 in `ListContainerStats`, breaking HPA (issue #327).

## `registry_mirror::test_mirror_pull_stores_under_canonical_reference`
**No root required.**
Regression test for issue #325. Saves an `ImageManifest` with `reference` set to the
canonical `docker.io/library/…` key (simulating what `pull_image` does after the fix),
then asserts that `load_image(canonical)` succeeds and `load_image(mirror_address)` fails.
Failure would indicate the manifest is indexed under the mirror hostname instead of the
canonical registry, which breaks CRI `RunContainer` because the kubelet requests images
by their canonical reference.

## `dash_prefixed_args::test_dash_prefixed_arg_echo_n`
**Requires root and rootfs.**
Runs `echo -n hello` inside a container and asserts that `-n` is passed to `echo` as an
argument (suppressing the trailing newline) rather than consumed by clap as a pelagos flag.
Verifies the `trailing_var_arg` / `allow_hyphen_values` fix for issue #322 — without the
fix, clap rejects `-n` as an unrecognised flag and the run fails entirely.

## `dash_prefixed_args::test_dash_prefixed_signal_number`
**Requires root and rootfs.**
Runs `/bin/sh -c "kill -0 1"` inside a container. Signal number `-0` must be passed through
to the shell verbatim; PID 1 always exists in a container so `kill -0 1` exits 0. Verifies
that dash-prefixed numeric arguments (common in signal-handling scripts) are not mistaken for
pelagos CLI flags (issue #322 / #323).

## `dash_prefixed_args::test_oom_score_adj_negative`
**Requires root and rootfs.**
Runs a container with `--oom-score-adj -997` (the value k3s sets for klipper-lb pods) and
verifies the value is accepted by clap and applied correctly (readable via
`/proc/self/oom_score_adj`). Without `allow_hyphen_values = true` on the arg definition,
clap parses `-997` as short flag `-9` and rejects the run. This is the actual bug that
broke klipper-lb in v0.65.22 and was fixed in v0.65.23 (issue #323).

## `dash_prefixed_args::test_memory_swap_negative_one`
**Requires root and rootfs.**
Runs a container with `--memory-swap -1` (kernel sentinel meaning "unlimited swap") and
verifies the flag is accepted without clap treating `-1` as an unknown flag. Same
`allow_hyphen_values` fix as `--oom-score-adj` (issue #323).

## `image_user_resolution::test_user_root_from_image_passwd`
**Requires root and rootfs.**
Runs a container with `--user root` and asserts `id -u` outputs `0`. Verifies that
symbolic user resolution uses the container's Alpine `/etc/passwd`, not the host's (issue #321).

## `image_user_resolution::test_user_nobody_from_image_passwd`
**Requires root and rootfs.**
Runs a container with `--user nobody` and asserts UID and GID are both 65534. Verifies
that the primary GID is also taken from `/etc/passwd` (OCI spec: bare username implies
the passwd-defined primary group), not defaulted or inherited (issue #321).

## `image_user_resolution::test_user_nonexistent_in_image_fails`
**Requires root and rootfs.**
Runs a container with `--user pelagos-nonexistent-user-xyzzy` and asserts the run fails
with a "not found" error. Verifies that resolution does NOT silently fall back to the
host `/etc/passwd` — the hard-error behaviour required by OCI spec §5.1 (issue #321).

## `image_user_resolution::test_user_numeric_uid_gid`
**Requires root and rootfs.**
Runs a container with `--user 1234:5678` and verifies both IDs are applied correctly.
Ensures the numeric passthrough path still works after removing the host-lookup fallback
(issue #321).

## `cgroup_mem_and_lifecycle::test_cgroup_memory_current_reflects_workload`
**Requires root.**
Starts a container with `--cgroup-path` and `--tmpfs /data`. After 1 s (allowing the parent
to complete cgroup.procs placement), runs `dd if=/dev/urandom of=/data/blob bs=1M count=8`
inside the container, then reads `memory.current` (cgroup v2) or `memory.usage_in_bytes`
(cgroup v1) from the stored cgroup path and asserts the result is >4 MB. Failure means
`read_container_mem_bytes` would report the launcher's VmRSS (~1 MB) instead of the actual
workload memory, causing `kubectl top pod` to show wrong values and memory-based HPA to
malfunction (issue #328). Also exercises the container.rs bug fix: without the
`parent_cgroup_procs_path` non-PID-namespace fix, the container process is never placed in
the cgroup and the memory read returns near-zero regardless of workload.

## `cgroup_mem_and_lifecycle::test_exec_lifecycle_hook_patterns`
**Requires root.**
Starts a detached container then exercises four `pelagos exec` patterns that mirror CRI
`ExecSync` calls made by the kubelet for lifecycle hooks: (1) `/bin/sh -c "echo ready"`
exits 0 and captures stdout (postStart success), (2) `/bin/sh -c "exit 1"` returns exit
code 1 exactly (postStart failure → CrashLoopBackOff), (3) `/bin/sh -c "exit 42"` returns
42 (arbitrary exit code preservation), (4) a preStop drain pattern writes a file and
returns 0. Failure means postStart failures would not be detected (container not killed)
or preStop hooks would not run (no graceful drain), breaking production workloads that
depend on lifecycle hooks for connection draining and service-mesh deregistration (issue
#329).

## `exec_netns_and_loopback::test_exec_joins_container_net_namespace`
**Requires root.**
Starts a container with `--network loopback` (separate NET namespace), reads the container
main process's `/proc/self/ns/net` inode from the host, then runs `pelagos exec readlink
/proc/self/ns/net` and asserts the exec'd process is in the same NET namespace as the
container (not the host). Failure means `discover_namespaces` was called on the intermediate
process P (host netns) rather than the actual container process G — the root cause of
issue #332 where `kubectl exec` showed host interfaces (`eno1`, `cni0`) instead of the
pod's `eth0`.

## `exec_netns_and_loopback::test_loopback_is_up_in_net_namespace_container`
**Requires root.**
Starts a container with `--network loopback`, runs `ip link show lo` inside via exec, and
asserts the output contains `UP` and that `127.0.0.1` is assigned. Failure means
`bring_up_loopback()` was not called during sandbox netns setup — the root cause of
issue #331 where intra-pod `127.0.0.1` traffic failed and the sidecar pattern was broken.

## `issue_334_symlinked_mount_dest::test_bind_mount_resolves_symlinked_parent`
**Requires root and the alpine-rootfs.**
Builds an isolated `cp -a` copy of the alpine rootfs whose `/var/run` is rewritten to an
**absolute** symlink to `/run` — exactly how mainstream OCI base images (alpine:3.20,
debian-slim, ubuntu) ship it. A host directory standing in for the projected Kubernetes
ServiceAccount token volume is bind-mounted at
`/var/run/secrets/kubernetes.io/serviceaccount`, then the container `cat`s the token back
through that path and the test asserts the exact contents are returned. Failure (empty
stdout or a `cat` error) means the bind destination was not resolved through the image's
`/var/run -> /run` symlink, so the mount was dropped or escaped the rootfs — the root cause
of issue #334, where in-cluster `rest.InClusterConfig()` broke for any controller built on
an Alpine/Debian/Ubuntu base (e.g. `rancher/local-path-provisioner` crashlooping). An
absolute symlink is used deliberately: a relative `../run` symlink happens to stay inside
the rootfs and would mask the bug. Complemented by the `container::tests::resolve_mount_target_*`
unit tests, which pin the path-resolution logic (symlink following, relative targets,
`..` clamping, loop termination) without requiring root.

## `issue_336_cri_restart_readopt::test_scoped_supervisor_survives_service_kill`
**Requires root and systemd** (skips gracefully when `/run/systemd/system`,
`systemd-run`, or `systemctl` are absent).
Validates the mechanism behind the #336 fix: per-container supervisors must outlive a
`pelagos-cri` restart. A parent transient service stands in for `pelagos-cri.service`
and launches two children — a "supervisor" `sleep` placed in its own
`systemd-run --scope` under a dedicated slice (mirroring how pelagos-cri now launches
the `pelagos run --detach` watcher and the pause), and a "control" `sleep` left directly
in the parent service's cgroup. The test then `systemctl stop`s the parent service and
asserts the control child is **killed** (proving systemd's default
`KillMode=control-group` reaps everything in the service cgroup — the original bug) while
the scoped supervisor **survives** (proving the fix moves supervisors outside the runtime's
cgroup). Failure of the control assertion means the test is not exercising the real cgroup
kill; failure of the supervisor assertion means the #336 regression has returned and a
runtime restart would again kill/orphan running pods. Sentinels are carried in each sleep's
argv0 (via symlinks) so `pgrep -f` matches uniquely, and all transient units/processes are
torn down on every exit path. Complemented by the in-crate `pelagos-cri` unit tests
(`scope::tests::*` for the systemd-run argv construction and `state::tests::*` for the
startup re-adoption policy — live pause → re-adopt, dead pause → purge, native sandbox →
never stale).

## `pelagos-cri` ExecSync timeout & streaming (issue #339)
These are validated by the `pelagos-cri` unit test
`runtime::tests::test_kill_exec_wrapper_reaps_setsid_session` (run via
`cargo test -p pelagos-cri`) and by the CRI end-to-end script `scripts/test-cri.sh`
(run as root with `crictl`).

**Unit test — `test_kill_exec_wrapper_reaps_setsid_session`** (no root needed).
Builds a wrapper → `setsid`'d shell → forked `sleep` tree (mirroring `pelagos exec`
→ exec'd process → its forked command, where the command reparents to container-init)
and asserts `kill_exec_wrapper` reaps the reparented grandchild via its session while
leaving unrelated processes alone. Failure means an `ExecSync` timeout would leak the
exec'd command inside the container.

**`scripts/test-cri.sh` assertions (require root + crictl):**
- *exec timeout leaves container running (#339)* — after `ExecSync` with a `Timeout`
  fires, `ContainerStatus` is still `CONTAINER_RUNNING`. Failure reproduces the cascade
  where ~34/56 critest specs fail downstream with "container is not running".
- *exec timeout does not leak the exec'd process (#339)* — the timed-out `sleep` is gone
  from the container (counted by `comm`, not a self-matching cmdline).
- *exec timeout reaps forked grandchild (#339)* — a shell that *forks* its command
  (`sh -c 'sleep N & wait'`) still has the reparented `sleep` reaped (the session walk).
- *crictl exec (streaming): …* — the streaming SPDY exec path completes and the
  connection closes; the stdin relay is aborted on child exit so it cannot hang. Failure
  reproduces the suite-wedging socket leak (~93 open streams).

## `pelagos-cri` Image API conformance (issue #340)
Validated by the `pelagos-cri` unit tests `image::tests::*` (run via
`cargo test -p pelagos-cri`) and the `scripts/test-cri.sh` image section
(root + crictl).

**Unit tests (no root):**
- `test_repo_of_strips_tag_and_digest` — the repo extraction used to build
  `repoDigests` handles tags, `@digest`, and `host:port/repo` correctly.
- `test_multiple_tags_same_config_aggregate_to_one_image` — three tags of the
  same content aggregate into ONE image with three `repoTags` and the config
  digest as the id (critest "listImage should get exactly 3 repoTags").
- `test_different_registries_same_config_aggregate` — the same content from two
  registries aggregates to one stable id with both `repoDigests`.
- `test_match_image_by_tag_digest_and_id` — ImageStatus resolves a ref given as a
  tag, a `repo@digest`, the config-digest id, or a bare manifest digest.
- `test_uid_username_from_config_user` — `Uid`/`Username` are populated from the
  image config `User`.

**`scripts/test-cri.sh` (root + crictl):**
- *same content under multiple tags shares one stable id* — `crictl inspecti`
  (ImageStatus) returns the same config-digest id for two tags of one image.
- *multiple tags aggregate under one image in ListImages*.
- *RemoveImage by one tag removes all tags of the image* — removing one tag
  removes the whole aggregated image (per the CRI spec).
- *simultaneous RemoveImage of a missing image does not error* — idempotent and
  concurrency-safe (serialized by a mutex).
Note: `crictl img`/`images` is ListImages; `crictl inspecti` is ImageStatus —
the assertions use the correct one for each check.

## `issue_347_no_host_destruction::test_rm_refuses_path_like_names_and_spares_host_bin`
**Does NOT require root.**
Regression guard for the CRITICAL host-destructive bug #347, where an inconsistent
("phantom") sandbox caused pelagos to `unlink` the host `/bin` symlink during GC — a
removal whose base path resolved outside pelagos's managed directories. Runs the
`pelagos` binary with empty and path-like names (`/bin`, `/usr`, `../../../bin`, ``, `.`)
and asserts each `pelagos rm` **fails** and that the host `/bin` still exists afterward.
Failure means the CLI accepted a name that could escape pelagos's managed dirs and a
removal touched the host filesystem. Complemented by the unit tests
`paths::tests::test_guard_*` (which pin `is_safe_to_remove`: rejects `/`, `/bin`, the
managed roots and wholesale parent dirs, and `join`/`..` escapes; accepts legitimate
container/sandbox/overlay/image subpaths) and `test_guarded_remove_refuses_unmanaged_dir`
(functional proof that `guarded_remove_dir_all` leaves an out-of-tree directory intact).

## `issue_347_no_host_destruction::test_sandbox_pause_host_ipc_shares_host_namespace`
**Requires root** (creates a named netns, unshares namespaces).
CRI hostIPC conformance (#386 / #352). Spawns the internal `sandbox __pause__` process
twice over a named netns — once with `--host-ipc` and once without — and compares each
pause's `/proc/<pid>/ns/ipc` inode against the host's `/proc/self/ns/ipc`. Asserts the
inode **equals** the host's with `--host-ipc` (the pod shares the host IPC namespace,
`hostIPC: true`) and **differs** without it (the default private pod IPC namespace).
Failure of the equal case means a hostIPC pod still gets a private IPC namespace, so host
System V IPC objects stay invisible inside the pod — exactly the critest "HostIpc is true"
failure (`Expected '' to contain '6'`) this fixes. The pause is what `RunPodSandbox` spawns
to hold pod namespaces open; CreateContainer passes `--host-ipc` to it when the sandbox's
`namespace_options.ipc == NODE`.

## `issue_347_no_host_destruction::test_sandbox_pause_host_net_shares_host_namespace`
**Requires root** (spawns pauses; creates a named netns).
CRI hostNetwork conformance (#394 / #352). Spawns the internal `sandbox __pause__` process
with `--host-net` (and a normal one that joins a named netns) and compares each pause's
`/proc/<pid>/ns/net` inode against the host's `/proc/self/ns/net`. Asserts the inode
**equals** the host's with `--host-net` (the pause stays in the host network namespace,
`hostNetwork: true`) and **differs** for the normal pause (which `setns`-joins its own
netns). Failure of the equal case means a hostNetwork pod's pause got an isolated netns, so
containers joining the sandbox would not share the host network — the critest "HostNetwork
is true" behaviour this implements. `RunPodSandbox` takes a dedicated hostNetwork branch
(skip CNI/netns, report the node IP, spawn the pause with `--host-net`); `with_sandbox()`
reads `SandboxState.namespaces.host_network()` to skip the container's NET join so it stays
in the host netns too; `StopPodSandbox` auto-skips CNI teardown because `netns` is empty.

## `issue_347_no_host_destruction::test_sandbox_pause_pod_pid_forks_init`
**Requires root** (unshares a PID namespace; forks).
CRI shareProcessNamespace / PodPID conformance (#398 / #352). Spawns the internal
`sandbox __pause__` with `--pod-pid` (+`--host-net` to avoid needing a netns) and asserts the
spawned process forks exactly one child — the **PID-1 init of a new PID namespace** (its
`/proc/<child>/ns/pid` inode differs from the host's) — and that killing that PID-1 child
**cascades**: the supervising parent's `waitpid` returns and it exits. This is the machinery
behind the critest "PodPID" spec: the pause is PID 1 of a shared pod PID namespace that
containers join via `with_sandbox()` (`SandboxState.namespaces.shared_pid()` adds a PID join;
`CreateContainer` passes `--no-pid-ns` so the container does not unshare its own), so the
container is never PID 1 and `cat /proc/1/cmdline` shows the pause, not the workload.

## `issue_347_no_host_destruction::test_sandbox_pause_pod_pid_drains_with_shared_grandchild`
**Requires root** and `nsenter` (util-linux); skipped if either is missing.
Regression guard for the PodPID teardown deadlock (#399 / #400). Spawns the `--pod-pid` pause,
then uses `nsenter --pid` to join the pause's PID namespace and leave **lingering grandchildren**
(backgrounded `sleep`s whose launcher exits) — mimicking a container's worker processes that
outlive their master and get reparented to the pause. It then SIGTERMs the pause's PID-1 init
(what `StopPodSandbox` does) and asserts the pause **drains within ~3s**: the namespace collapse
SIGKILLs and reaps the lingering grandchildren and the supervising parent exits. **Why it matters:**
`pelagos-cri` SIGTERMs the pause and *drains it to full exit before* asking systemd to stop the
pause's transient unit. If the pause could not collapse promptly with shared processes present,
the subsequent `systemctl stop` would block host **PID 1** uninterruptibly in `cgroup_drain_dying`
(waiting for the pause cgroup to empty) and wedge the entire node — ICMP still answers but every
`fork`/SSH-session hangs. A failure here means the namespace-collapse invariant the drain relies on
is broken. (The systemd-ordering half — drain-before-`systemctl stop` — is covered end-to-end by
the critest `NamespaceOption` conformance bucket, which hung indefinitely before this fix.)

## `stats::test_run_stdin_fifo`
**Requires root** and the Alpine rootfs; skipped if either is missing.
Covers the new `pelagos run --detach --stdin` path that underpins CRI `attach` (#403). Starts a
detached `/bin/sh` loop (`while read line; do echo "got:$line"; done`), then asserts three things:
(1) a **named-pipe** `stdin` FIFO is created at `/run/pelagos/containers/<name>/stdin`; (2) a line
written to that FIFO after launch is read by the running shell and echoed (`got:ping123` appears in
the container's `stdout.log`) — proving input reaches the live process post-launch; and (3) the
container is **still running** afterward, i.e. it did not see stdin EOF and exit at startup (the
watcher holds an `O_RDWR` keeper fd on the FIFO). **Why it matters:** CRI attach delivers the
client's stdin by writing to this FIFO; if the FIFO is absent, not wired to the container's stdin,
or EOFs immediately, an attached interactive container would either never receive input or exit
before it could be attached to. A failure here breaks `kubectl attach` / the critest attach
conformance spec at the runtime layer.

## `pelagos-cri runtime::tests::test_pod_sandbox_status_reports_namespace_modes`
**No root required.** Lives in `pelagos-cri/src/runtime.rs` (run with `cargo test -p pelagos-cri`).
Regression test for #410. Inserts three in-memory sandboxes into a `RuntimeSvc` — a `hostNetwork`
sandbox (`NamespaceModes::from_cri(2,1,0)`), a `hostIPC` sandbox (`from_cri(0,1,2)`), and a default
sandbox — then calls the real `PodSandboxStatus` gRPC method and asserts the returned
`linux.namespaces.options` echoes the **stored** modes: the hostNetwork sandbox reports
`network == NODE(2)`, the hostIPC sandbox reports `ipc == NODE(2)` (and `network == POD(0)`), and the
default sandbox reports `network == ipc == POD(0)`. **Why it matters:** `pod_sandbox_status`
previously hardcoded these to `0` (POD). The kubelet's `podSandboxChanged` compares the reported
network-namespace mode against the pod spec; reporting POD for a hostNetwork pod made it kill and
recreate the sandbox on **every sync (~1/sec)** — an endless crash-loop that broke *all* host-network
workloads (kube-vip, MetalLB, Multus). A failure here means hostNetwork pods are unschedulable.

## `issue_412_cgroup_kill_orphans::test_kill_cgroup_reaps_setsid_process_in_cgroup`
**Requires root** and **cgroup v2** (skips otherwise). Guards the fix for the orphaned
hostNetwork-container-process bug (#412). Creates a test cgroup under `/sys/fs/cgroup`,
launches a shell that moves itself into it and backgrounds a **`setsid sleep`** (a
process in its own, *different* session), then calls `pelagos::cgroup::kill_cgroup(name)`
and asserts the cgroup drains to **empty**. **Why it matters:** the container stop/rm
paths (`cmd_stop`, `cmd_rm`) SIGKILL only the single recorded `state.pid`; that misses
forked/`setsid`'d descendants and processes reparented to init, which then survive as
orphans holding resources (the MetalLB speaker held port 7946 across a restart → the next
instance CrashLooped on `bind: address already in use`). `kill_cgroup` sweeps the whole
cgroup (atomic `cgroup.kill`, or a `cgroup.procs` walk) so nothing survives. The test
specifically verifies a **setsid session leader** — which a single-PID/process-group kill
would leave alive — is reaped. A failure here means container teardown can leak orphans.

The precondition that a `setsid` session leader is in the cgroup is polled (up to 4 s), not
asserted once: the backgrounded job joins the cgroup when it forks, slightly before it execs
`setsid` and becomes a session leader, so a one-shot check flaked on a loaded runner (#652).

## `issue_412_cgroup_kill_orphans::test_teardown_cgroup_reaps_orphan_on_self_exit`
**Requires root** and **cgroup v2** (skips otherwise). Guards the *reopened* half of
#412: the **teardown** path, not just the CLI stop/rm paths. Creates a test cgroup, runs
a shell that joins it, backgrounds a **`setsid sleep`**, then **exits** — mimicking a
container that **self-exits under crash-restart churn** (which never calls `pelagos
stop`). It then drives `pelagos::cgroup::teardown_cgroup` directly against that state and
asserts the orphan is **killed** and the cgroup **removed**. **Why it matters:** the
watcher runs `teardown_cgroup` on every container exit; it previously only did
`cg.delete()` (a bare rmdir), which fails on a non-empty cgroup — so a `setsid`'d/
reparented descendant survived, held its port/lock, and wedged every restart into
CrashLoop (MetalLB speaker on :7946, Vault on its raft.db lock, both seen 2026-07-04). A
failure here means teardown regressed to rmdir-without-reap and orphans can leak again.
The companion rootless path (`teardown_rootless_cgroup`) is hardened the same way.

## `runtime::tests::test_is_sidecar_detected_from_label` (pelagos-cri unit test)
**No root required.** Guards KEP-753 native sidecar detection (#437). Verifies that
`CriContainer.is_sidecar` is set to `true` when `CreateContainer` receives a container
with the kubelet-assigned label `io.kubernetes.cri.container-type=sidecar_container`, and
`false` for `container` type or no label at all. **Why it matters:** `is_sidecar` is the
runtime's signal that a container is a persistent sidecar (init container with
`restartPolicy: Always`). Misdetection would cause the runtime to treat sidecars as
one-shot init containers and could lead to log relay or lifecycle divergence in future
sidecar-aware paths.

## `runtime::tests::test_stop_container_captures_real_exit_code` (pelagos-cri unit test)
**No root required.** Guards the exit-code fix in `stop_container` (#437). Verifies that
a `state.json` written by the watcher (e.g. `exit_code: 137`) is correctly parsed and
would be applied to the in-memory container record when `stop_container` is called on an
already-exited container. **Why it matters:** before this fix, `stop_container` left
`exit_code=0` (the creation default) for any container that had already exited before the
kubelet called `StopContainer`. For native sidecars, the kubelet uses the exit code for
restart backoff — reporting 0 instead of 137 (SIGKILL) masked crashes as clean exits and
broke restart diagnostics.

## `runtime::tests::test_sidecar_restart_cycle_state_machine` (pelagos-cri unit test)
**No root required.** Guards the full native sidecar restart cycle through the pelagos-cri
state machine (#437). Simulates the kubelet's restart loop for an exited sidecar:
`(Running) → (Exited, code=137) → StopContainer → RemoveContainer →
CreateContainer(attempt=1) → StartContainer → (Running)`. Asserts that after the cycle:
the new container is `Running`, `attempt=1`, `is_sidecar=true`, and `exit_code=0` (fresh
for the new attempt). **Why it matters:** native sidecars (KEP-753) must survive the
Create→Start→Exit→Restart cycle cleanly. A regression here would cause the kubelet's
sidecar restart loop to fail or leave state corrupted, breaking any pod that relies on a
persistent sidecar co-process (e.g. SPIRE attestation verifiers, log forwarders, secret
agents).

## `state::tests::stopped_sandbox_with_dead_pause_is_not_reaped` (pelagos-cri unit test)
**No root required.** Guards the fix for `kubectl logs` failing on terminated containers
(#438). Verifies that `stale_sandbox_ids` does NOT classify a `NotReady` sandbox
(explicitly stopped via `StopPodSandbox`) as a phantom even when its pause process is
dead. **Why it matters:** before this fix, `list_pod_sandbox` reaped the sandbox (and its
containers) as soon as the pause died, even if `StopPodSandbox` had killed it on purpose.
`ContainerStatus` then returned `not_found`, breaking `kubectl logs` for any completed pod.

## `state::tests::only_running_sandboxes_with_dead_pause_are_reaped` (pelagos-cri unit test)
**No root required.** Companion to the #438 fix. Verifies the new `stale_sandbox_ids`
rule in full: given a mix of Running-live, Running-dead, and NotReady-dead sandboxes, only
the Running sandbox with a dead pause is classified as stale. **Why it matters:** confirms
the fix is targeted — legitimate phantoms (pause died unexpectedly while the sandbox was
still in Running state) are still reaped, while intentionally stopped sandboxes are not,
preserving the #347 phantom-GC invariant.

## `state::tests::begin_stop_pod_sandbox_marks_notready_before_teardown` (pelagos-cri unit test)
**No root required.** Regression test for a reopened #438 (#561). `stop_pod_sandbox` only
set a sandbox's state to `NotReady` *after* killing the pause, running CNI DEL, and deleting
the netns — each of which can take real time under concurrent pod-churn load (CNI DEL
especially, since #500's semaphore fail-fast only shortens one call's duration, not the
overall window). Until that flip, the sandbox looked identical to a genuine #438 phantom
(pause dead, state still `Running`) to a concurrent `ListPodSandbox` poll, and
`stale_sandbox_ids` reaped it — deleting live containers out from under
`ContainerStatus`/log lookups even though the pod was never actually crashed, reproducing
#438's exact symptom (log file present and correct on disk, CRI retrieval fails anyway).
Verifies `AppState::begin_stop_pod_sandbox` flips a sandbox to `NotReady` and persists it
in the same lock acquisition it reads from, before any teardown step runs, and that
`stale_sandbox_ids` never classifies the result as a phantom even with its pause reported
dead. **Why it matters:** proves the race window `stop_pod_sandbox` now closes by marking
`NotReady` first instead of last.

**#565 fix:** the assertion originally checked the entire `stale_sandbox_ids` result was
empty, but `AppState::new()` loads real on-disk sandbox state from
`/run/pelagos-cri/sandboxes` — on a live cluster node (not a clean/empty environment),
every genuine already-running sandbox gets pulled into the same map, and this test's
`|_pid| false` closure claims all of THOSE are dead-paused too, so they legitimately show
up in `stale`. Confirmed via `cargo test -p pelagos-cri` run directly on ipc7, a real
cluster node with actual running pods — the first time this suite had been run anywhere
but a clean dev box or an empty build-job container. Narrowed to assert only that the
test's own `"churning"` sandbox is absent from `stale`, not that the list is globally
empty; other entries are expected noise from the host's own state, not a test failure.

## `image::tests::walk_dir_usage_matches_du_semantics` (pelagos-cri unit test)
**No root required.** `ListImages`/`ImageFsInfo` originally shelled out to `du` for
per-layer and whole-tree size/inode accounting (#561); #563/#564 replace it with
`walk_dir_usage`, a native recursive filesystem walk — no subprocess, no dependency on
GNU-specific `du` flags being present, no per-call process-spawn overhead. Builds a real
tree (two files, a subdirectory, a symlink, and a hard link) and asserts: file sizes sum
exactly; the symlink is counted as itself via `lstat`-equivalent metadata (`DirEntry::
metadata()`/`symlink_metadata`), not traversed into its target, matching `du`'s default
behavior; the hard link is deduplicated by `(dev, ino)` rather than double-counted,
matching `du`'s real accounting. **Why it matters:** proves the native replacement doesn't
just move the subprocess-spawn/binary-presence fragility `du` carried onto a different
implementation — it reproduces `du`'s actual counting semantics, including the two
easy-to-get-wrong edge cases (symlinks, hard links).

## `image::tests::cached_layer_size_populates_the_cache_after_first_lookup` (pelagos-cri unit test)
**No root required.** Regression test for #561's Image-service wedge, after live
reproduction on a real cluster node identified the actual root cause: `layers_size`
recomputed every layer of every image on **every single** `ListImages` call, with no
caching (originally via a `du` subprocess per layer; now via `walk_dir_usage`, #563/#564).
Measured live on a node with 73 images / 405 layers (accumulated from ordinary cluster
use, not a crash or a mount wedge): `crictl images` took 5.9s server-side, comfortably
past `crictl`'s 2s default client deadline, producing the exact reported
`DeadlineExceeded`. Since the image/layer count on disk is exactly what a `pelagos-cri`
restart does **not** reset, this cost only grows over a node's uptime and, once it
crosses the client's deadline, fails every subsequent call. Layer content is immutable
and content-addressed, so a digest's on-disk size can never change; `cached_layer_usage`
exploits this with an unbounded, never-invalidated in-memory cache keyed by digest. The
test asserts a digest is present in `layer_size_cache()` immediately after its first
lookup — even for a path that doesn't exist (size 0) — so a later lookup for the same
digest never recomputes at all. **Why it matters:** collapses `ListImages`'s cost from
O(images x layers) real work on every call to O(unique layers) ever, then pure in-memory
lookups. One half of the #561 fix — see
`layers_dir_usage_sums_cached_sizes_without_rerunning_du` below for the other, more
directly implicated half.

## `image::tests::layers_dir_usage_sums_cached_sizes_without_rerunning_du` (pelagos-cri unit test)
**No root required.** The other half of #561's real fix: `image_fs_info` walked the
ENTIRE `LAYERS_DIR` tree on every single call (originally via `du -sb`/`du --inodes -s`) —
a path the per-image `cached_layer_usage` fix above doesn't touch at all, since it's one
aggregate query over the whole tree rather than per-image. Measured live on the same
cluster node: 1.7s + 1.65s (809k inodes, 22GB). `crictl`'s startup "validate CRI v1 image
API" preflight calls this RPC specifically (not `ListImages`), so this alone was enough to
keep reproducing the reported permanent `DeadlineExceeded` even after the `ListImages` fix
landed — confirmed live: `crictl images` dropped from unusable to a consistent ~3.4s
(still over `crictl`'s 2s default deadline) with only the `ListImages` fix in place,
exactly matching the measured cost of these two whole-tree scans. `layers_dir_usage`
replaces them with a single shallow `read_dir` over `LAYERS_DIR` plus the same per-layer
caches `list_images` populates, since the directory holds nothing but per-digest layer
directories and the total is exactly the sum of each layer's own cached size/inode count.
The test pre-populates the caches with values no real walk could produce for the (empty)
test directories, then asserts those exact values come back — proof the cached path, not
a fresh scan, served the result. **Why it matters:** this, combined with the `ListImages`
cache, is what actually resolves the reported permanent `DeadlineExceeded` — live
reproduction disproved the original wedged-mount theory outright (no stuck process,
instant recovery with a longer client timeout) in favor of plain unbounded, uncached
O(layers) work that only gets worse as a node's image count grows over its lifetime.

## `netns_native::tests::*` (pelagos-cri unit tests, issue #564)
**No root required** (each test operates on `lo`/`/proc/self/ns/net`/a readable sysctl
rather than creating a privileged namespace). Guards the native replacements for
`pelagos-cri`'s `nsenter`/`ip netns` subprocess calls, found by an audit of every
`Command::new` shell-out across the workspace. The prior code shelled to `nsenter` to
bring a sandbox's loopback up, set an unprivileged-port sysctl, set the pod hostname, and
apply pod-level sysctls across net/ipc/uts namespaces, and to `ip netns add`/`del` to
manage the namespace itself — each paying real process-spawn overhead and depending on
`nsenter`/`ip`/`sysctl`/`hostname` being present with expected flags. `netns_native`
replaces all of them with direct `setns`/`unshare`/`ioctl`/`sethostname`/`mount` syscalls,
following the exact thread-based pattern already proven in the main `pelagos` crate's
`netlink::in_netns`/`netns_create`/`netns_del` (duplicated rather than shared, since
`pelagos-cri` deliberately doesn't link the full `pelagos` crate).
- `set_link_up_sets_iff_up_on_loopback` / `set_link_up_rejects_overlong_name`: the
  `SIOCSIFFLAGS` `IFF_UP` toggle (replaces `nsenter ... -- ip link set lo up`) actually
  flips the flag (verified via `/sys/class/net/lo/flags`) and rejects a name too long for
  `IFNAMSIZ` before ever opening a socket.
- `write_sysctl_translates_dots_to_proc_path`: the dotted-key-to-`/proc/sys/...`-path
  translation (replaces `nsenter ... -- sysctl -w key=value`) matches what `sysctl -w`
  does internally — dots become slashes, nothing else.
- `in_net_ns_enters_and_runs_closure` / `in_net_ns_rejects_missing_path`: the
  thread-spawn-and-`setns` plumbing (replaces `nsenter --net=<path>`) actually runs the
  closure after entering (using the test process's own `/proc/self/ns/net`, needing no
  new namespace), and a bad path fails on the calling thread before any thread is spawned.
**Why it matters:** proves the native replacements behave identically to what the shelled
commands did, without any of the four binaries, and without the subprocess-spawn
overhead or binary-presence fragility that motivated #564 in the first place.

## `idmap::tests::which_finds_executables_on_path_natively` (pelagos unit test)
**No root required.** Companion fix from the same #564 audit, in the main `pelagos`
crate: `has_newuidmap`/`has_newgidmap` shelled to `which` to probe for the `newuidmap`/
`newgidmap` helpers — ironic, since `which` itself isn't guaranteed present on a minimal
host either, which is exactly the kind of binary-presence fragility #564 is about.
Replaces it with a manual `$PATH`-splitting + file-metadata check. The test places a real
executable and a same-named-but-non-executable file in a temp dir prepended to `$PATH`
(restored via `catch_unwind` + explicit reset even on assertion failure, since mutating
process-global `$PATH` must not leak into other tests) and asserts the function finds the
executable, rejects the non-executable file, and returns `false` for a name on neither.
**Why it matters:** proves the native check has the same semantics as `which` (name
findable AND executable), not just "a file with this name exists somewhere on PATH."

## `dns::tests::find_on_path_finds_executables_natively` (pelagos unit test)
**No root required.** The third #564 site: `find_dns_binary`'s PATH fallback and
`find_dnsmasq` both shelled to `which`. Same native `$PATH`-search replacement and the
same test shape as `idmap::tests::which_finds_executables_on_path_natively` above, applied
to `find_on_path` (which additionally returns the matched `PathBuf`, not just a bool).
**Why it matters:** same as above — proves the executable-bit check, not just existence,
determines a match.

## `issue_451_host_visible_overlay::test_host_visible_overlay_in_mountinfo`
**Requires root.** Spawns a container with a native overlayfs (`with_overlay()`) and reads
`/proc/self/mountinfo` from the HOST process (not inside the container) while the container
is running. Asserts that the overlay merged path appears with filesystem type "overlay" in
the host mount namespace. Then calls `wait()` and asserts the entry is gone. **Why it
matters:** before #451 the overlay was mounted only inside the container's private namespace
(in `pre_exec` after `unshare(CLONE_NEWNS)`), making it invisible to host tools. KubeVirt's
`virt-handler` inspects `/proc/1/mountinfo` to locate a container's rootfs; a missing entry
caused "no mount containing / found" and prevented VMI scheduling.

## `issue_451_host_visible_overlay::test_nonprivileged_container_has_readonly_sysfs_cgroup`
**Requires root.** Spawns a non-privileged container with chroot, reads `/proc/mounts`
inside it, and asserts that `/sys/fs/cgroup` is present with the `ro` option. **Why it
matters:** #451/#452 extended the `/sys/fs/cgroup` bind-mount (previously injected only for
privileged containers via #444) to all chroot containers. Non-privileged containers need the
mount to exist so tools like libvirt's `GetPodCPUSet` can read CPU affinity, but the mount
must be read-only so `virtqemud` receives EROFS when it tries to write `cgroup.procs` and
gracefully skips host-level cgroup placement instead of aborting.

## `issue_451_host_visible_overlay::test_privileged_container_has_readwrite_sysfs_cgroup`
**Requires root.** Spawns a privileged container with chroot, reads `/proc/mounts` inside
it, and asserts that `/sys/fs/cgroup` is present without the `ro` option. **Why it
matters:** companion to the above — confirms that the RO-for-non-privileged change did not
regress privileged containers, which still need read-write cgroup access (e.g. runc's
`IsCgroup2UnifiedMode`, Kubernetes device plugin accounting).

## `issue_452_sysfs_mount::test_image_container_has_readonly_sysfs`
**Requires root.** Launches an image-based container (the `with_image_layers` / CRI path)
and asserts that `/proc/mounts` contains a `sysfs /sys sysfs ro,...` entry and that
`/sys/devices/system/cpu/` lists CPU entries. **Why it matters:** before #452, the CRI
path never called `with_sys_mount()`, so non-privileged containers had no sysfs at `/sys`.
libvirt 11.9.0 calls `access("/sys/devices/system/cpu/online", F_OK)` during QEMU domain
startup; ENOENT caused it to abort, preventing any KubeVirt VM from ever launching.
Failure here means non-privileged CRI containers break KubeVirt and any other workload
that reads sysfs.

## `issue_452_sysfs_mount::test_privileged_image_container_has_readwrite_sysfs`
**Requires root.** Verifies that a privileged image container (`with_privileged()`) has
sysfs mounted at `/sys` with read-write options (no `ro` flag). **Why it matters:**
privileged containers like KubeVirt's `virt-handler` must write sysfs knobs (e.g. HugePage
configuration) during node setup; a read-only sysfs would silently fail those writes.
Failure here indicates the `privileged` flag is not correctly threaded into the sysfs
mount flags.

## `issue_452_sysfs_mount::test_sysfs_cpu_online_readable_in_container`
**Requires root.** Cats `/sys/devices/system/cpu/online` inside a non-privileged image
container and asserts the command exits zero with non-empty output (e.g. `0-3`). **Why it
matters:** this is the specific file path that libvirt's `virHostCPUGetOnlineBitmap()` reads
via `open()` to enumerate online CPUs for vCPU affinity mapping before QEMU exec. Even
if sysfs is mounted, a kernel that exposes fewer sub-paths than expected would cause the
same ENOENT failure. This test pins the exact failure path from the KubeVirt strace.

## `issue_455_cgroupfs_sysfs_order::test_cgroupfs_visible_with_mount_sys`
**Requires root.** Launches an image-layer container (`with_image_layers`), runs `stat
/sys/fs/cgroup` inside it, and asserts the command succeeds. **Why it matters:** when
`mount_sys=true`, a fresh sysfs is mounted at `/sys` after `pivot_root`. Before #455 the
cgroupfs was bind-mounted into `bind_mounts` before `pivot_root`, so after sysfs mounted at
`/sys` the bind was shadowed — path traversal entered sysfs and found its own virtual
`fs/cgroup/` directory instead of the real cgroupfs. The fix uses a temporary staging bind
at `/.cg_tmp` inside the container root (before `pivot_root`) and then `MS_MOVE`s it onto
`/sys/fs/cgroup` after sysfs is mounted. Failure means tools using cgroupfs inside
image-layer containers (runc's `IsCgroup2UnifiedMode`, Kubernetes cgroup-aware workloads)
break silently.

## `issue_455_cgroupfs_sysfs_order::test_cgroupfs_readonly_in_nonprivileged_container`
**Requires root.** Spawns a non-privileged image-layer container and checks `/proc/mounts`
to confirm `/sys/fs/cgroup` is present with the `ro` mount option. **Why it matters:**
the staging + MS_MOVE approach must preserve the RO/RW distinction — after the move the
RO remount must still be applied correctly. Failure here means either cgroupfs is
completely absent (wrong staging) or the RO remount was skipped (security regression: a
non-privileged container can write cgroup.procs on the host).

## `issue_455_cgroupfs_sysfs_order::test_cgroupfs_readwrite_in_privileged_container`
**Requires root.** Spawns a privileged image-layer container and checks `/proc/mounts` to
confirm `/sys/fs/cgroup` is present WITHOUT the `ro` option. **Why it matters:** companion
to the above — confirms that privileged containers still receive a read-write cgroupfs
(needed by KubeVirt `virt-handler` and device plugin accounting). Failure here means the
MS_MOVE path is applying the RO remount unconditionally.

## `issue_459_cmd_stop_cgroup_first::test_cmd_stop_kills_sigterm_ignoring_process`
**Requires root.** Spawns `sh -c "trap '' TERM; sleep 300"` (SIGTERM handler cleared),
writes `state.json`, and calls `pelagos stop`. The process must be dead after `stop`
returns. **Why it matters:** `cmd_stop` now kills via cgroup (Phase 2) as the primary
mechanism — not via SIGTERM alone — so a SIGTERM-ignoring container (MetalLB speaker,
any Go binary with custom signal handling) is reliably terminated. A failure here means
containers that trap SIGTERM would survive `pelagos stop` and hold hostNetwork ports
through pod restarts, reproducing the 977-restart EADDRINUSE failure (#457/#459).

## `issue_459_cmd_stop_cgroup_first::test_cmd_stop_time_zero_immediate_kill`
**Requires root.** Spawns a SIGTERM-ignoring process, calls `pelagos stop --time 0`, and
asserts the call completes in under 4 s. **Why it matters:** `--time 0` must skip the
SIGTERM grace period entirely and go straight to cgroup kill. This is the path used by
the CRI startup reconcile (`pelagos stop --time 0`) for hostNetwork containers (#457).
A failure here means the startup reconcile would either hang or fail to kill the container.

## `issue_459_cmd_stop_cgroup_first::test_cmd_stop_zombie_proof_liveness_check`
**Requires root.** Kills a child process with SIGKILL without calling `wait()` (making it a
zombie), then calls `pelagos stop` against the zombie's PID and asserts it completes in
under 4 s. **Why it matters:** `cmd_stop` uses `is_live_process(pid)` (reads
`/proc/{pid}/status State:`) instead of `kill(pid, 0)` to check process liveness.
`kill(pid, 0)` returns 0 for zombies, causing the old code to spin for 5 s on a process
that had already released its ports. A regression here means `pelagos stop` would hang for
5 s on a zombie during the pod restart cycle, delaying the replacement pod unnecessarily
(#459).

## `issue_461_sandbox_zombie_liveness::test_sandbox_is_alive_false_for_zombie`
**Requires root.** Spawns a `sleep` process, SIGKILLs it without calling `wait()` (leaving
it as a zombie), constructs a `SandboxState` with the zombie's PID, and asserts
`is_alive()` returns false. **Why it matters:** the old `kill(pid, 0)` implementation
returns 0 for zombie processes (they remain in the process table until reaped), causing
`with_sandbox()` to believe the pause is alive. It would then call `setns()` on the
zombie's `/proc/<pid>/ns/{ipc,uts}`, which fails with EINVAL when the zombie's PID has
been recycled. This was the root cause of containers with `seccompProfile: RuntimeDefault`
reporting "Failed to spawn process: Invalid argument" (#461). The fix reads
`/proc/<pid>/status` and checks the `State:` field.

## `issue_461_sandbox_zombie_liveness::test_sandbox_is_alive_true_for_running`
**Requires root.** Spawns a `sleep` process, constructs a `SandboxState` with its PID, and
asserts `is_alive()` returns true. **Why it matters:** sanity-checks that the zombie-proof
fix does not regress the normal case — a healthy pause process must still be considered
alive so containers can join its namespaces.

## `issue_461_sandbox_zombie_liveness::test_sandbox_is_alive_false_for_reaped`
**Requires root.** Spawns a `sleep` process, SIGKILLs it, calls `wait()` to reap it (so
`/proc/<pid>/` disappears entirely), then asserts `is_alive()` returns false. **Why it
matters:** belt-and-suspenders coverage — once a zombie has been reaped, `/proc/<pid>/status`
no longer exists and the function must handle the `Err(_)` branch, returning false without
panicking.

## `images::test_image_pull_mock_registry_single_arch`
**Requires root** (writes to `/var/lib/pelagos/`). Spins up a hermetic local mock OCI
registry (no network access to Docker Hub, ECR, or Zot), configures it as a docker.io
mirror via a temp `registries.toml`, then pulls a synthetic single-arch image through the
`pelagos image pull` binary. Asserts the manifest is stored and the layer directory exists.
**Why it matters:** baseline regression test for the entire pull-manifest → pull-config →
pull-layer → extract-layer → save-manifest pipeline without any external dependency.

## `images::test_image_pull_mock_registry_multiarch`
**Requires root** (writes to `/var/lib/pelagos/`). Same hermetic mock registry as above,
but the top-level manifest is an OCI image index with a single linux/amd64 entry.
Verifies that `pelagos image pull` resolves the index → platform manifest and stores the
image correctly. **Why it matters:** regression test for #407 — the mirror-rewritten
reference must preserve the image repository (`library/pelagos-mock-multi`) when fetching
the child manifest's digest, not mangle it into `library/sha256` (which would cause a 404
on every multi-arch mirror pull).

## `images::test_image_pull_mock_registry_nested_index`
**Requires root** (writes to `/var/lib/pelagos/`). Same hermetic mock registry pattern, but
the top-level index's per-platform entry is itself another index (two levels of nesting)
rather than a direct manifest — the shape buildx commonly produces (real manifest +
attestation grouped under one per-platform sub-index) and the exact repro from #533
(`ghcr.io/goauthentik/server:2026.8.0`). Verifies `pelagos image pull` recurses through
nested indices until it finds a direct manifest. **Why it matters:** before the fix, any
index-of-indices failed outright with "nested image index not supported", permanently
blocking pulls of any image published this way regardless of registry or mirror.

## `images::test_pull_self_heals_legacy_marker_layer`
**Requires root** (writes to `/var/lib/pelagos/`). Reproduces the actual gap the k3s-agent
found in the first #534 fix attempt (v0.65.92): pulls a real image via a mock registry, then
truncates its layer's `.pelagos_complete` sentinel to empty (the format every pre-#534 build
wrote) and deletes a file from the layer directory — simulating a node upgraded from before
this fix, with pre-existing corruption from the original incident still on disk. Asserts the
next `pelagos image pull` (without `image rm`) does NOT report "Already present", the sentinel
carries a real entry count afterward, and `layer_verify_integrity()` passes. **Why it
matters:** the first #534 fix (v0.65.92) trusted an empty/legacy sentinel as "can't verify,
assume OK" for backward compatibility, which made the integrity check a complete no-op for
exactly the layers already corrupted in the field before the check existed — the cluster's
independent re-run of the SIGKILL-mid-extraction repro on v0.65.92 still failed with "Already
present" for precisely this reason. Fails if legacy sentinels are ever trusted again.

## `images::test_concurrent_extract_layer_same_digest_no_corruption`
**Requires root** (writes to `/var/lib/pelagos/layers/`). Spawns 4 threads calling
`extract_layer` concurrently for the *same* digest, then asserts the layer exists and
`layer_verify_integrity()` passes. **Why it matters:** `extract_layer` used to extract into
a fixed `dest.with_extension("partial")` path shared by every caller for the same digest —
two concurrent extractions of the same layer (plausible under CRI, where multiple
pods/containers can trigger a pull around the same time) could delete each other's
in-progress work or race on the final rename, producing ENOENT or a torn layer directory
that still ends up with a valid-looking completion marker. This is the most likely root
cause of #534's "sentinel present, contents corrupt" symptom. Fails if the shared-partial-path
regression is reintroduced.

## `images::test_layer_corruption_after_extraction_detected_on_reuse`
**Requires root** (writes to `/var/lib/pelagos/layers/`). Extracts a layer, then deletes one
extracted file *without* touching the `.pelagos_complete` sentinel — simulating #534's actual
symptom, where the sentinel survives corruption that happens after extraction completes.
Asserts: `layer_exists()` still returns `true` (the sentinel alone can't see this — expected,
not a bug), `layer_verify_integrity()` returns `false` (the recorded entry count no longer
matches), `discard_layer()` removes the corrupt directory, and a subsequent `extract_layer()`
succeeds and passes integrity again. **Why it matters:** this is the exact gap #534 reported —
`pelagos image pull` on an already-corrupted-but-marked-complete image reported "Already
present" and exited 0 without fixing anything, so the standard "just re-pull to recover"
instinct silently no-opped and only `image rm` + re-pull actually worked. This test fails if
the entry-count integrity check regresses or its wiring into the pull fast path is removed.

## `image_layer_atomicity::test_save_blob_atomic_partial_then_rename`
**Requires root** (writes to `/var/lib/pelagos/blobs/`). Calls `save_blob` with synthetic
data for a test digest, then asserts that the final blob file exists, is intact, and no
`.partial` sibling survived. **Why it matters:** a direct `fs::write` exposes a truncation
window — if the process is killed mid-write the blob exists but is corrupt and
`blob_exists()` treats it as valid, causing the next pull to skip re-downloading. This test
fails if `save_blob` reverts to a non-atomic write.

## `image_layer_atomicity::test_save_blob_diffid_atomic_partial_then_rename`
**Requires root** (writes to `/var/lib/pelagos/blobs/`). Calls `save_blob_diffid` and
verifies the diff_id sidecar file is intact with no surviving `.partial` sibling. **Why it
matters:** a corrupt diff_id file breaks `pelagos image push` because the OCI config JSON
can no longer be constructed. Belt-and-suspenders atomicity for a tiny but critical sidecar.

## `image_layer_atomicity::test_save_oci_config_atomic_no_truncated_json`
**Requires root** (writes to `/var/lib/pelagos/images/`). Calls `save_oci_config` with a
synthetic reference and valid JSON, then asserts the file exists, parses correctly, and no
`.oci-config.json.*` temp file was left behind. **Why it matters:** a truncated config JSON
causes `load_oci_config` to return a parse error on the next run, breaking the image
entirely even though `image ls` shows it present.

## `image_layer_atomicity::test_interrupted_blob_write_cleaned_by_cleanup`
**Requires root.** Plants a synthetic `*.partial` file in `/var/lib/pelagos/blobs/`,
calls `cleanup_partial_store_entries()`, and asserts the file is gone and the return count
is ≥ 1. **Why it matters:** the cleanup helper must sweep all partial entries from both
the blob and layer stores so that orphaned interrupted writes don't accumulate on disk.
Fails if the partial-entry sweep is removed from the cleanup path.

## `image_layer_integrity::test_layer_complete_marker_written_on_extract`
**Requires root** (writes to `/var/lib/pelagos/layers/`). Calls `extract_layer` with a
synthetic tar.gz, then asserts `.pelagos_complete` exists inside the extracted layer
directory and `layer_exists()` returns `true`. **Why it matters:** the sentinel is the only
way to distinguish a fully-written layer from one whose `rename(2)` committed but whose
file data was still in the page cache at power loss. If the sentinel is absent,
`layer_exists()` returns `false` and the next pull will re-extract cleanly instead of
silently reusing a corrupt layer (the bug filed as #467).

## `image_layer_integrity::test_layer_missing_marker_causes_re_extraction`
**Requires root** (writes to `/var/lib/pelagos/layers/`). Extracts a layer, removes the
`.pelagos_complete` sentinel to simulate a power-loss-corrupted layer, then calls
`extract_layer` again and asserts: (a) `layer_exists()` returns `false` when the sentinel
is absent, (b) `extract_layer` detects the missing sentinel, deletes the corrupt directory,
and re-extracts cleanly, (c) the sentinel is present after re-extraction. **Why it
matters:** without this re-extraction logic the re-pull path skips the layer (because the
directory exists) and the container always fails with ENOENT (#467).

## `image_layer_integrity::test_image_rm_prunes_unreferenced_layers`
**Requires root** (writes to `/var/lib/pelagos/`). Saves a synthetic image manifest
referencing a fake layer directory, calls `remove_image`, and asserts the layer directory
was deleted. **Why it matters:** before #470 was fixed, `remove_image` only removed the
manifest directory; the layer directory survived, so a corrupt layer persisted through
`pelagos image rm` + re-pull — the re-pull found the directory and cached it, never
re-extracting.

## `image_layer_integrity::test_image_rm_keeps_shared_layers`
**Requires root** (writes to `/var/lib/pelagos/`). Saves two image manifests that share
one layer, removes image A, and asserts the shared layer is NOT pruned. Then removes image
B and asserts the layer IS pruned. **Why it matters:** layer sharing is a core property of
the content-addressable store; over-pruning on `image rm` would silently break any image
that shares a layer with the deleted one.

## `image_layer_integrity::test_cleanup_removes_incomplete_layer_dirs`
**Requires root** (writes to `/var/lib/pelagos/layers/`). Creates a layer directory
without the `.pelagos_complete` sentinel (simulating a power-loss-interrupted extraction
where the rename committed but the data never reached disk), calls
`cleanup_incomplete_layers()`, and asserts the directory is removed and the return count
is ≥ 1. **Why it matters:** incomplete layer directories accumulate on disk and are
invisible to `layer_exists()`, so the disk space is never reclaimed without an explicit
sweep. This cleanup is called by `pelagos cleanup`.

## `issue_472_watcher_orphan::test_pdeathsig_kills_container_when_parent_dies`
**Requires root** (spawns a real container via `pelagos::container::Command`). Forks a child ("the watcher") that spawns a long-running container (`sleep 60`) via `pelagos::Command` and immediately exits. Verifies that the container process dies within 2 seconds of the watcher's exit. The reliability guarantee comes from Rust's `spawn()` blocking on the pre_exec error pipe until the grandchild has exec'd — so `PR_SET_PDEATHSIG` is installed before the watcher ever exits. **Why it matters:** without `PR_SET_PDEATHSIG` in the pre_exec hook, a watcher that dies (e.g. during a pelagos upgrade) leaves its container running as an orphan reparented to PID 1. The orphan holds bound ports, and all subsequent restart attempts for the same pod fail with `bind: address already in use`, putting the pod into permanent CrashLoopBackOff (#472).

## `issue_472_watcher_orphan::test_kill_orphaned_containers_startup_scan`
**Requires root** (writes to `/run/pelagos/containers/` and sends signals). Spawns a real `sleep 60` process to act as an orphaned container, writes a synthetic `state.json` with `status=running`, a guaranteed-dead `watcher_pid`, and the orphan's live PID, then starts `pelagos-cri` briefly on a temp socket and waits 500 ms. Asserts that the orphan process was killed (non-zero exit) by the time `wait()` returns. **Why it matters:** `PR_SET_PDEATHSIG` prevents NEW orphans, but containers orphaned before the fix (or before a `pelagos-cri` restart) would linger indefinitely. The startup scan is the recovery path: it detects and kills existing orphans before the CRI accepts any kubelet requests, clearing stuck CrashLoopBackOff conditions (#472).

## `issue_474_stale_sandbox_kills_containers::test_stale_sandbox_kills_running_container`
**Requires root** (writes to `/run/pelagos/containers/` and `/run/pelagos-cri/`, sends signals). Spawns a real `sleep 60` process to represent a Running container. Creates a fake CRI sandbox state with a guaranteed-dead `pause_pid` (triggering stale-sandbox detection) and a fake CRI container state in `Running` status that references the real process via `pelagos_name`. Writes a minimal pelagos `state.json` so `pelagos stop --time 0` can reach the process. Starts `pelagos-cri` and waits 2 s for the startup stale-sandbox reap to run. Asserts that the sleep process is dead. **Why it matters:** when systemd stops `pelagos-cri.service` (e.g. after a glibc upgrade by `needrestart`), all `pelagos-sbx-*.service` pause processes are stopped as dependents, but watcher and container processes survive. On restart the stale-sandbox reap detected the dead pauses and removed their CRI metadata — but did not kill the surviving container processes. Those processes held host port bindings (MetalLB speaker on port 7946), BoltDB file locks (Vault with Raft storage), and Unix sockets, causing every subsequent pod restart to fail with EADDRINUSE or bolt timeout. The fix makes `reap_stale_sandboxes` return the names of Running containers in reaped sandboxes so callers can issue `pelagos stop --time 0` for each, applied unconditionally for all container types (not just hostNetwork) (#474).

## `issue_477_no_duplicate_inherited_mounts::test_no_duplicate_mountinfo_on_inherited_mountpoint`
**Requires root** (spawns a real container with a MOUNT namespace). Binds a host tmpdir onto `/sys/fs/bpf` inside the container (a path that typically has an inherited `bpffs` mountpoint in the new MOUNT namespace before our fix). Reads `/proc/self/mountinfo` from inside the container and counts entries whose mount-point field equals `/sys/fs/bpf`. Asserts exactly one entry. **Why it matters:** when a new mount namespace is created, it inherits the host's mount table, including any submounts under `/sys` (e.g. `bpffs` at `/sys/fs/bpf`). A plain `mount(src, tgt, MS_BIND|MS_REC)` onto an already-mounted path stacks a second entry on top — both remain visible in `mountinfo`. Cilium's BPF map subsystem iterates `mountinfo` to locate the `bpffs` mount and aborts when it finds two entries, blocking network policy enforcement for all pods. The fix calls `umount2(tgt, MNT_DETACH)` before each hostPath bind, displacing any inherited mount first so the final count is always exactly one (#477).

## `issue_492_no_duplicate_mountinfo_bidirectional::test_no_duplicate_mountinfo_bidirectional_bpf`
**Requires root** (spawns a real container with a MOUNT namespace and an overlay rootfs). Skips automatically if the host's `/sys/fs/bpf` is not mounted with shared propagation (`shared:N` in `/proc/self/mountinfo`), since the bug only manifests when the source is a shared-peer-group mount. Uses `with_bind_mount_propagated(Bidirectional)` on `/sys/fs/bpf` with an overlay merged dir as effective root — the exact code path used by pelagos-cri for Cilium's `bpf-maps` hostPath volume. Reads `/proc/self/mountinfo` from inside the container and asserts exactly one entry at `/sys/fs/bpf`. **Why it matters:** for Bidirectional (rshared) bind mounts, pelagos calls `mount(null, src, MS_SHARED|MS_REC)` on the source before binding, converting the inherited slave mount to a shared peer (joining the host's bpffs peer group). This leaves the inherited source visible in the child namespace alongside the explicit bind. Depending on kernel version and peer-group propagation behaviour, both can appear as separate entries under `/sys/fs/bpf` in the container's `mountinfo` after `pivot_root`. Cilium's pre-flight check fails with "multiple mount points detected at /sys/fs/bpf" and crash-loops the entire DaemonSet. The fix calls `umount2(src, MNT_DETACH)` after the bind to remove the inherited source from the child namespace; the bind retains its peer-group membership independently so bidirectional propagation continues to work (#492).

## `issue_478_var_run_writable_with_readonly_rootfs::test_bind_mount_via_var_run_symlink_writable_with_readonly_rootfs`
**Requires root** (spawns a real container with MOUNT namespace and a readonly rootfs). Builds an isolated Alpine rootfs copy where `/var/run` is an absolute symlink to `/run` (matching Ubuntu OCI base images and Ubuntu 24.04+ hosts). Sets `readOnlyRootFilesystem: true`. Bind-mounts a host tmpdir onto `/var/run/test-478` (which resolves via the image's `/var/run → /run` symlink to `/run/test-478`). Verifies the container can write a file inside the bound path. **Why it matters:** on Ubuntu 24.04+ hosts, the Cilium DaemonSet requests a hostPath bind mount for `/var/run/cilium/envoy/sockets` (a path under the host's `/var/run → /run` symlink). Without canonicalization of the source path before `mount(2)`, certain kernel/filesystem combinations can fail to correctly associate the bind with the underlying tmpfs, causing EROFS when Envoy tries to create Unix sockets — breaking all network policy enforcement in Cilium-managed clusters (#478).

## `issue_484_bind_mount_writable_without_ro_rootfs::test_writable_bind_without_readonly_rootfs`
**Requires root** (spawns a real container with MOUNT namespace). Bind-mounts a writable host tmpdir onto `/bind-test-484` inside the container with `readOnly=false` and `readOnlyRootFilesystem` also unset (the default writable case). Writes a file into the mount from inside the container and reads it back. **Why it matters:** a bind mount established with `MS_BIND|MS_REC` inherits the source mount's kernel flags, including `MS_RDONLY` if the source filesystem was transiently read-only or if a kernel version quirk propagates the flag. Without an explicit `MS_REMOUNT|MS_BIND` (without `MS_RDONLY`) after the initial bind, the mount can appear read-only to the container even though the source directory is writable on the host and the volume spec says `readOnly: false`. Cilium's `cilium-envoy` DaemonSet hits this when binding `/var/run/cilium/envoy/sockets` and then trying to create Unix sockets — breaking all L7 NetworkPolicy (#484).

## `issue_484_bind_mount_writable_without_ro_rootfs::test_writable_bind_via_var_run_symlink_without_ro_rootfs`
**Requires root** (spawns a real container with MOUNT namespace). Same as the previous test but in a rootfs where `/var/run` is an absolute symlink to `/run` (matching Ubuntu 24.04+ OCI base images). Bind-mounts a host tmpdir onto `/var/run/test-484` (which resolves via the symlink to `/run/test-484`) without `readOnlyRootFilesystem`. Verifies the container can write a file into the bound path. **Why it matters:** the symlink in the container rootfs exercises the `resolve_mount_target_in_root` path, ensuring the combination of symlink resolution AND writable-remount both apply correctly for the `/var/run` → `/run` case that Cilium's envoy DaemonSet uses (#484).

## `issue_484_bind_mount_writable_without_ro_rootfs::test_overlapping_bind_mounts_child_before_parent`
**Requires root** (spawns a real container with MOUNT namespace and `readOnlyRootFilesystem`). Sets up a rootfs with `/var/run → /run` symlink (Ubuntu-like). Registers two bind mounts in the wrong order — child (`/var/run/cilium/envoy/sockets`) before parent (`/run/cilium`) — and verifies that the child mount is writable after the depth-sort fix is applied. **Why it matters:** without sorting bind mounts by destination path depth (ascending), the child bind is established first and the subsequent parent bind covers the intermediate directory with an empty source directory, making the child mount path unreachable via path resolution (the kernel walks through the empty parent source and finds no `envoy/sockets` subdirectory). On a read-only rootfs, the kernel falls back to the overlay directory which is EROFS. Sorting ensures the parent is always mounted before any of its children, matching the behavior of containerd/CRI-O (#484).

## `issue_484_bind_mount_writable_without_ro_rootfs::test_writable_bind_with_nested_mnt_rdonly`
**Requires root** (spawns a real container with MOUNT namespace). Sets up a parent directory containing a nested mount (a bind of a writable tmpfs, then remounted read-only via `MS_BIND|MS_REMOUNT|MS_RDONLY` — which sets `MNT_RDONLY` on the per-mount entry without touching the superblock's `SB_RDONLY`). Binds the parent into a container with `MS_BIND|MS_REC`; the nested bind copy inherits `MNT_RDONLY=true` from the source. Asserts the container can write inside the nested path. **Why it matters:** `MS_BIND|MS_REC` carrying a nested mount whose `MNT_RDONLY` flag is set (but `SB_RDONLY` is clear) is exactly how Cilium's prior container runs can leave `/run/cilium/envoy/sockets` read-only in a new container's namespace. `mount_setattr(AT_RECURSIVE, attr_clr=MOUNT_ATTR_RDONLY)` clears `MNT_RDONLY` recursively without needing to touch the superblock, making the path writable. Failure indicates the AT_RECURSIVE clear regressed (#484).

## `issue_483_env_var_propagation::test_env_var_visible_in_container`
**Requires root** (spawns a real container with MOUNT namespace). Spawns a shell container with `BIN_PATH=/var/lib/rancher/k3s/data/current/bin` set via `.env()` and verifies the variable is visible inside via `echo "BIN_PATH=$BIN_PATH"`. **Why it matters:** Cilium's `apply-sysctl-overwrites` init container expands `$BIN_PATH` in a `nsenter` command; if the variable is absent or contains unexpected bytes, bash word-splitting produces `/cilium-sysctlfix` (just the filename, no directory) which fails with ENOENT. This test is the library-level regression guard; the CRI-level fix (stripping trailing NUL bytes from proto `bytes` fields) is covered by the unit test below (#483).

## `issue_483_env_var_propagation::test_nul_byte_stripped_from_env_value`
**Does not require root** (pure logic test). Simulates the `pelagos-cri` decode path: takes a raw byte slice with a trailing NUL (`b"/path\x00"`) and asserts that filtering all NUL bytes produces a clean string. Also verifies mid-string NULs (e.g. `b"/path\x00with\x00nuls"`) are stripped — the old `strip_suffix(b"\0")` approach only removed a single trailing NUL, leaving any embedded NULs in place. **Why it matters:** the CRI proto `KeyValue.value` is a `bytes` field; some kubelet/proto library versions append a terminating NUL. Without stripping, `String::from_utf8_lossy` includes the NUL in the decoded value. When bash expands an env var containing a NUL character unquoted (e.g. `${BIN_PATH}/bin`), the NUL terminates the C-string and the remainder becomes a separate word, causing the shell to execute `/bin` (or similar) instead of the intended full path (#483).

(`test_run_bounded_limits_concurrency` was renamed to `test_run_bounded_limits_concurrency_and_fails_fast_over_capacity` in #500 — see the `pelagos-cri::cni` section below for its current entry.)

## `pelagos-cri::cri_metrics::tests::test_metrics_endpoint_serves_build_info`
**Does not require root** (`pelagos-cri` unit test, `cargo test -p pelagos-cri --bin pelagos-cri`). Binds an ephemeral loopback port, calls `cri_metrics::install()` (the same function `main.rs` calls at startup), then opens a raw `TcpStream` and issues a plain-text `GET /metrics HTTP/1.1` request (no HTTP client dependency needed for this). Asserts the response starts with `HTTP/1.1 200` and its body contains the `pelagos_cri_build_info{version="..."}` gauge with the crate's own version label. Deliberately a single test function, not several: `PrometheusBuilder::install()` registers a process-global recorder via `metrics::set_global_recorder` and panics if called a second time in the same test binary, so every assertion about the live endpoint has to happen within one `install()` call. **Why it matters:** this is the foundation sub-issue of #496 (Prometheus metrics epic) — before any per-RPC or per-CNI-call instrumentation can land, the `/metrics` HTTP endpoint itself has to actually serve valid, scrapeable Prometheus text format. A regression here (wrong content-type, endpoint not bound, recorder never installed) would silently break every metric added in later sub-issues without any of their own tests catching it, since they only assert metric *values* update, not that the endpoint is reachable at all (#497).

## `pelagos-cri::grpc_metrics::tests::test_grpc_method_label_hot_path_methods` / `test_grpc_method_label_unlisted_methods_collapse_to_other`
**Does not require root** (pure logic tests). Asserts `grpc_method_label()` maps known hot-path gRPC paths (e.g. `/runtime.v1.RuntimeService/RunPodSandbox`) to their method name, and that unlisted methods (e.g. `Version`), malformed paths, and the empty string all collapse to `"other"`. **Why it matters:** the whole point of a match statement instead of using the raw path segment as the label is a deliberately bounded cardinality — if a future edit accidentally changed the fallback to echo the raw path instead of `"other"`, an unexpected or malformed request path would leak an unbounded label straight into Prometheus (#498).

## `pelagos-cri::grpc_metrics::tests::test_in_flight_gauge_reflects_pending_request`
**Does not require root** (`pelagos-cri` unit test, `current_thread` runtime — same thread-local recorder reasoning as the other `grpc_metrics`/`cni` metrics tests). Wraps a `SlowEchoService` stand-in (whose response doesn't resolve until the test calls `release.notify_one()`, via `tokio::sync::Notify`) with `MetricsLayer`, spawns the call as a background task, yields twice so the task actually reaches its `.await` point, then takes exactly **one** snapshot and asserts `pelagos_cri_grpc_requests_in_flight` reads `1.0`. Deliberately only one snapshot per test — `metrics_util::debugging::DebuggingRecorder`'s `Snapshotter::snapshot()` reports gauges as the delta since the last snapshot (it swaps the stored value to 0 on read), so a second snapshot in the same test wouldn't mean what it looks like it means; see the companion test below instead for the completion-side assertion. **Why it matters:** this is the only test that proves the gauge reflects a request that is *genuinely still in flight*, not just an increment immediately followed by a decrement around a call that always resolves synchronously — which is the entire point of #501 (early warning before full saturation, independent of the per-method histograms in #498).

## `pelagos-cri::grpc_metrics::tests::test_in_flight_gauge_nets_to_zero_after_request_completes`
**Does not require root** (`pelagos-cri` unit test). Companion to the test above: runs a request through `MetricsLayer` to completion (fast, no artificial delay), then takes its own single first-ever snapshot and asserts the in-flight gauge nets to `0.0`. **Why it matters:** proves the increment (on request start) and decrement (`InFlightGuard`'s `Drop` impl, on completion) stay balanced — a missing decrement would show `+1.0` here, not `0.0`. The `Drop`-based guard (rather than a plain increment-then-decrement wrapped around the `.await`) specifically exists so a client disconnecting mid-request — which drops the future without running any code after its suspension point — still decrements the gauge instead of leaking a permanently-stuck `+1` (#501).

## `pelagos-cri::grpc_metrics::tests::test_metrics_layer_records_request_for_hot_path_method`
**Does not require root** (`pelagos-cri` unit test). Installs a `metrics_util::debugging::DebuggingRecorder` on a `current_thread` runtime (same reasoning as the `cni.rs` metrics tests — the thread-local recorder must survive `.await` points). Wraps a trivial stand-in `tower_service::Service` (not a real tonic handler — `MetricsLayer`/`MetricsService` only depend on the `Service`/`Layer` traits) with `MetricsLayer`, sends a synthetic `http::Request` with URI `/runtime.v1.RuntimeService/RunPodSandbox`, and asserts: the wrapped service's response passes through unchanged, `pelagos_cri_grpc_requests_total{method="RunPodSandbox"}` incremented by 1, and `pelagos_cri_grpc_request_duration_seconds{method="RunPodSandbox"}` recorded exactly one sample. **Why it matters:** this is the only test that exercises the actual `Service` plumbing (the `poll_ready`/`call`/inner-service-swap pattern) end-to-end rather than just the label-mapping function — a bug in the `mem::replace` bookkeeping or the boxed future could silently drop metrics (or the response) without either of the label-mapping unit tests catching it (#498).

## `pelagos-cri::cni::tests::test_cni_metrics_recorded_for_add_and_del`
**Does not require root** (`pelagos-cri` unit test, `cargo test -p pelagos-cri --bin pelagos-cri`). Installs a `metrics_util::debugging::DebuggingRecorder` as the thread-local default recorder (`metrics::set_default_local_recorder`) on a `current_thread` tokio runtime — deliberately `current_thread`, not multi-thread, so the recorder stays active across `run_bounded`'s `.await` points (a multi-thread runtime could resume `run_bounded` after `spawn_blocking(f).await` on a different OS thread, missing a thread-local recorder entirely). Calls `start_semaphore_gauge_sampler()`, then one `run_bounded("add", ...)` and one `run_bounded("del", ...)`. Snapshots the recorder and asserts: `pelagos_cri_cni_semaphore_permits_max` gauge equals `MAX_CONCURRENT_CNI_CALLS` (set synchronously, no need to wait for the 2s sampler tick), and `pelagos_cri_cni_call_duration_seconds` has exactly one histogram sample for each of `op="add"` and `op="del"`. **Why it matters:** this is the regression guard for #499 (CNI invocation metrics, sub-issue of #496) — if the histogram/gauge instrumentation added around the #494 semaphore ever gets silently dropped (e.g. during a future refactor of `run_bounded`), the CNI call metrics that #500 (fail-fast semaphore behavior change) needs real saturation data from would go quietly empty, and nobody would notice until asking "why is this Grafana panel blank" long after the code changed (#499).

## `pelagos-cri::cni::tests::test_run_bounded_limits_concurrency_and_fails_fast_over_capacity`
**Does not require root** (`pelagos-cri` unit test, `cargo test -p pelagos-cri --bin pelagos-cri`). `#[serial(cni_semaphore)]` — see below. Successor to the pre-#500 `test_run_bounded_limits_concurrency`: spawns `MAX_CONCURRENT_CNI_CALLS * 3` (24) concurrent calls through `run_bounded`, each holding its permit for 100ms (long enough that all 24 reach their `try_acquire()` call before any release, even on a loaded CI runner — this is what makes the exact-count assertions below non-flaky). Asserts observed peak concurrency never exceeds 8 (unchanged property from #494), **and** that exactly `MAX_CONCURRENT_CNI_CALLS` (8) calls succeed while exactly `MAX_CONCURRENT_CNI_CALLS * 2` (16) are rejected with `RunBoundedError::ResourceExhausted`. **Why it matters:** this is the direct behavioral regression test for #500 — before #500, all 24 would eventually succeed via `acquire().await` queuing; after #500 (`try_acquire()`), calls beyond capacity are rejected immediately instead of queued. If `run_bounded` ever silently reverts to queuing, this test's exact `ok_count == 8` assertion fails because more than 8 would eventually succeed (#500).

## `pelagos-cri::cni::tests::test_cni_add_bounded_fails_fast_with_resource_exhausted_when_saturated`
**Does not require root** (`pelagos-cri` unit test). `#[serial(cni_semaphore)]` and `current_thread` runtime — see below. Installs a `metrics_util::debugging::DebuggingRecorder`, then holds every permit on the real (module-global) CNI semaphore via `try_acquire_many(MAX_CONCURRENT_CNI_CALLS)` so the next call is guaranteed saturated rather than racing a real acquire/release. Calls `cni_add_bounded` with a bogus sandbox/netns/conf (never actually reached — rejected before the closure runs) and asserts the result is `Err(CniAddError::ResourceExhausted)` specifically, not a generic error, and that `pelagos_cri_cni_semaphore_rejected_total{op="add"}` incremented by 1. **Why it matters:** `runtime.rs`'s `RunPodSandbox` handler pattern-matches on `CniAddError` to decide between gRPC `RESOURCE_EXHAUSTED` (kubelet retries via its normal backoff) and `INTERNAL` (a real plugin failure) — if that distinction is ever lost (e.g. `CniAddError` collapsed back to a plain `String`), saturation would look identical to a genuine CNI failure to kubelet, defeating the point of #500's fail-fast change (#500).

### Why `#[serial(cni_semaphore)]` on the four `pelagos-cri::cni` tests above (plus `test_cni_metrics_recorded_for_add_and_del`)
`cni_semaphore()` is a single process-global `OnceLock<Semaphore>`, and `cargo test` runs tests within a crate concurrently by default. Before #500 this was harmless — `acquire().await` just queued across tests sharing the semaphore. After #500 (`try_acquire()`), a test that deliberately saturates the semaphore (or generates enough concurrent load to do so incidentally) can cause an *unrelated* concurrently-running test's `run_bounded` call to spuriously fail with `ResourceExhausted` — this was caught directly: adding the saturation test above without `#[serial]` made `test_run_bounded_does_not_block_async_worker` flake in exactly this way in the same PR. `#[serial(cni_semaphore)]` forces all five semaphore-touching tests in this module to run one at a time relative to each other (but still concurrently with unrelated tests elsewhere in the crate).

## `pelagos-cri::cni::tests::test_run_bounded_does_not_block_async_worker`
**Does not require root** (`pelagos-cri` unit test, single-worker-thread tokio runtime). Spawns 4 concurrent `run_bounded` calls whose closures do a blocking `std::thread::sleep(200ms)`, then — while those are in flight — awaits a plain `tokio::time::sleep(10ms)` on the runtime's sole async worker thread and asserts it completes within 150ms. **Why it matters:** this is the direct regression test for #494's root cause — `cni_add`/`cni_del`/`create_netns`/`delete_netns` were `std::process::Command` calls made synchronously inline inside async gRPC handlers (`RunPodSandbox`/`StopPodSandbox`), each physically pinning a tokio worker thread for up to 30s while the CNI plugin retried a not-yet-existing socket. With ~12 worker threads (one per CPU on the affected node) and ~40 pods reconciling simultaneously after a reboot, every worker was pinned at once, so *unrelated* RPCs — including `ListContainers`/`Version` and the CRI calls needed to start Cilium's own init containers — timed out with `DeadlineExceeded`, creating a self-sustaining stall (Cilium can't start because everything is blocked waiting on Cilium's socket, and that blocked traffic starves the very calls needed to start Cilium). The fix moves the blocking I/O onto `tokio::task::spawn_blocking`'s separate blocking pool; if `run_bounded` ever regresses to calling its closure inline, this test's own async sleep stalls behind the 200ms blocking closures and blows past the 150ms threshold, failing loudly (verified: reverting the fix locally made this test fail with an observed ~800ms delay).

## `issue_520_cgroup_move_errno::test_ms_move_errno_survives_subsequent_rmdir`
**Requires root** (`mount(MS_MOVE)` needs `CAP_SYS_ADMIN`; no container/namespace spawn needed — the bug is a pure syscall-ordering issue reproduced directly). Forces `mount(MS_MOVE)` to fail deterministically (source is a plain directory, not a mountpoint → `EINVAL`) and captures the errno immediately afterward, mirroring the fixed code in `src/container.rs`. Then runs `rmdir()` on the same (deliberately non-empty) source directory, which fails with a *different* errno (`ENOTEMPTY`), and asserts the originally captured `EINVAL` was not overwritten. **Why it matters:** the cgroup-staging pre_exec closure (`src/container.rs`, both the `pelagos run` and OCI `create` spawn sites, `#455`) calls `mount(cg_src, cg_tgt, ..., MS_MOVE, ...)` and then *unconditionally* runs `rmdir(cg_src)` before reading `io::Error::last_os_error()` to build the error for a failed move. Since `rmdir()` clobbers `errno`, any genuine `MS_MOVE` failure was reported with the wrong (rmdir's) errno instead of the real one. This surfaced as issue #520: `pelagos run --device ...` on a DGX Spark host (CDI GPU passthrough, #512/#513/#516) failed 100% of the time with a misleading `EOVERFLOW` ("Value too large for data type") that vanished under `strace -f` — consistent with a masked, timing-sensitive `MS_MOVE` race whose real errno was never surfaced. The fix reads `last_os_error()` immediately after `MS_MOVE`, before `rmdir()` runs, at both call sites.

## `rootless_idmap::test_rootless_bind_mount_resolves_symlink_in_non_top_layer`
**Requires non-root + the shared alpine-rootfs** (no `fuse-overlayfs` needed — exercises the native-overlay pre-seed path directly). Regression test for #522's real root cause (distinct from the single-uid-map case above, which #524 already fixed). Builds a synthetic two-layer image where the bottom layer has `/lib` as a symlink to `usr/lib` (with real content already in `usr/lib`) and the top layer has no `/lib` entry at all. Binds a file to `/lib/newfile` — forcing resolution through the symlink — under an explicit single-UID rootless map, and asserts: the container succeeds, `/lib` still resolves as a symlink to `usr/lib` afterward, and the bound file landed at the symlink-resolved location (`/usr/lib/newfile`). **Why it matters:** to avoid the rootless native-overlay+userxattr copy-up `EOVERFLOW` (same failure class as the single-uid-map test above, but occurring even with a *full* subordinate uid/gid range — confirmed on real DGX Spark hardware), pelagos pre-seeds bind-mount targets directly into the overlay upper dir before the overlay is even mounted, sidestepping the kernel copy-up path entirely. The first attempt at this fix resolved path symlinks against only the *topmost* overlay layer — silently mis-resolving any symlink that exists only in a deeper layer (like `/lib` -> `usr/lib`, present only in the base OS layer of real multi-layer images) as a literal path component. That created a real directory at the wrong location in the upper dir, shadowing the true symlink entirely and making `/lib` vanish from the merged view — which broke the dynamic linker for every exec in the container (confirmed via `execve()` returning `ENOENT` on real hardware, traced down to `/lib/ld-linux-*.so.1` being unreachable). The fix (`resolve_mount_target_in_layers()`) checks all lower layers in priority order, matching overlayfs's own merge semantics.

## `issue_549_restart_spawn_config::test_compose_container_has_spawn_config_and_restarts`
**Requires root.** Regression test for #549's real root cause: every `pelagos compose up`-created container previously had `spawn_config: null` in its `state.json` unconditionally — not just "old" containers, as the original bug report assumed (`spawn_service` in `src/cli/compose.rs` built the container directly from `ServiceSpec`, bypassing `cmd_run`/`build_spawn_config` entirely). Reproduces the exact scenario from the issue: a `pelagos compose up`-managed service (`sleep 60` on alpine, one network), restarted directly by container name — not via a full project teardown. Asserts: (1) `state.json` contains a non-null `spawn_config` right after `compose up`; (2) `pelagos restart <container>` on it exits 0; (3) the container is `running` again afterward. **Why it matters:** this is the actual fix — `build_compose_spawn_config` (`src/cli/compose.rs`) derives a `SpawnConfig` from the service's resolved image/network/mounts/caps, mirroring the always-on hardening defaults (seccomp, no-new-privileges, masked-paths) `spawn_service` applies via the existing `security_opt`/`masked_paths_default` SpawnConfig fields, so the generic `cmd_run` path produces an equivalent container on restart. If `spawn_service` ever regresses back to `spawn_config: None`, or the derived config omits something `cmd_run` requires, this test fails at step (2) or (3).

## `issue_549_restart_spawn_config::test_restart_fails_fast_without_stopping_when_no_spawn_config`
**Requires root.** Regression test for #549's compounding problem: `cmd_restart` (`src/cli/restart.rs`) used to stop the container unconditionally first, and only discover the missing `spawn_config` on the start half (inside `start_one`, `src/cli/start.rs`) — leaving a perfectly healthy container `exited` with no narrow recovery path (the issue's reported impact: a brief real Grafana outage that required restarting an entire 10-service monitoring stack to fix one container). Simulates a container with no spawn_config (e.g. a pre-`pelagos start` state format) by stripping the field from a real container's `state.json` after `pelagos run -d`, then calls `pelagos restart`. Asserts: the command fails (non-zero exit) AND the container is still `running` afterward — never touched. **Why it matters:** `cmd_restart` now checks `state.spawn_config.is_some()` *before* calling `cmd_stop`, so an unrestartable container fails loudly while still running instead of being torn down with no way back. If this check is ever moved back to after the stop (or removed), this test fails on the "still running" assertion even though the restart command itself still correctly reports an error.

## `pelagos-cri` backend / RuntimeClass handler selection (issue #577)
Part of epic #574 (shim v2 / Kata support). Covered by `pelagos-cri` unit tests
(`cargo test -p pelagos-cri`, no root) and the `scripts/test-cri.sh` handler section (root + crictl).

**Unit tests (no root):**
- `backend::tests::default_and_native_handlers_resolve` — `""` and `"pelagos"` both resolve to the native backend. Failure means pods without a RuntimeClass (or with the explicit one) would be rejected.
- `backend::tests::unknown_handler_is_invalid_argument` — an unknown handler yields `InvalidArgument` naming the handler. Failure means unknown handlers could silently run natively instead of failing.
- `backend::tests::handler_names_advertise_default_and_native` — the registry's advertised handler list.
- `backend::tests::start_invocation_direct_when_not_systemd` / `start_invocation_wraps_in_scope_under_systemd` — the `pelagos run --detach` command line is unchanged by the refactor: direct off systemd, wrapped in the #336 transient scope (unit name, `--` separator, wrapped argv intact and ordered) under systemd. Failure means containers could stop surviving a CRI restart (#336).
- `runtime::tests::test_run_pod_sandbox_rejects_unknown_runtime_handler` — `RunPodSandbox` with an unknown handler fails with `InvalidArgument` and creates no sandbox state (the check happens before any side effect).
- `runtime::tests::test_run_pod_sandbox_accepts_default_and_native_handlers` — both valid handlers pass the gate (request then fails later with "missing config", proving the gate accepted them).
- `runtime::tests::test_status_advertises_registered_handlers` — `Status` lists `""` and `"pelagos"`, each keeping the `recursive_read_only_mounts` feature (#356).
- `runtime::tests::test_sandbox_proto_reports_runtime_handler` — the recorded handler is returned in `PodSandbox` and `PodSandboxStatus` (it was previously always empty).
- `runtime::tests::test_backend_for_sandbox_falls_back_to_native` — cleanup paths never fail: an unknown recorded handler or a vanished sandbox falls back to the native backend.
- `state::tests::sandbox_json_without_runtime_handler_loads_as_default` / `runtime_handler_survives_serde_roundtrip` — on-disk sandbox state written before the field existed still loads (a CRI upgrade must re-adopt running pods, #336), and the field persists.

**`scripts/test-cri.sh` (root + crictl):**
- *runp with unknown runtime handler is rejected* — real gRPC round trip: the kubelet-visible error contains "unknown runtime handler".
- *runp with runtime handler 'pelagos' succeeds* and *inspectp reports runtimeHandler=pelagos* — the explicit native handler works end to end and is reported back.


## `pelagos-cri` shim v2 client: bootstrap, bundle, Task client (issue #579)
Part of epic #574. All are `pelagos-cri` unit tests (`cargo test -p pelagos-cri shim::`); **none require root, a rootfs, KVM or a real shim**. The loopback test stands in for a real shim with a fake `start` script plus an in-process ttrpc Task server; validation against `pelagos-shim-wasm`, `runsc` and Kata is a later epic item.

- `shim::bootstrap::tests::runtime_type_to_binary` — `io.containerd.kata.v2` maps to `containerd-shim-kata-v2` and malformed runtime types are rejected. Failure means the wrong binary is exec'd, or a bad RuntimeClass handler is accepted.
- `shim::bootstrap::tests::start_and_delete_args` — `start` and `delete` get `-namespace -id -address -publish-binary`, and `delete` also gets `-bundle`. Kata's `Args::validate` rejects empty id/namespace/publish-binary, so a dropped flag means the shim refuses to start.
- `shim::bootstrap::tests::parse_plain_address` / `parse_json_address` / `parse_rejects_empty` — both reply forms of `start` (bare address, JSON `{"version","address","protocol"}`) parse, with defaults of version 2 and ttrpc. Empty or garbage output is an error rather than an empty address we would later try to connect to.
- `shim::bundle::tests::create_persist_load_remove` — bundle dir layout, atomic `config.json`/`address`/`shim.json` writes, record round trip, `list_records` enumeration, idempotent removal. Failure would break re-adoption of live shims after a CRI restart.
- `shim::bundle::tests::rejects_unsafe_ids` / `open_missing_is_not_found` — ids containing `/`, `.`, `..` or empty are refused (no path traversal out of the bundle root); opening a missing bundle is `NotFound`.
- `shim::client::tests::address_normalisation` — bare socket paths get `unix://`; other schemes and trailing newlines are handled. Failure means the ttrpc connect gets an address it cannot parse.
- `shim::client::tests::falls_back_to_task_v2` (no root) — a mock shim that registers only `containerd.task.v2.Task` (as Kata, runsc and the wasm shim do). The first call probes v3, gets "service does not exist", retries on v2 with the answer cached (`task_service()` flips to v2, later calls go straight to v2). Failure means v2-only shims are unreachable: RunPodSandbox for kata fails with `containerd.task.v3.Task service does not exist` (#609).
- `shim::client::tests::speaks_task_v3_when_registered` (no root) — a shim registering the generated v3 service is addressed on v3 and never falls back. Failure means the fallback fires spuriously or v3 shims regressed.
- `shim::client::tests::service_missing_matches_rust_and_go_shim_replies` (no root) — the fallback trigger matches Kata's INVALID_ARGUMENT "... service does not exist", Go shims' (runsc) UNIMPLEMENTED "service containerd.task.v3.Task" and runwasi's INVALID_ARGUMENT "/containerd.task.v3.Task/Create does not exist", but not an ordinary NOT_FOUND or an UNIMPLEMENTED *method*. Failure means runsc pods fail with `UNIMPLEMENTED service containerd.task.v3.Task`, or real method errors trigger a spurious v2 retry (#609).
- `shim::bundle::tests::log_fifo_exists_and_is_drained` (no root) — every bundle gets a `log` FIFO; a writer doesn't block because a drain holds it open; re-opening the bundle (re-adoption) keeps one live drain; removing the bundle stops it. Failure means Go shims (runsc) exit at start with `fifo error: stat log`, or drain tasks leak (#609).
- `shimrt::tests::sandbox_task_gets_pause_image_rootfs` (no root) — with a sandbox image configured the pause task's CreateTask carries the image's overlay rootfs (Kata's agent needs `/pause` there); with no image it carries none; a missing image fails the sandbox with a rootfs error before any CreateTask. Failure means VM-backed pods die with `the file /pause was not found` (#609).
- `shimrt::tests::container_started_by_config_digest_image_id` (no root) — a container whose `image` is the CRI image *id* (sha256 of the image's `oci-config.json`, which is what the kubelet sends) starts on the shim path; the id resolves to the same manifest as the tag; an unknown sha256 is still not found. Failure means every kubelet-created Kata/gVisor container fails with `image "sha256:…" not found in the local store` while `crictl` tests (which pass a reference) stay green (#622).
- `shim::spec::tests` (container resources case) — the kubelet's zero hugepage limits (`1GB=0`) are dropped from the generated spec while a real limit (`2MB=4MiB`) is kept. Failure means runsc pods fail on a cgroup v2 host with `hugetlb.2MB.limit_in_bytes: no such file` once the kubelet sets a cgroup parent (#623).
- `shimrt::tests::container_falls_back_to_shim_start_when_sandbox_shim_rejects_create` / `failed_container_start_leaves_nothing_behind` — extended: removing a container that needed the per-container fallback shuts down *its own* shim (not the pod's), and a fallback shim whose `Create` fails is shut down again. Failure means leaked `pelagos-shim-*.scope` units (shim + runtime processes) accumulate on every failed or fallback container start (#624).
- `shimrt::tests::sandbox_and_container_full_lifecycle` — extended: `remove_sandbox` re-sends `Shutdown` to the pod's shim. Failure means gVisor's shim (which ignores `Shutdown` while tasks exist) outlives the pod when the kubelet stops the sandbox before garbage-collecting its containers (#625).
- `scripts/test-shim-runtimeclass-e2e.sh` (cluster, not `cargo test`) — **the only test that runs shim runtimes through the real kubelet.** On a node running `pelagos-cri` with `--shim-handler kata=… --shim-handler gvisor=…`, creates RuntimeClasses and a two-container pod per runtime and asserts: pod Ready through the kubelet; a guest kernel distinct from the host's; ConfigMap, service-account token and emptyDir (shared between containers) mounts; per-container logs; a pod IP from the cluster CNI; (kata) guest memory sized from the pod's 256Mi limit (#626); a sidecar using an unqualified image name (#630); cross-runtime pod-to-pod ping; clean pod deletion. Run on ipc7 for v0.65.111: 16/16. Failure points at kubelet-visible behaviour no `crictl` test covers (image-id resolution, cgroup parent, volumes, GC ordering).
- `shimrt::tests::missing_sandbox_image_is_pulled_once` (no root) — with a sandbox image configured but absent from the store, two concurrent `ensure_sandbox_image` calls run `<bin> image pull <image>` exactly once (a fake `pelagos` writes the manifest a real pull would); a present image is never pulled; a failing pull returns an error naming the image and the pelagos stderr. Failure means the first Kata/runsc pod on a fresh node fails with `image not found` until someone pulls the pause image by hand, or concurrent pods pull it repeatedly (#619).
- `shim::bootstrap::tests::shim_invocation_wraps_in_a_scope_only_when_asked` (no root) — with a scope unit the shim `start` runs as `systemd-run --scope --slice=pelagos.slice --unit=pelagos-shim-<id>.scope -- <shim> <args>`; without one it runs unchanged. Failure means shims would again live in `pelagos-cri.service`'s cgroup (#618).
- `shim::bootstrap::tests::shim_daemon_lives_outside_the_cri_cgroup` (**root + systemd**; skips otherwise) — a process the fake shim's `start` leaves behind is in a `pelagos.slice` `pelagos-shim-<id>.scope` cgroup, different from the test process's own. Failure means a CRI restart (`KillMode=control-group`) would kill Go shims such as runsc and their containers: the exact failure seen on real hardware (#618).
- `shim::roundtrip::bootstrap_connect_and_lifecycle` — end to end over a real unix ttrpc socket: bootstrap the fake shim (asserts cwd is the bundle dir and the standard flags are passed), persist and reload the address, reconnect from the persisted record, then Connect/Create/Start/State/Kill/Wait/Delete in order, with request fields reaching the server and a server-side error surfacing as `Err`. Failure indicates a break in the bootstrap contract, the generated-client wiring (including the `containerd-shim-protos` 0.12 bump), or call ordering.
- `shim::roundtrip::failing_shim_reports_stderr` — a shim exiting non-zero yields `BootstrapError::Failed(code, stderr)` carrying the shim's own stderr, which is the only diagnostic an operator gets when Kata fails to boot.

## Dead container + dead watcher reported as exited (issue #581)
Only the detached watcher writes `status: exited` into `state.json`. If the container and its watcher are both killed, the file says `running` forever and the CRI used to report a phantom Running container that kubelet never retried (seen as a stuck `Init:0/1` pod on the test node).

**Unit tests (`cargo test -p pelagos-cri`, no root), in `runtime::tests`:**
- `dead_pid_and_watcher_reconcile_to_exited_137` — `running` with a dead pid and dead watcher becomes `exited` with exit code 137. Failure means the phantom-Running bug is back.
- `test_relay_terminates_when_container_and_watcher_vanish` — the log relay (`relay_logs_from_dir`) must drain, stop and return when `state.json` says `running` but the pid and watcher are dead, keeping output written before the vanish. This is the *root cause* of the status stall: the relay used to poll forever (one leaked task per vanished container) and never set `log_done`, so every `ContainerStatus` waited the full 2s, which is crictl's default deadline (seen as `DeadlineExceeded` in `scripts/test-cri.sh`).
- `test_relay_keeps_running_while_watcher_alive` — with a live watcher the relay keeps waiting for the real exit status; a transiently missing container pid must not cut logging short.
- `live_watcher_keeps_running_authoritative` — a live watcher keeps the file authoritative (it is about to record the real status), so a normally exiting container is never given a synthetic 137.
- `live_pid_stays_running` / `starting_container_with_no_pid_is_untouched` — a live process, and a container still starting with `pid` 0, are never marked exited.
- `missing_watcher_pid_falls_back_to_pid_only` — older state files without `watcher_pid` are judged on the pid alone.
- `recorded_exit_status_and_code_are_preserved` — an already-recorded `exited` status and a code already present (e.g. 3, 7) are never overwritten with 137.
- `pid_alive_reports_self_and_not_garbage` — the liveness probe is true for this process and false for 0, negative and nonexistent pids.

**`scripts/test-cri.sh` (root + crictl):**
- *vanished container reported CONTAINER_EXITED* and *reports exit code 137* — creates and starts a container, SIGKILLs both its pid and `watcher_pid` read from `state.json`, then polls `crictl inspect` (up to ~5s). Failure means the CRI trusts a stale `state.json` end to end.

## `pelagos-cri` shim v2 events sink (issue #585)
Part of epic #574. `pelagos-cri` unit/loopback tests (`cargo test -p pelagos-cri shim::`); none need root, KVM or a real shim. Kata runtime-rs 4.4.0 publishes events by calling ttrpc `Events/Forward` on the socket in `TTRPC_ADDRESS` (it never execs `-publish-binary`), so this sink is what a Kata shim needs.

- `shim::events::tests::forwards_decoded_events_in_order` — three events sent through a real ttrpc `EventsClient` arrive decoded (topic, namespace, timestamp, type URL, payload) in send order. Failure of the ordering assertion would break containerd's MUST-order contract (Start before Exit), which the TaskExit item relies on.
- `shim::events::tests::envelope_less_request_is_rejected_not_forwarded` — a `Forward` with no envelope is an error and nothing reaches subscribers, so a malformed shim cannot inject empty events.
- `shim::events::tests::dropped_receiver_does_not_fail_the_shim` — if nobody is listening the sink still answers OK. Failing the RPC would make the shim retry forever.
- `shim::events::tests::replaces_stale_socket_and_locks_down_permissions` — a stale socket file from a crashed run is replaced, the socket is `0600`, `address()` is the plain path, and `shutdown()` removes the file. Failure means a restart cannot rebind, or other local users could publish events.
- `shim::events::tests::placeholder_publish_binary_is_never_empty` — Kata rejects an empty `-publish-binary`.
- `shim::roundtrip::bootstrap_exports_events_sink_as_ttrpc_address` — a fake shim records its environment: `TTRPC_ADDRESS` equals the sink socket, `-address` keeps the containerd-style endpoint, the publish binary is non-empty, and an event forwarded through the recorded path reaches the receiver. With an empty `ttrpc_address` an inherited `TTRPC_ADDRESS` is removed so a shim can never publish into another client's sink. Failure means the two addresses were conflated again (the #579 bug) or the shim would publish nowhere.

## `pelagos-cri` shim TaskExit tracking and `GetContainerEvents` (issue #587)
Part of epic #574. `cargo test -p pelagos-cri --bin pelagos-cri -- shim::exit get_container_events container_stopped`; none need root, KVM or a real shim (loopback ttrpc servers only).

- `shim::exit::tests::decode_each_event_type` — every `Task*` event type decodes to its typed form, including host-prefixed type URLs; a `TaskExit` whose `id` equals the container id (or is empty) is the init process, any other id is an exec. Failure means exec exits would be mistaken for the container exiting (or vice versa).
- `shim::exit::tests::unknown_type_preserved_and_malformed_skipped` — unknown event types decode to `Other` instead of being dropped; a malformed payload is skipped (never a panic, never an error to the shim).
- `shim::exit::tests::exit_recorded_before_waiter_resolves_immediately` — `wait_exit` returns at once when the exit preceded the waiter. Failure is the classic lost-wakeup hang.
- `shim::exit::tests::waiter_before_exit_is_woken` — a pending waiter is woken when the exit is recorded later.
- `shim::exit::tests::duplicate_exit_is_idempotent_and_not_rebroadcast` — the first exit wins and is broadcast once. Failure means the event and the `Wait` fallback could report conflicting or repeated exits.
- `shim::exit::tests::exec_exit_tracked_separately_from_init` — exec exits never populate the init exit slot.
- `shim::exit::tests::exit_for_unknown_id_retained_and_forget_clears` — an exit for a never-seen container is kept (CRI restart case); `forget` and `TaskDelete` clear state so it cannot leak.
- `shim::exit::tests::oldest_exited_entries_evicted_past_cap` — retained exits are bounded; the oldest exited entries go first.
- `shim::exit::tests::end_to_end_through_the_events_sink` — real `EventsSink` + real ttrpc `Events` client + dispatcher: Start then Exit resolves the waiter with the right pid/status, an undecodable event in the middle does not stall later ones, and subscribers see exits in order.
- `shim::exit::tests::fallback_wait_rpc_resolves_without_events` — with the sink silent, the shim's `Wait` RPC resolves the waiter and the exit becomes visible in state and the broadcast.
- `shim::exit::tests::dead_shim_returns_shim_lost` — `Wait` fails and no event arrives: `ShimLost` after the grace period, not a hang.
- `shim::exit::tests::failed_rpc_still_honours_late_event` — `Wait` fails but an event lands inside the grace window: the event wins.
- `runtime::tests::test_container_stopped_event_mapping` — an init exit maps to `CONTAINER_STOPPED_EVENT` with `created_at` in ns from the exit time; exec exits produce no CRI event.
- `runtime::tests::test_get_container_events_unimplemented_without_shim` — with no shim backend the RPC stays `Unimplemented`. Streaming only shim exits would make an evented-PLEG kubelet miss every native container transition.
- `runtime::tests::test_get_container_events_streams_shim_exits` — with a tracker wired, init exits stream in order and exec exits are filtered out.

## `runtime::tests::test_kill_exec_wrapper_reaps_setsid_session` sentinel fix (issue #589)
The sentinel `sleep` is now located by exact argv (`sleep <dur>`) via `find_sleep`, not by a cmdline substring. The old substring match could return the wrapper shell before the real `sleep` forked, so `kill_exec_wrapper` ran too early, orphaned the `sleep` (about 30% of runs under load), and the test still passed because it asserted on the dead shell's pid. The leaked `sleep` held the test's stdout/stderr pipe for ~6.7 hours, hanging any `| tail` style run. Failure of this test now means `kill_exec_wrapper` really left the setsid'd grandchild alive.

## `pelagos-cri` CRI to OCI spec generator (issue #591)
Part of epic #574. `cargo test -p pelagos-cri --bin pelagos-cri -- shim::spec`; no root, KVM or real shim needed (the device test `stat`s `/dev/null`). The builders are pure, so every rule is asserted directly on the typed `oci_spec::runtime::Spec`.

**Annotation invariants (what Kata keys on):**
- `shim::spec::tests::container_always_typed_container_with_sandbox_id` — container specs carry `container-type=container`, `sandbox-id`, container/sandbox name, namespace and image name. A missing type makes Kata boot a VM per container.
- `shim::spec::tests::sandbox_always_typed_sandbox` — the sandbox spec is typed `sandbox` and defaults to a `/pause` process.
- `shim::spec::tests::user_annotations_cannot_override_reserved_keys` — pod annotations naming a reserved `io.kubernetes.cri.*` key are discarded for both containers and sandboxes. Failure means a pod could flip its container type or join another pod's VM.
- `shim::spec::tests::sidecar_label_does_not_change_cri_container_type` — the kubelet's `sidecar_container` label is metadata only; the OCI type stays `container`.
- `shim::spec::tests::sandbox_resources_become_annotations` — pod CPU/memory hints become `sandbox-cpu-*` / `sandbox-memory` annotations Kata sizes the VM from.

**Process:**
- `shim::spec::tests::argv_follows_cri_entrypoint_cmd_rules` — same rules as the native path (CRI command overrides entrypoint and drops image cmd; args replace only cmd).
- `shim::spec::tests::empty_argv_is_an_error`, `env_merges_image_then_cri_overriding_by_key`, `cwd_prefers_cri_then_image_then_root` — empty command rejected; image env first with CRI overriding by key in stable order; cwd precedence CRI > image > `/`.
- `shim::spec::tests::user_string_follows_containerd_rules` — `resolve_user` follows containerd's `oci.WithUser` (verified against its source, #593): bare uid takes its gid from passwd and falls back to gid **0** when there is no entry (an earlier version of this generator wrongly used gid = uid); a name needs a passwd entry; `uid:gid` numeric is taken as given; `name:group` resolves the group via `/etc/group`; unknown names/groups and out-of-range ids are errors.
- `shim::spec::tests::user_resolution_in_spec` — the CRI user string (`runAsUser[:runAsGroup]`, else `runAsUserName`, else the image user) is resolved through the image's user database; supplemental groups merge and dedupe.
- `shim::spec::tests::usernames_error_without_a_user_database` — names fail loudly when no database is supplied instead of silently becoming uid 0.
- `shim::spec::tests::capabilities_default_add_drop_all_privileged` — default set, add/drop (case and `CAP_` prefix insensitive), `drop: [ALL]` + `add: [X]` yields exactly `{X}` (drops apply before adds; this caught an ordering bug during development), privileged is every capability.
- `shim::spec::tests::unknown_capability_is_an_error`, `every_listed_capability_parses` — typos fail loudly; every name in the built-in lists is a real `oci-spec` capability.
- `shim::spec::tests::process_flags` — tty, no-new-privileges, `oomScoreAdj` (the `i32::MIN` unset sentinel is omitted), AppArmor localhost profile, SELinux label.

**Root, mounts, namespaces, paths:**
- `shim::spec::tests::root_is_relative_rootfs_and_honours_readonly` — root is `rootfs` (the shim mounts it) and carries read-only.
- `shim::spec::tests::mounts_standard_set_then_cri_binds_in_order` — standard `/proc /dev /dev/pts /dev/shm /dev/mqueue /sys /sys/fs/cgroup` first, then CRI binds, then caller extras; options for private/`rslave`/`rshared` propagation and `ro`/`rro`.
- `shim::spec::tests::pod_netns_joined_by_path_and_host_modes_omit_namespaces` — the pod netns is joined by path; host network/PID/IPC modes omit those namespaces.
- `shim::spec::tests::masked_and_readonly_paths_default_explicit_and_privileged` — OCI default masked/readonly paths, an explicit list replaces them, privileged gets none (the builder's own default would otherwise leak them in).

**Resources, seccomp, devices:**
- `shim::spec::tests::resources_and_cgroup_path` — memory, swap, CPU shares/quota/period, cpuset, hugepages; cgroups path is `<sandbox cgroup parent>/<container id>`; nothing emitted when unset.
- `shim::spec::tests::seccomp_only_emitted_for_localhost_and_never_when_privileged` — RuntimeDefault and Unconfined emit no profile, Localhost carries the loaded one, privileged ignores it.
- `shim::spec::tests::seccomp_profile_loader_round_trips_json` — profile JSON loads; bad JSON and a missing file error.
- `shim::spec::tests::devices_listed_and_allowed_in_cgroup` — `/dev/null` resolves to char 1:3, appears in `linux.devices` and as an allow rule; a non-device is rejected.

**Round trips:**
- `shim::spec::tests::image_defaults_from_manifest` — image config extraction from `manifest.json`, tolerant of missing fields and malformed env entries.
- `shim::spec::tests::config_json_round_trips_and_is_written_to_a_bundle` — serialize then parse is lossless, key fields are present on disk, and `Bundle::write_config` stores identical bytes.
- `shim::spec::tests::generated_spec_is_readable_by_pelagos_oci_parser` — pelagos's own `OciConfig` parser (used by `pelagos create`) accepts the generated spec.
- `shim::roundtrip::bootstrap_connect_and_lifecycle` now writes a *generated* sandbox spec into the bundle instead of `{}`, so the loopback shim bootstrap runs against a real config.json.

**Known gaps (tracked on #591/#574):** an explicit RuntimeDefault seccomp profile is not generated (the shim/guest default applies).

## `pelagos-cri` rootfs Mount descriptors (issue #593)
Part of epic #574. `cargo test -p pelagos-cri --bin pelagos-cri -- shim::rootfs`. Most tests are hermetic (fake store in a tempdir). Four are **root-gated** and print `skipping ...` and pass trivially when not root: `whiteout_hides_lower_layers`, `opaque_directory_hides_lower_layers`, `descriptor_mounts_a_real_image_as_a_shim_would`, `real_image_user_resolution` (the last two also need a pulled image in `/var/lib/pelagos`). Run them as root on a node with an image (ipc7) and check the output has no `skipping` lines (`--nocapture`).

- `shim::rootfs::tests::find_manifest_by_reference_digest_and_missing` — lookup by reference, manifest digest; unknown image and a missing images dir are `ImageNotFound`.
- `shim::rootfs::tests::layers_are_top_first_deduplicated_and_verified` — lowerdir order is top-first, repeated layer digests collapse (overlayfs rejects duplicates), and a layer without the `.pelagos_complete` marker (interrupted extraction) is an error naming it.
- `shim::rootfs::tests::wasm_and_layerless_images_are_rejected` — Wasm and zero-layer images have no overlay rootfs.
- `shim::rootfs::tests::overlay_options_string` — exact `lowerdir=..,upperdir=..,workdir=..,metacopy=off` format.
- `shim::rootfs::tests::plan_describes_overlay_creates_scratch_and_cleans_up` — descriptor is `overlay`/`overlay` with real layer paths; scratch parent `0700`, upper/work `0755`; the API `Mount` has an empty target (the shim mounts into its own `<bundle>/rootfs`); cleanup removes everything and is idempotent.
- `shim::rootfs::tests::invalid_ids_and_empty_layers_rejected` — path-unsafe ids (`..`, `/`, `:`, `,`) and empty layer lists are rejected before anything is created.
- `shim::rootfs::tests::many_layers_fall_back_to_short_aliases` — 60 layers overflow the one-page mount option limit with real paths; the plan switches to short symlink aliases that keep layer order and point at the real layers, stays under the limit, and cleanup removes the aliases. UNVERIFIED: how Kata's share_fs overlay path treats symlinked lowerdirs (check during Kata validation).
- `shim::rootfs::tests::too_many_layers_and_unfittable_options_are_errors_that_leave_nothing_behind` — more than overlayfs' 500-layer cap, or option strings that cannot fit even aliased, are clear errors with no scratch or alias directories left.
- `shim::rootfs::tests::mountinfo_parsing_detects_a_live_upper` — the guard that stops cleanup deleting an in-use upper dir matches only overlays with exactly that `upperdir` (not a prefix of another id, not a non-overlay mount).
- `shim::rootfs::tests::parse_passwd_and_group_skip_comments_and_junk`, `top_layer_overrides_lower_layers`, `layered_users_resolve_with_containerd_rules`, `missing_passwd_leaves_numeric_uids_working` — layered `/etc/passwd`/`/etc/group` lookup: top layer shadows lower, group falls through independently, numeric uids work with no passwd.
- `shim::rootfs::tests::symlinked_passwd_is_refused_not_followed` — an image `etc/passwd -> /etc/passwd` (or symlinked `etc`) is refused. Failure means an image could make the CRI read the host's user database.
- `shim::rootfs::tests::whiteout_hides_lower_layers` (root) — a char-device 0:0 whiteout hides the entry and lower layers, including a whiteout of a parent directory.
- `shim::rootfs::tests::opaque_directory_hides_lower_layers` (root) — a `trusted.overlay.opaque` directory hides lower layers below it but still serves its own files.
- `shim::rootfs::tests::descriptor_mounts_a_real_image_as_a_shim_would` (root, needs a pulled image) — mounts the overlay from the `Mount` fields exactly as a shim would, reads image content through it, confirms writes land in the planned upper dir, checks cleanup refuses while mounted, then unmounts and cleans up. This is the proof the descriptor is a mount the kernel accepts.
- `shim::rootfs::tests::real_image_user_resolution` (root, needs a pulled image) — user resolution through a real image's layers.

## `pelagos-cri` pod network ordering for shim sandboxes (issue #595)
Part of epic #574. `cargo test -p pelagos-cri --bin pelagos-cri -- podnet`. The netns tests are **root-gated** (they print `skipping ...` and pass trivially when not root): run on ipc7 with `--nocapture` and check there are no `skipping` lines. They use a fake CNI plugin via `PELAGOS_CNI_BIN_DIRS`, never the node's real CNI, and unique `pcri-t595...` netns names.

The CNI sequence was extracted from `run_pod_sandbox` / `stop_pod_sandbox` into `podnet.rs` (behaviour-preserving) so native and shim pods share it.

- `podnet::tests::shim_policy_rejects_host_network_and_missing_cni` — `hostNetwork` pods are `INVALID_ARGUMENT` and a missing CNI config is `FAILED_PRECONDITION` for shim handlers (a VM cannot join the host netns, and the native pelagos bridge sandbox is useless to it); an ordinary pod passes.
- `podnet::tests::cni_bin_dirs_env_override_is_searched_first` — `PELAGOS_CNI_BIN_DIRS` entries come first, defaults retained.
- `podnet::tests::setup_runs_add_into_an_existing_netns_and_brings_lo_up` (root) — the plugin logs `ADD netns_exists=yes`, the reported IP is returned, and `lo` is UP (read via `SIOCGIFFLAGS` inside the netns) by the time setup returns. Failure means a VM could be started against an unconfigured netns.
- `podnet::tests::add_failure_cleans_up_the_netns` (root) — a failing ADD is `INTERNAL` mentioning CNI ADD and leaves no `/run/netns/pcri-*` behind for the kubelet's retry.
- `podnet::tests::shim_teardown_stops_the_shim_before_cni_del` (root) — the stop future runs while the netns still exists; the plugin's DEL then logs `stopped=yes netns_exists=yes`; the netns is removed only afterwards. Failure means CNI DEL / netns removal could run under a live VM.
- `podnet::tests::rejected_shim_sandbox_has_no_side_effects` — policy rejections make no CNI call and create no netns.
- `state::tests::sandbox_json_without_sysctls_loads_empty_and_roundtrips` — on-disk sandbox state written before `sysctls` existed still loads; sysctls survive a round trip.
- `shim::spec::tests::pod_sysctls_are_emitted_in_the_sandbox_spec_only` — pod sysctls become `linux.sysctl` on the sandbox spec (host-side net sysctls do not reach a guest netns) and never on container specs. Closes the #591 gap.

## `pelagos-cri` shim stdio, logs and exec (issue #597)
Part of epic #574. `cargo test -p pelagos-cri --bin pelagos-cri -- shim::stdio shim::exec`. Not root-gated: FIFOs and an in-process mock ttrpc Task server only (no KVM, no real shim). Port-forward needs no stdio work: it dials the pod IP in the CNI netns (`streaming.rs`), which is how Kata pods are reachable too.

- `shim::stdio::tests::log_writer_frames_lines_and_joins_partials` — raw bytes become `<rfc3339nano> <stream> F <line>` records; a line split across writes is joined; empty lines survive; an unterminated tail is held until `finish` (idempotent); streams are tagged independently. Failure means `crictl logs` output is corrupted or loses lines.
- `shim::stdio::tests::log_writer_splits_overlong_lines_as_partial_records` — a line longer than `MAX_PARTIAL` is emitted as `P` records then an `F` terminator, bounding memory for a container that never prints a newline.
- `shim::stdio::tests::log_writer_appends_across_reopen` — reopening the log (CRI restart / re-adoption) appends instead of truncating.
- `shim::stdio::tests::stdio_create_fills_requests_and_cleans_up` — real FIFOs are created; `CreateTaskRequest`/`ExecProcessRequest` carry the paths; a terminal has no stderr FIFO and no stdin when not requested; `remove` unlinks; stale files from a crash are replaced.
- `shim::stdio::tests::pump_writes_cri_log_and_fans_out_to_attach` — stdout/stderr FIFO bytes reach both the CRI log and a live broadcast subscriber (attach); bytes written immediately before `finish` are not lost (the drain waits for reactor readiness; a plain `try_read` dropped them); the trailing partial line is flushed; subscribers see the channel close.
- `shim::stdio::tests::pump_capture_is_bounded_and_per_stream` — ExecSync capture keeps stdout and stderr separate, caps each stream, and sets `truncated`.
- `shim::stdio::tests::terminal_pump_has_single_stream` — a tty pump reads only the merged stdout stream.
- `shim::stdio::tests::stdin_writer_reaches_reader_and_close_gives_eof` — stdin writes (from cloned handles) reach the reader in order and `close` produces EOF; a closed writer stays closed for all clones.
- `shim::exec::tests::spec_derives_from_container_process` — the exec `Process` replaces args/env/cwd/terminal but inherits user, no-new-privileges and the rest of the container's process (an exec must not escape the container's security settings); same-key env overrides.
- `shim::exec::tests::spec_rejects_empty_command`, `base_process_reads_generated_bundle_config` — empty command is an error; the container process is read from the bundle `config.json`, and a missing config is a clear error.
- `shim::exec::tests::exec_sync_captures_output_and_exit_code` — against the mock shim: Exec → Start → Wait → Delete in order, the guest's stdout/stderr (written into the FIFOs the CRI handed over) are captured, the exit code is returned, the process spec reaches the shim with the right type URL, and the FIFOs are removed.
- `shim::exec::tests::exec_sync_timeout_kills_and_flags` — a hung exec is SIGKILLed via the shim, reaped and deleted; `timed_out` is set and the code is 137.
- `shim::exec::tests::exec_sync_shim_error_still_cleans_up` — a dead shim yields an error, not a hang or a panic, and leaves no FIFOs behind.
- `shim::exec::tests::streaming_session_resize_close_and_finish` — streaming exec: a subscriber attached before start sees the first output, stdin is wired, ResizePty and CloseIO reach the shim, `finish` deletes the exec and removes the FIFOs.

Test-isolation fix (found while verifying #597 as root on ipc7): the root-gated `podnet` tests drive `cni_add_bounded` and so draw from the process-wide CNI semaphore; they now also hold the `cni_semaphore` serial key. Without it, `test_cni_add_bounded_fails_fast_with_resource_exhausted_when_saturated` and `test_run_bounded_limits_concurrency_and_fails_fast_over_capacity` failed intermittently (a podnet test held a permit) — invisible when not root because the podnet tests skip.

## `pelagos-cri` shim backend wiring (issue #599)
Part of epic #574. `cargo test -p pelagos-cri --bin pelagos-cri -- shimrt backend main:: container_rpcs`. Not root-gated: a fake `containerd-shim-fake-v2` script (prints the address of an in-process mock ttrpc Task server) and mock Task servers, no KVM. New flag: `pelagos-cri --shim-handler NAME=/path/to/containerd-shim-X-v2` (repeatable); without it nothing changes for native nodes (no events sink, `GetContainerEvents` stays unimplemented).

- `main::tests::shim_handler_flags_parse_and_validate` — `NAME=BINARY` parsing; missing `=`, empty halves, reserved names (`""`, `pelagos`) and duplicates are errors.
- `backend::tests::shim_handlers_resolve_and_are_advertised_but_cannot_shadow_native` — configured shim handlers resolve and are advertised in `Status`; they can never replace the default/native handlers; unconfigured handlers are still rejected.
- `shimrt::tests::sandbox_and_container_full_lifecycle` — sandbox: shim bootstrapped, bundle `config.json` carries the pod netns and hostname, Create+Start issued. Container: the shim receives the `overlay` rootfs descriptor, bundle and stdio FIFOs; the spec has image defaults + CRI env, the sandbox-id annotation and the pod `resolv.conf` mount; guest output appears in the CRI log (`stdout F ...`); stop reports the exit, remove deletes the task and the bundle, remove is idempotent; sandbox stop issues kill/delete/shutdown and remove drops the bundle.
- `shimrt::tests::natural_exit_is_reported_and_log_flushed_without_stop` — a task that exits by itself is noticed through the Wait RPC (no events needed) and its log is drained, so the kubelet never reads a partial log after seeing "exited".
- `shimrt::tests::container_falls_back_to_shim_start_when_sandbox_shim_rejects_create` — the sandbox shim rejects Create; the runtime runs the shim `start` bootstrap for that container, creates/starts it on the returned address, and later drives it (kill) through the shim that owns it, not the sandbox's. This is the agreed fallback for the unverified "containers join the sandbox shim" assumption (decided at Kata validation).
- `shimrt::tests::failed_container_start_leaves_nothing_behind` — both shims reject Create: error surfaced, no tracked task, bundle and overlay scratch removed.
- `shimrt::tests::failed_sandbox_start_shuts_the_shim_down_and_cleans_up` — a failed sandbox Create sends Shutdown (no half-started VM) and removes the bundle; the pod is unknown afterwards.
- `shimrt::tests::unknown_handler_and_unknown_container_errors` — unknown handler / sandbox / container are typed errors; stopping unknown things is a no-op.
- `shimrt::tests::exec_sync_runs_in_the_container_and_captures_output` — ExecSync end to end through the runtime (derived process spec, captured stdout, exit code).
- `shimrt::tests::resolv_conf_renders_servers_searches_and_options` — pod DNS rendering.
- `runtime::tests::test_container_rpcs_dispatch_to_shim_runtime` — CRI `StartContainer`, `ContainerStatus` (running; LogPath under the pod log dir), `ExecSync`, `StopContainer` (exited, code 137, log complete) and `RemoveContainer` on a shim-handler sandbox reach the shim runtime, never the native `pelagos` CLI (no `pelagos rm` / systemd calls: the earlier version of this test took 25 s because RemoveContainer fell through to the native path). Also: CRI container events now carry the pod status and every container status of the pod (unknown containers keep identifiers only).

Streaming Exec/Attach on shim containers return `UNIMPLEMENTED` (asserted in the dispatch test) until #601. Not covered here (follow-ups on the epic): streaming Exec/Attach over SPDY for shim containers (the `shim::exec`/`shim::stdio` primitives exist; `streaming.rs` still runs `pelagos exec`), shim re-adoption after a CRI restart, stats, and real-shim validation. RunPodSandbox/StopPodSandbox for shim handlers are exercised by Kata validation on ipc7 (they need root netns/CNI).

Hardening found by the #599 root runs: `shim::bootstrap::run` retries `ETXTBSY` ("text file busy") on spawn (up to 10 x 25 ms). A freshly written shim binary can be briefly busy while another thread's fork holds its write fd; it made `shim::roundtrip::failing_shim_reports_stderr` flaky (1 in ~5 root runs) once more tests wrote scripts in parallel. Covered by repeated runs of the `shim::roundtrip` and `shimrt` tests.

## `pelagos-cri` shim re-adoption (issue #602)
Part of epic #574. `cargo test -p pelagos-cri --bin pelagos-cri -- shimrt readopt`. Not root-gated (fake shim + mock Task servers). A "restart" is a fresh `ShimRuntime` over the same root/store after the old runtime's pumps are closed.

- `shimrt::tests::readopt_reattaches_running_exited_and_lost_tasks` — after a restart the sandbox shim is reconnected (Connect); a running task is re-attached (State gives its FIFOs; the pump resumes and *appends* to the CRI log; stop goes through the re-attached client and cleans up), a task that finished meanwhile is recorded as exited with its real status, a task the shim no longer knows is recorded as 137 and reported `Lost`. Failure means a CRI restart would orphan, hang or mis-report shim containers.
- `shimrt::tests::readopt_reports_lost_sandbox_and_leaves_its_bundle` — an unreachable sandbox shim is reported, its containers become exit 137, and its bundle directory is **left on disk** (a dead shim may leave overlay mounts under it; deleting blindly could reach through them).
- `shimrt::tests::reattach_rootfs_derives_paths_without_creating_anything` — the rootfs cleanup handle is rebuilt with the same paths `plan_rootfs` used, creating nothing; alias dir included only if present.
- `runtime::tests::test_readopt_shim_updates_cri_records` — `RuntimeSvc::readopt_shim` leaves a live pod and its running container Running, and sets a pod whose shim vanished NotReady with its containers Exited(137) so the kubelet replaces it. Startup no longer re-materialises native pelagos sandbox state for shim sandboxes.

## `pelagos-cri` shim stats (issue #604)
Part of epic #574. `cargo test -p pelagos-cri --bin pelagos-cri -- shim::stats shimrt::tests::usage container_rpcs`. Not root-gated.

- `shim::stats::tests::v1_cpu_and_working_set` — cgroups **v1** `Metrics` (what Kata's guest reports): CPU total ns, memory usage, working set = usage − total_inactive_file, saturating (inactive > usage cannot underflow the kubelet's eviction input).
- `shim::stats::tests::v2_usec_converted_to_nanos` — cgroups **v2** payloads: `usage_usec` × 1000, working set from `inactive_file`.
- `shim::stats::tests::empty_metrics_are_zero_and_junk_is_an_error` — an empty payload is zero usage; an unknown type URL or a malformed payload is a typed error (never a panic).
- `shimrt::tests::usage_maps_shim_stats_and_degrades_to_none` — the mock shim's `Stats` is decoded; a shim error, an unknown container and an exited container all give `None`, so a stats call can never fail a CRI list.
- `runtime::tests::test_container_rpcs_dispatch_to_shim_runtime` (extended) — `ContainerStats` and `PodSandboxStats` for a shim container report the shim's numbers (CPU 5 000 000 ns, working set 600), not host cgroup reads, and the pod aggregate includes the container.

## `pelagos-cri` shim streaming exec/attach and log rotation (issue #601)
Part of epic #574. `cargo test -p pelagos-cri --bin pelagos-cri -- shimrt streaming stdio::tests::log_writer_reopen container_rpcs`. Not root-gated. The SPDY transport itself (`streaming.rs`) has no in-process client, so the SPDY glue is verified by the CRI streaming conformance bucket on a cluster node (critest `Streaming`) — **not run for this change** — while everything shim-side is covered below.

- `shimrt::tests::streaming_exec_session_gets_live_output_and_exit` — `start_exec` subscribes to output *before* the process runs (first output not missed), `wait` returns the guest exit status, `finish` closes the output channel so the SPDY relay ends instead of hanging; unknown container is a typed error.
- `shimrt::tests::attach_follows_live_output_and_exposes_stdin` — attach sees output written to the container's stdout FIFO after the attach point; a container created with `stdin` exposes its stdin writer, one without does not; unknown container is a typed error.
- `shimrt::tests::reopen_log_makes_the_pump_follow_a_rotated_file` — after the kubelet renames the CRI log and calls `ReopenContainerLog`, new output lands in a fresh file at the original path, not the rotated one. Without this, a rotated shim container's logs would silently go to the old inode.
- `shim::stdio::tests::log_writer_reopen_follows_a_rotated_file` — the writer-level behaviour: writes follow the renamed inode until `reopen`, then the new file; partial lines survive.
- `streaming::tests::resize_frames_parse_single_multiple_and_junk` — kubelet resize frames (`{"Width":..,"Height":..}`, several per read, junk ignored) become `ResizePty` calls.
- `runtime::tests::test_container_rpcs_dispatch_to_shim_runtime` (extended) — CRI `Exec`/`Attach` on a shim pod register a streaming token carrying the shim container id (the SPDY handler then talks to the shim rather than running `pelagos exec`); previously `UNIMPLEMENTED`.

Refactor note: the exit-code/FIN sequence at the end of a native exec moved verbatim into `send_exit_and_fins` so both paths share the ordering crictl depends on (error stream first, then stdout/stderr FINs). Behaviour-preserving, but covered only by the cluster streaming bucket.

## scripts/test-shim-handlers-script.sh

No root, no rootfs, no cluster. Exercises `scripts/pelagos-cri-shim-handlers.sh`
against a temporary env file: add, replace (one entry per name), remove, list;
that unrelated flags and variables in `cri.env` survive edits; that bad names,
the reserved `pelagos` name, missing binaries and specs without `=` are
rejected; and that both unit templates declare the optional `EnvironmentFile`
and consume `$PELAGOS_CRI_ARGS`. A failure means enabling a shim handler would
silently drop operator settings or the units would ignore the file.

#669 additions (still offline, with `MEMINFO`/`SHM_SIZE_KB`/`UNIT_DIR` overrides):
`add kata=...` stays silent when `/dev/shm` fits `--shm-pods` pods, warns with the
need and a suggested `--size-dev-shm` percentage when it does not, says to run
fewer pods when the need exceeds 90% of RAM, and never warns for non-Kata
handlers; `--size-dev-shm` writes a `Type=oneshot` unit ordered `Before=`
`pelagos-cri.service` (not an fstab line) and rejects junk or >90% sizes. A
failure means operators would get no sizing warning, or a unit that applies the
size too late or never.

## scripts/test-image-diffids.sh (needs a pelagos store; sudo)

Regression for #632. For a pulled+retagged image and an image built `FROM` a
pulled base (and, with `REGISTRY=host:port`, for what a plain-HTTP registry holds
after `image push`), asserts that for every layer `gunzip < blob | sha256sum`
equals `rootfs.diff_ids[i]` in the exported config. Stock containerd verifies
this and rejects the image otherwise ("wrong diff id"). Before the fix (v0.65.112)
distroless:nonroot fails 13 of 13 layers retagged and 13 of 14 built, exactly as
reported; after it all pass. Unit tests `image::tests::diff_id_is_hash_of_uncompressed_content_not_of_the_blob`
and `config_diff_ids_rewritten_only_when_they_differ` cover the helpers: a config
that is already consistent is left byte-identical (digest unchanged), otherwise
only `rootfs.diff_ids` is replaced. Run `PELAGOS="sudo target/release/pelagos"
BASE=gcr.io/distroless/static:nonroot REGISTRY=localhost:5000 scripts/test-image-diffids.sh`.


## scripts/test-portforward-multi.sh (cluster) and streaming::tests::port_forward_serves_consecutive_connections_on_one_session (unit)

Regression for #617 (`kubectl port-forward` died after the first connection).
The unit test runs `handle_port_forward` against a real SPDY client over
loopback and a local echo "pod": three consecutive error+data stream pairs with
idle gaps on ONE SPDY session must each be forwarded, the server must keep the
session open between them, and it must end when the client closes. It fails
if the server closes the session after the first relay finishes.
The script does the same through a real kubelet/CRI: starts a tiny HTTP pod on
NODE, opens one `kubectl port-forward`, and asserts 8 sequential requests, a
request after an idle gap, 10 concurrent requests, and that the forward process
is still alive. Needs kubectl access from the machine running it (run it on a
control-plane node with `KUBECTL="sudo kubectl"`). On v0.65.112 it fails
(0/8); with the fix 4/4 pass. critest Streaming 5/5 still passes (port-forward
specs close their own session).

## cni::tests::test_cni_args_format and cni::tests::stock_style_plugin_accepts_our_cni_args (unit)

#611. `test_cni_args_format` pins the exact `CNI_ARGS` string the CRI sends
(`IgnoreUnknown=1;K8S_POD_NAMESPACE=..;K8S_POD_NAME=..;K8S_POD_UID=..`) by
calling the real `cni_args()` (the old test re-implemented the format and so
could not fail). `stock_style_plugin_accepts_our_cni_args` runs `run_plugin`
against a fake plugin that behaves like stock `bridge`: it exits with
`ARGS: unknown args [...]` unless `IgnoreUnknown=1` is present. It fails if the
flag is dropped. Verified on a live Cilium node (ipc7): a pod created through the
new binary got its Cilium IP, so Cilium's K8sArgs accepts `IgnoreUnknown`.

## scripts/ci-shim-e2e.sh + .github/workflows/shim-e2e.yml (CI, root, needs /dev/kvm)

#635. The only automated test that runs REAL shims (Kata 4.4.0, gVisor
20261116.0, checksum-pinned) through a REAL kubelet. On a GitHub ubuntu-latest
runner it builds pelagos and pelagos-cri, installs the shims, starts pelagos-cri
with `--shim-handler kata=... --shim-handler gvisor=...` through the shipped
`pelagos-cri-shim-handlers` helper and `cri.env` (so the unit wiring is exercised
too), starts a one-node k3s (pinned v1.35.5+k3s1) whose runtime is pelagos-cri
with k3s's stock flannel CNI (this needs `IgnoreUnknown=1`, #611), then runs
`scripts/test-shim-runtimeclass-e2e.sh` (17 checks: Ready, distinct guest kernel,
Kata VM sized from limits, volumes, logs, pod IP, cross-runtime ping, clean
delete) and `scripts/test-portforward-multi.sh` (#617). Runs on PRs/pushes that
touch the shim path or the harness, and as a **gate in release.yml**. Failure
dumps the pelagos-cri and k3s journals and pod descriptions. A failure here means
a kubelet-visible shim regression that no mock test covers. Not a developer-machine
script: it starts k3s and writes /opt/kata. arm64 is not covered: hosted arm
runners have no /dev/kvm (probe on #635), so Kata arm64 needs real hardware.

## Release package-test: shim-handler files (.github/workflows/release.yml, #639)

Not a cargo test. After installing the built `.deb` on a clean amd64 and arm64
runner, the "Verify installation" step asserts that the package ships the
shim-handler helper (`/usr/bin/pelagos-cri-shim-handlers`), `cri.env.example`,
the Kata and gVisor RuntimeClass manifests, the guide, and a
`pelagos-cri.service` whose `EnvironmentFile`/`PELAGOS_CRI_ARGS` wiring is intact.
A failure means a packaging change would leave installs unable to enable Kata or
gVisor handlers, which nothing else would notice until an operator tried.
`scripts/test-shim-handlers-script.sh` also checks that wiring on the packaged
unit source (`pkg/nfpm/pelagos-cri.service`). The AUR packages and
`scripts/install.sh` are not exercised by CI (AUR PKGBUILDs are only parsed by the
release's `.SRCINFO` step).

## scripts/test-shim-failure-recovery.sh (root, on a node with Kata; also in the shim-e2e CI gate)

#641/#642. Through the real kubelet, a Kata pod with a Secret volume is
SIGKILLed twice: first its shim (`containerd-shim-kata-v2`), then its VMM
(`qemu-system`). For each kill it asserts that the sandbox is replaced (a
different sandbox id is Ready and the pod is `1/1 Running` again) and that no
qemu or shim process of the old sandbox is left. Before the fix a killed shim
left the pod Ready and later stuck in Terminating with the VM orphaned, and a
killed VMM left the sandbox Ready forever (RunContainerError loop, no
SandboxChanged). Unit coverage in `shimrt/tests.rs`:
`dead_shim_marks_the_sandbox_lost_and_its_containers_exited` (fails without the
sandbox watch), `deliberate_stop_is_not_reported_as_a_lost_shim` (our own
StopPodSandbox must not look like a loss) and
`sandbox_cgroup_pids_match_only_the_exact_trailing_component` (the reaper only
matches `/<sandbox id>` at the end of a cgroup path, because Kata moves qemu out
of the shim's scope into the pod cgroup).

## scripts/measure-secret-propagation.sh (measurement, not pass/fail; needs the kata handler)

#645. After each Secret update it timestamps, per pod, when the kubelet applied
it to the pod's own host-side volume dir and when the pod sees it: a native pod
and a Kata pod mounting the same Secret on one node. The kubelet syncs each pod's
volumes on its own schedule (about a minute with jitter), so each pod must be
compared with its own host-side file, not with another pod's. Result on ipc7
(v0.65.115, 4 rounds): the kubelet took 52-90 s; the native pod saw the change
1-2 s later (one 10 s outlier) and the Kata guest 1-2 s later in every round. The
delay is the kubelet's, the Kata/shim path adds about a second. Use it to check
that this stays true.


## scripts/test-shim-cri-restart.sh (root, on a node with the handlers; in the shim-e2e CI gate)

#644 (property behind #602 and #618). For each runtime (Kata and/or gVisor) a pod
is started through the real kubelet, `pelagos-cri` is restarted, and the test
asserts: the shim is the same process (pid still alive), the sandbox is still
Ready with the same id, the pod is Running and the container never restarted
(restartCount 0), and the guest's `/proc/uptime` kept counting (a restarted VM or
sandbox would reset it; this also proves `kubectl exec` works again). It prints
the shim's cgroup: Kata's shim sits in the pod's kubelet cgroup, gVisor's in its
`pelagos-shim-<id>.scope`. A failure means a CRI restart (an upgrade, a crash)
kills or disturbs running shim pods. It checks the property, not the mechanism,
so it holds whichever cgroup a shim ends up in.

## scripts/test-wasm-compose-e2e.sh (root; needs wasmtime and the wasm32-wasip1 target; in the wasm-e2e-tests CI job)

#70. A compose project with a Linux service (alpine) and a Wasm service (a synthetic
Wasm image built from a small Rust module). The Linux service writes a file into a
shared named volume; the Wasm service reads it through a WASI preopened directory
and logs `greeting=<env> message=<file contents>`. Asserts: `compose up` accepts the
project; the Wasm service starts and logs (before #70 it never did, and the project
silently vanished); the service env arrives as WASI env; the shared-volume data
arrives; `compose ps` lists both. A second project asking a Wasm service for ports
and a memory limit must be refused with an error naming both (before the fix
`compose up` printed "started" and the supervisor failed in the background). `compose
down -v` must return within 30 s and leave no `wasmtime` process: before the Wasm
subprocess became a process group leader, `kill(-pid)` reached nothing, down waited
out the supervisor's 60 s timeout, and the runtime kept running.

## src/cli/compose.rs Wasm service unit tests

#70. `wasm_service_unsupported`: a plain Wasm service, and one with env, volumes,
read-write bind mounts and a command, are accepted; each option a Wasm service cannot
honour (networks, ports, dns, memory, cpus, user, workdir, cap-add, cap-drop,
apparmor, selinux, tmpfs, read-only bind mounts) is rejected by name.
`wasm_service_error_names_the_service_and_every_offending_option` checks the error
text names the service and all offending options. Run with
`cargo test --bin pelagos cli::compose`.

## scripts/test-image-volume-e2e.sh (kubelet end-to-end; node needs the handlers it tests)

#616. A pod with a Kubernetes image volume (`volumes: - image: {reference: ...}`,
KEP-4639) and a `subPath` volumeMount, through the real kubelet, on the native
handler and optionally Kata/gVisor (`RUNTIMES="native kata"`). The volume image
(`busybox:1.36-musl`) differs from the container image (alpine) so the test can tell
which it sees. It asserts: the pod becomes Ready; the volume image's files are visible;
the container's own image is not what is mounted; the volume is read-only; a binary
from it executes (no `noexec`); `subPath: etc` exposes only that directory; and after
the pods are removed (the check waits up to 150 s for the kubelet's container
garbage collection, which is what triggers RemoveContainer and releases the staging) nothing is
orphaned under `/run/pelagos-cri/imgvol`: anything still staged must belong to a container the
CRI still lists; a staged volume whose container is gone fails the test. Before the fix the pod started but the volume was an empty
writable directory (4 of the 8 native checks failed). Node-local checks go through
`NODE_EXEC` (e.g. `ssh -q <node>`).

## pelagos-cri `imgvol` unit tests (pelagos-cri/src/imgvol/tests.rs)

#616. `secure_join` resolves a sub path inside an image root: plain, empty, absolute
and relative symlinks (resolved against the image root, never the host), `..` clamped
at the root, symlinks that point above it, loops, and missing paths (`NotFound`, which
becomes "sub path does not exist"). `mounts_under` matches a directory and its children
only. `stage` rejects bad container ids and unknown images without leaving a directory;
`cleanup_stale` keeps only listed containers. `stage_mounts_layers_read_only_and_unstage_detaches`
(needs root, skips otherwise) mounts two layers for real: the upper layer shadows the
lower, the mount is read-only, a sub path selects one directory, a missing sub path
fails and cleans up, and `unstage` detaches every mount and leaves the layer store untouched.

## scripts/test-compose-startup.sh (root; needs alpine:3.20; fixtures in scripts/compose-startup-context/)

#653. `pelagos compose up` (background mode) used to fork the supervisor, sleep 200 ms and
print "Project started" whatever happened next, so a startup failure was invisible (exit 0,
then `no project found`). Four scenarios against real containers: (1) a healthy project: `up`
exits 0 and `compose ps` lists the service the moment it returns (no sleep in the test);
(2) a project whose second service cannot spawn: `up` exits non-zero, the error says the
project failed to start and names the service, no project stays registered, the service that
did start is rolled back, no container state dir is left, and it fails promptly; (3) the same
project with `--no-wait`: returns 0 at once saying started (old behaviour), and the supervisor
still rolls it back in the background; (4) a service waiting on a port that never opens with
`--startup-timeout 5`: `up` exits non-zero with `still starting after 5 s` after about 5 s (not
the dependency's 60 s), and `compose down` abandons it cleanly. Before the change scenarios 2
and 4 fail (and 3 does not exist). The test also found, and guards, a pre-existing leak: a
service whose spawn failed left its container state dir behind and `compose ps` then
mistook the failed project for a live one.

## src/cli/compose.rs startup handshake unit tests

#653. The frame (status byte, length, text) round-trips, including multi-line and non-ASCII
text, and is not accepted until complete. `wait_for_startup` returns `Started` with the
supervisor's notes, `Failed` with its text, `SupervisorDied` when the pipe closes without a
frame or with a cut-short one, `TimedOut` while the supervisor is still going, and
`SupervisorDied` when the supervisor process has exited but something still holds the
pipe's write end open (the read end is non-blocking: a blocking read there waited forever,
which this test caught). `StartupNotifier` sends exactly one frame (a later call is a
no-op) and `none()` is silent. Run with `cargo test --bin pelagos cli::compose`.

## scripts/test-kata-secret-volumes.sh (root-less script; needs a node with the Kata handler and a kubectl; also runs in the shim-e2e CI job)

#659. `up`/`check`: a Kata pod shaped like the one that did not recover after a node cold boot
(11 Secret volumes, 3 containers, some volumes mounted by two containers) reaches Running, all
three containers run, and each container reads every one of its secret mounts. Asserts the
shape works at all, so a regression in shared or watchable secret mounts shows up here. The
cold-boot case itself could not be reproduced (a clean reboot of ipc7 recovered in about 40 s
with zero rejected Creates), so this does not claim to cover it; `check` can be re-run after a
real reboot. `negative`: a Kata pod bind-mounting a host path that does not exist makes the shim
reject every container Create. Asserts that, only counting journal lines written after the pod
was created (an earlier run's line must not pass it): the CRI escalates after 3 consecutive
rejections with an error-level line, the cause names the missing source, the missing host mount
source is reported with its destination, a diagnostics bundle (summary, error, config.json)
exists, and the kubelet still sees the failure on the pod. The last assertion is the "do not hide
the failure" requirement: diagnostics are added, the error is not swallowed. A failure of the
escalation assertions means a stuck sandbox is silent again.

The same scenario then covers recycling (#660): after 5 consecutive rejections the CRI declares
the sandbox lost so the kubelet recreates the pod (asserted: an ERROR line "RECYCLING it"
numbered "recycle 1 of 2" that names the cause). The recreated pod fails the same way (the spec is
deterministic), and the test waits for the cap: exactly 2 recycles for the pod, then an ERROR
"NOT recycling" and the failure goes on as before. That last part is what stops a deterministic
error looping through fresh sandboxes and looking like progress; if it fails, recycling is
unbounded. It takes several minutes (kubelet backoff between sandbox retries);
`CAP_WAIT_ROUNDS` bounds the wait for the cap.

## pelagos-cri shim::diag unit tests

#659. `root_cause` reduces the real guest error from ipc9 (nested escaping, three-level error
chain, 25-frame backtrace) to `agent create container: No such file or directory (os error
2)`, keeps a host-side error readable (chain steps capped, no `Others(` wrapper), and returns an
unstructured error as is, bounded to 300 characters. `is_escalation_point` fires at 3, 10, 30 and
then every 100 (a stuck sandbox must not flood the log or the disk). `missing_mount_sources`
names bind sources that do not exist on the host (including those given only by `rbind`) and
ignores proc/tmpfs mounts and invalid JSON. `capture` writes the bundle with the cause and the
missing mount in `summary.txt` and keeps only the newest 5 bundles per sandbox. Run with
`cargo test -p pelagos-cri shim::diag`. `RecycleLimiter` (#660) admits two recycles per
pod within the hour, refuses a third without recording the refusal, keeps pods independent, and
admits another once the oldest recycle ages out of the window.


## pelagos-cri backend::stop_args_tests unit tests

#672. No root, no rootfs. `stop_args` builds the `pelagos stop` argv for the native CRI path.
`default_has_no_timeout_flag` asserts `None` (StopPodSandbox) adds no `-t`, so `pelagos stop`
keeps its 10 s default. `kubelet_timeout_is_passed_through` asserts the kubelet's StopContainer
timeout reaches `pelagos stop -t N`, including `0` (kill now). A failure would mean
`terminationGracePeriodSeconds` is again capped at 10 s. The container's own stop signal needs
no CRI change: it is already passed at create as `--stop-signal` and read by `pelagos stop`.
Run with `cargo test -p pelagos-cri stop_args`.

## pelagos-cri invoke::tests unit tests

#673. No root, no rootfs. `bounded_command_is_killed_at_limit` runs `sleep 30` through
`output_bounded` with a 200 ms limit and asserts it returns `None` in under 5 s: a hung
`systemctl`/`pelagos stop` must not block a sandbox stop forever. `bounded_command_returns_output_within_limit`
asserts a fast command's output comes back unchanged (the bound must not eat results).
`call_timeout_uses_default_without_env` asserts the default applies when
`PELAGOS_CRI_CALL_TIMEOUT_SECS` is unset. Run with `cargo test -p pelagos-cri invoke::`.

## pelagos-cri image::tests::layers_dir_usage_cold_walk_is_concurrent_and_correct

#678. No root. Builds 40 real layer directories, then calls `layers_dir_usage` cold. It asserts the
summed size and inode count equal a direct serial `walk_dir_usage` of each layer (the concurrent
walks lose or double nothing, and the directory passed in is the one walked, not the fixed
`LAYERS_DIR`). After deleting one layer it asserts the second call equals the total minus that
layer, which only holds when the remaining layers come from the cache. A failure means the cold
`ImageFsInfo` walk is wrong or no longer cached, and `crictl`'s 2 s preflight can fail again after
a CRI restart. Run with `cargo test -p pelagos-cri layers_dir_usage`.
||||||| 0b8ae76

## test_state_records_real_exit_time

#679. Requires root and the alpine rootfs. A detached container runs `sleep 1; exit 3`. Four
seconds later `state.json` must say `exited` with exit code 3 and a `finished_at_ns` inside the
first three seconds after the run began, i.e. the real exit, not the time of the read. A failure
means the detached watcher stopped recording the exit time, and the CRI would report the moment
it noticed the exit again (skewing kubelet restart backoff).

## pelagos-cri real_finished_at unit tests

#679. No root. `real_finished_at_prefers_recorded_exit_time` asserts a recorded exit time wins over the
observation time. `real_finished_at_falls_back_when_absent_or_implausible` asserts `None`, zero,
negative and future-of-observation values fall back to the observation time (older state files,
vanished watchers, clock skew). Run with `cargo test -p pelagos-cri real_finished`.

## pelagos-cri reported_image_identity_prefers_resolved_and_falls_back / pick_repo_digest_prefers_the_named_repo

#662. No root. The CRI must report the pullable `repo@sha256:<manifest digest>` as `image_ref` and the
config digest as `image_id` (containerd's convention), falling back to the creation string for state
records written before the fields existed. `pick_repo_digest` must choose the digest of the repo the
requested name refers to when an image has several repo digests. A failure means ContainerStatus again
echoes the kubelet's string or the config digest, and `<repo>@<imageID>` is not pullable (KubeVirt
migration targets fail with `manifest unknown`). Run with `cargo test -p pelagos-cri reported_image pick_repo`.

## scripts/test-cri.sh C6 "imageRef is a pullable repo@sha256 reference (#662)"

#662. Needs root, crictl and a running pelagos-cri (the cluster-cri-e2e.sh step). After `crictl inspect` of
a running container, asserts `"imageRef"` matches `repo@sha256:<64 hex>`. A failure means the end-to-end
path (create records the image identity, status reports it) regressed, which the unit tests cannot see.

## test_stop_force_kill_records_137

#686. Requires root and the alpine rootfs. A detached `sleep 3600` (pid 1, no SIGTERM handler) is stopped with
`-t 1`, so the grace expires and the cgroup kill ends it. Asserts state.json says `exited` with
`exit_code` 137. Before the fix `stop` rewrote a stale copy of the state and left `exit_code` unset, which
the CRI reported to the kubelet as exit 0, so a killed pod looked successful.

## test_stop_clean_exit_keeps_its_exit_code

#686. Requires root and the alpine rootfs. A workload traps SIGTERM and exits 3 inside the grace period.
Asserts the recorded `exit_code` stays 3. Guards the opposite failure: the fix for the force-kill case must
not overwrite the status the watcher recorded.

## pelagos-cri exited_without_a_recorded_code_is_not_reported_as_success / cli::stop finalize tests

#686. No root. `exit_code_or_unknown(None)` is 137 (not 0), real codes pass through. In `cli::stop`,
`force_killed_container_without_a_record_gets_137` and `recorded_exit_status_is_never_overwritten` assert
`finalize_stopped_state` fills only gaps. Run with `cargo test --bin pelagos cli::stop` and
`cargo test -p pelagos-cri exited_without`.

## pelagos-cri shimrt ledger tests (shm_ledger_*, shm_guard_promise_*, kata_sandbox_promise_*)

#664. No root. `shm_ledger_admits_within_cap_and_refuses_beyond`: promises up to the allowance are admitted, the
next is refused with the #664 message naming `--shim-shm-overcommit`, and a refusal records nothing.
`shm_ledger_release_frees_room_and_reserve_is_idempotent`: re-reserving the same id is not double counted,
release frees room. `shm_ledger_overcommit_factor_scales_the_allowance`: factor 1.0 refuses what 2.0 admits.
`shm_ledger_adopt_counts_without_checking`: a re-adopted sandbox after a CRI restart counts against new ones.
`shm_guard_promise_is_the_limit_or_the_default_without_margin`: promise = pod limit or the 640 MiB default, no
margin. `kata_sandbox_promise_is_recorded_refuses_overshoot_and_is_released_on_stop` drives a real
`ShimRuntime` with a fake kata-named shim and a 5 MiB allowance: the first sandbox's promise is recorded and
written to `shm-promise` in its bundle, a second that would overshoot is refused with nothing left behind, and
stopping the first lets the second in. A failure means the node can again admit more Kata guest memory than
`/dev/shm` holds, or leaks promises and refuses pods that fit. Run with `cargo test -p pelagos-cri shimrt::tests`.
