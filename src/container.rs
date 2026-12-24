//! Container process management using Linux namespaces.
//!
//! This module provides a modern, type-safe interface for spawning processes in isolated
//! Linux namespaces, similar to containers. It uses the [`nix`](https://docs.rs/nix) crate
//! for safe syscall wrappers and [`bitflags`](https://docs.rs/bitflags) for ergonomic
//! namespace combinations.
//!
//! # Overview
//!
//! The main entry point is [`Command`], which provides a builder pattern for configuring
//! and spawning containerized processes. The API is similar to [`std::process::Command`]
//! but with additional support for:
//!
//! - **Linux namespaces** - Isolate processes (PID, Mount, UTS, IPC, User, Net, Cgroup)
//! - **chroot** - Change root directory for filesystem isolation
//! - **Pre-exec callbacks** - Execute code before the target program runs
//!
//! # Examples
//!
//! ## Basic container with namespace isolation
//!
//! ```no_run
//! use pelagos::container::{Command, Namespace, Stdio};
//!
//! let mut child = Command::new("/bin/sh")
//!     .with_namespaces(Namespace::UTS | Namespace::PID | Namespace::MOUNT)
//!     .with_chroot("/path/to/rootfs")
//!     .stdin(Stdio::Inherit)
//!     .stdout(Stdio::Inherit)
//!     .stderr(Stdio::Inherit)
//!     .spawn()
//!     .expect("Failed to spawn container");
//!
//! let status = child.wait().expect("Failed to wait for container");
//! ```
//!
//! ## With pre-exec callback for mounting filesystems
//!
//! ```no_run
//! # use pelagos::container::{Command, Namespace};
//! fn mount_proc() -> std::io::Result<()> {
//!     // Mount proc filesystem inside container
//!     // Implementation details...
//!     Ok(())
//! }
//!
//! let child = Command::new("/bin/sh")
//!     .with_namespaces(Namespace::MOUNT | Namespace::PID)
//!     .with_chroot("/path/to/rootfs")
//!     .with_pre_exec(mount_proc)
//!     .spawn()?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Architecture
//!
//! The implementation uses [`std::process::Command::pre_exec`] to combine namespace
//! creation, chroot, and user callbacks into a single atomic operation before `exec()`.
//!
//! ## Execution flow
//!
//! 1. Parent process calls `spawn()`
//! 2. `fork()` creates child process
//! 3. In child, `pre_exec` callback runs:
//!    - Unshare specified namespaces
//!    - Change root if configured
//!    - Run user pre_exec callback
//! 4. Child calls `exec()` to replace with target program
//!
//! # Safety
//!
//! This module uses `unsafe` in the following places:
//!
//! - **`pre_exec` callback**: Must be signal-safe and cannot allocate. Only simple
//!   syscalls (unshare, chroot, chdir) are performed.
//!
//! # Linux Requirements
//!
//! - **Kernel 3.8+** for basic namespace support
//! - **CAP_SYS_ADMIN** or root for most namespace operations
//! - **User namespaces** (kernel 3.8+) allow unprivileged containers
//!
//! # Phase 2 Improvements
//!
//! - ✅ Enhanced error handling with [`thiserror`](https://docs.rs/thiserror)
//! - ✅ Consuming builder pattern for better ergonomics
//! - ✅ Bitflags for namespace combinations
//! - ✅ Comprehensive documentation
//! - ⏳ Unit tests (in progress)

#![allow(dead_code)] // Allow unused items during incremental development

use bitflags::bitflags;
use nix::sched::{unshare, CloneFlags};

/// Portable type for rlimit resource constants.
/// glibc defines `__rlimit_resource_t` (c_uint), musl uses plain `c_int`.
#[cfg(target_env = "gnu")]
pub type RlimitResource = libc::__rlimit_resource_t;
#[cfg(not(target_env = "gnu"))]
pub type RlimitResource = libc::c_int;
pub use seccompiler::BpfProgram;
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::unix::io::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{self, ExitStatus as StdExitStatus};
use std::sync::atomic::{AtomicU32, Ordering};

/// Counter for unique overlay merged-dir names.
static OVERLAY_COUNTER: AtomicU32 = AtomicU32::new(0);

/// Largest overlay option string handed to mount(2) (a page is 4096 bytes, with room
/// for the NUL). The kernel copies the mount data argument in with a one-page limit
/// and silently truncates the rest, so a long `lowerdir=` list is cut mid-path and the mount fails with
/// ENOENT (#612).
const OVERLAY_OPTIONS_MAX: usize = 4000;
/// Slack for the fixed parts of the option string: the option names and the longest
/// flag set (`,squash_to_uid=0,squash_to_gid=0,allow_other`) come to about 75 bytes.
const OVERLAY_OPTIONS_SLACK: usize = 100;

/// Short runtime-dir path for the symlink aliases of an overlay's lower layers,
/// derived from the scratch base's name (`overlay-<pid>-<n>` -> `o<pid>-<n>`).
fn overlay_alias_dir_for(merged: &std::path::Path) -> PathBuf {
    let base = merged
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let short = base.strip_prefix("overlay-").unwrap_or(&base);
    crate::paths::runtime_dir().join(format!("o{short}"))
}

/// If the overlay option string for `lowers` would not fit one page, create short
/// symlink aliases (`<alias_dir>/0`, `/1`, ...) and return the aliased
/// `lowerdir` value to use instead; `None` when the real paths fit. overlayfs
/// resolves the symlinks when it mounts, so the aliases are needed only until
/// then (the caller removes `alias_dir` at teardown). Errors, instead of letting
/// the kernel truncate, when even the aliases do not fit.
fn alias_long_overlay_lowers(
    lowers: &[PathBuf],
    upper: &std::path::Path,
    work: &std::path::Path,
    alias_dir: &std::path::Path,
) -> io::Result<Option<String>> {
    let join = |v: &[PathBuf]| {
        v.iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(":")
    };
    let fixed = upper.as_os_str().len() + work.as_os_str().len() + OVERLAY_OPTIONS_SLACK;
    if join(lowers).len() + fixed <= OVERLAY_OPTIONS_MAX {
        return Ok(None);
    }
    std::fs::create_dir_all(alias_dir)?;
    let mut aliases = Vec::with_capacity(lowers.len());
    for (i, l) in lowers.iter().enumerate() {
        let link = alias_dir.join(i.to_string());
        match std::fs::remove_file(&link) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        std::os::unix::fs::symlink(l, &link)?;
        aliases.push(link);
    }
    let joined = join(&aliases);
    if joined.len() + fixed > OVERLAY_OPTIONS_MAX {
        let _ = std::fs::remove_dir_all(alias_dir);
        return Err(io::Error::other(format!(
            "overlay mount options for {} layers are {} bytes even with short aliases \
             (limit {OVERLAY_OPTIONS_MAX}): the image has too many layers",
            lowers.len(),
            joined.len() + fixed
        )));
    }
    Ok(Some(joined))
}

/// Counter for unique pivot_root put_old directory names.
/// Combined with the parent PID (captured before fork) to produce a globally
/// unique name even when many containers share the same rootfs directory.
static PIVOT_ROOT_COUNTER: AtomicU32 = AtomicU32::new(0);

/// Counter for unique per-container DNS temp-dir names.
static DNS_COUNTER: AtomicU32 = AtomicU32::new(0);

/// Counter for unique per-container hosts temp-dir names.
static HOSTS_COUNTER: AtomicU32 = AtomicU32::new(0);

/// Fixed directory name (inside the container's new root) used to stash a
/// recursive bind of the parent's `/proc` across `pivot_root`, so it can be
/// used as a fallback if mounting a fresh procfs is rejected by the kernel
/// (nested/in-pod builds — see the proc-mount fallback and #426).  Always
/// detached and removed before `exec`.
const PROC_STASH_NAME: &str = ".pelagos_proc_stash";

// Re-export SeccompProfile for public API
pub use crate::seccomp::SeccompProfile;

/// Wrap an `io::Error` inside a `pre_exec` hook while preserving its
/// `raw_os_error()`.
///
/// `std::process::Command` reports `pre_exec` failures to the parent through a
/// helper pipe whose wire format is essentially "the child's `errno`". When a
/// pre_exec hook returns an `io::Error` whose `raw_os_error()` is `None` (which
/// is what `io::Error::other(format!(...))` produces — `Other`-kind, no errno),
/// std falls back to a generic `EINVAL (22)`. The actual cause (`EACCES`,
/// `EPERM`, `ENOENT`, …) is silently discarded and the user sees the
/// notoriously unhelpful `Failed to spawn process: Invalid argument (os error 22)`.
///
/// This helper preserves the original errno when present, so the parent
/// surfaces the real failure reason. When the source error has no errno (a
/// genuine custom error), we keep the formatted context — the parent will still
/// see EINVAL but at least logging shows the message.
#[inline]
fn pre_exec_err<E: Into<io::Error>>(ctx: &str, e: E) -> io::Error {
    let e: io::Error = e.into();
    if let Some(eno) = e.raw_os_error() {
        log::debug!("pre_exec: {}: {}", ctx, e);
        io::Error::from_raw_os_error(eno)
    } else {
        io::Error::other(format!("{}: {}", ctx, e))
    }
}

/// Returns `true` if the calling thread holds `CAP_SYS_ADMIN` in its effective
/// capability set.
///
/// This is the predicate that decides whether pelagos must create a **user
/// namespace** before unsharing the other namespaces.  Creating NS/PID/NET/UTS/
/// IPC namespaces via `unshare(2)` requires `CAP_SYS_ADMIN` in the current user
/// namespace.  A plain root process on the host has it, so the direct-unshare
/// path works.  But when pelagos itself runs as uid 0 **inside** a
/// capability-restricted container — a k8s pod (even a "privileged" one whose
/// bounding set is trimmed) or a nested `pelagos` container — that capability is
/// absent, and the direct `unshare` fails with `EPERM`/`EINVAL`.  In that case
/// we must unshare `CLONE_NEWUSER` first to obtain a full capability set within
/// the new user namespace (the rootless path), which is exactly what makes
/// `pelagos build`'s `RUN` steps work in-pod (see #426).
///
/// Reads `CapEff` from `/proc/thread-self/status`.  Capabilities are per-thread
/// and `unshare(2)`/`fork(2)` inherit the *calling thread's* set, so we inspect
/// the calling thread (not `/proc/self`, which is the thread-group leader).
/// Fails **open** (returns `true`, i.e. "assume we have it, use the legacy
/// direct-unshare path") if the field cannot be read or parsed, so this never
/// perturbs the normal host path.
fn has_effective_cap_sys_admin() -> bool {
    const CAP_SYS_ADMIN: u32 = 21;
    has_effective_cap(CAP_SYS_ADMIN)
}

/// Returns `true` if the calling thread holds capability `cap` (a `CAP_*`
/// number) in its effective set.  Reads `CapEff` from `/proc/thread-self/status`
/// — capabilities are per-thread, and `unshare(2)`/`fork(2)` inherit the calling
/// thread's set.  Fails **open** (returns `true`) if the field cannot be read or
/// parsed, so a probe failure never blocks a path that would otherwise work.
fn has_effective_cap(cap: u32) -> bool {
    let status = match std::fs::read_to_string("/proc/thread-self/status") {
        Ok(s) => s,
        Err(_) => return true,
    };
    for line in status.lines() {
        if let Some(hex) = line.strip_prefix("CapEff:") {
            if let Ok(caps) = u64::from_str_radix(hex.trim(), 16) {
                return caps & (1u64 << cap) != 0;
            }
        }
    }
    true
}

/// Read the host (outermost) PID of the calling process from `/proc/thread-self/status`.
///
/// In a PID-namespaced grandchild, `getpid()` returns 1 (the in-namespace PID).
/// cgroupv2 `cgroup.procs` requires the host/init-namespace PID.  The kernel
/// always exposes the full NSpid chain in `/proc/self/status`:
///
///   NSpid:  <host_pid>  [<ns1_pid>  ...]   ← outermost first
///
/// Falls back to `getpid()` if the file cannot be read or parsed, so the caller
/// produces a clear ENOENT from the cgroup write rather than a silent wrong value.
fn read_host_pid() -> libc::pid_t {
    let Ok(status) = std::fs::read_to_string("/proc/thread-self/status") else {
        return unsafe { libc::getpid() };
    };
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("NSpid:") {
            if let Some(first) = rest.split_whitespace().next() {
                if let Ok(pid) = first.parse::<libc::pid_t>() {
                    return pid;
                }
            }
        }
    }
    unsafe { libc::getpid() }
}

// ── Rootless overlay helpers ────────────────────────────────────────────────

/// Returns true if the pelagos layer store resides on a btrfs filesystem.
///
/// Native overlayfs with btrfs lower layers is broken for rootless containers:
/// btrfs uses 64-bit inode numbers, and in a user namespace the kernel's
/// overlayfs inode-translation overflows for inodes ≥ 2³², returning EOVERFLOW
/// on getdents64 / mkdir / stat inside the overlay.  Fresh probe directories
/// have low inode numbers and avoid the overflow (false positive), so we detect
/// btrfs statically via statfs(2) rather than by probing mkdir success.
fn layer_store_is_btrfs() -> bool {
    // BTRFS_SUPER_MAGIC from <linux/magic.h>
    const BTRFS_SUPER_MAGIC: u64 = 0x9123683e;
    let layer_store = crate::paths::layers_dir();
    let Ok(path_c) = std::ffi::CString::new(layer_store.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    let mut sfs: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(path_c.as_ptr(), &mut sfs) } != 0 {
        return false;
    }
    sfs.f_type as u64 == BTRFS_SUPER_MAGIC
}

/// Probe whether native overlayfs with `userxattr` is supported (kernel 5.11+).
///
/// A child enters a new user+mount namespace; the PARENT writes uid/gid maps
/// to `/proc/<child_pid>/uid_map` (only the parent namespace can do this —
/// after `unshare(NEWUSER)`, the child cannot write its own uid_map).
/// The child then attempts a tiny overlay mount with `userxattr`. Result is
/// cached in a `OnceLock` so the probe runs at most once per process.
///
/// Returns false immediately when:
/// - The layer store is on btrfs (64-bit inode overflow in user namespaces)
fn native_rootless_overlay_supported() -> bool {
    use std::sync::OnceLock;

    // Btrfs: inode number overflow in user namespaces — must use fuse-overlayfs.
    if layer_store_is_btrfs() {
        log::debug!(
            "rootless overlay: layer store is btrfs — skipping native overlay (use fuse-overlayfs)"
        );
        return false;
    }

    static RESULT: OnceLock<bool> = OnceLock::new();
    *RESULT.get_or_init(|| {
        // Upper/work/merged on /tmp (tmpfs) — supports user xattrs needed by userxattr overlayfs.
        let Ok(tmp) = tempfile::TempDir::new() else {
            return false;
        };
        let base = tmp.path();
        let upper = base.join("upper");
        let work = base.join("work");
        let lower = base.join("lower");
        let merged = base.join("merged");

        // Create all probe directories.
        for d in [&upper, &work, &lower, &merged] {
            if std::fs::create_dir_all(d).is_err() {
                return false;
            }
        }

        let host_uid = unsafe { libc::getuid() };
        let host_gid = unsafe { libc::getgid() };

        // Pipes for parent↔child synchronisation.
        // ready_pipe: child sends its PID to parent after unshare.
        // done_pipe:  parent signals child after writing uid/gid maps.
        let mut ready_pipe = [0i32; 2];
        let mut done_pipe = [0i32; 2];
        if unsafe { libc::pipe(ready_pipe.as_mut_ptr()) } != 0
            || unsafe { libc::pipe(done_pipe.as_mut_ptr()) } != 0
        {
            return false;
        }
        let (ready_r, ready_w) = (ready_pipe[0], ready_pipe[1]);
        let (done_r, done_w) = (done_pipe[0], done_pipe[1]);

        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return false;
        }
        if pid == 0 {
            // Child: close unused pipe ends.
            unsafe {
                libc::close(ready_r);
                libc::close(done_w);
            }
            // Unshare user + mount namespaces.
            if unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) } != 0 {
                unsafe { libc::_exit(1) };
            }
            // Send our PID to the parent so it can write uid/gid maps.
            let my_pid: u32 = unsafe { libc::getpid() } as u32;
            unsafe {
                libc::write(
                    ready_w,
                    my_pid.to_ne_bytes().as_ptr() as *const libc::c_void,
                    4,
                );
                libc::close(ready_w);
            }
            // Block until parent has written the maps.
            let mut buf = [0u8; 1];
            unsafe {
                libc::read(done_r, buf.as_mut_ptr() as *mut libc::c_void, 1);
                libc::close(done_r);
            }
            // Mount overlay with userxattr.
            let opts = format!(
                "lowerdir={},upperdir={},workdir={},userxattr,metacopy=off",
                lower.display(),
                upper.display(),
                work.display()
            );
            let opts_c = match std::ffi::CString::new(opts) {
                Ok(c) => c,
                Err(_) => unsafe { libc::_exit(1) },
            };
            let merged_c = match std::ffi::CString::new(merged.as_os_str().as_encoded_bytes()) {
                Ok(c) => c,
                Err(_) => unsafe { libc::_exit(1) },
            };
            let ov_type = c"overlay";
            let ret = unsafe {
                libc::mount(
                    ov_type.as_ptr(),
                    merged_c.as_ptr(),
                    ov_type.as_ptr(),
                    0,
                    opts_c.as_ptr() as *const libc::c_void,
                )
            };
            // Mount succeeded → native overlay+userxattr is supported.
            unsafe { libc::_exit(if ret == 0 { 0 } else { 1 }) };
        }

        // Parent: close unused pipe ends.
        unsafe {
            libc::close(ready_w);
            libc::close(done_r);
        }
        // Read the child's PID.
        let mut pid_bytes = [0u8; 4];
        let n = unsafe { libc::read(ready_r, pid_bytes.as_mut_ptr() as *mut libc::c_void, 4) };
        unsafe { libc::close(ready_r) };
        if n != 4 {
            let _ = unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
            return false;
        }
        let child_pid = u32::from_ne_bytes(pid_bytes);

        // Write uid/gid maps from the parent namespace — only the parent
        // namespace process can write uid_map for a child's new user namespace.
        let _ = std::fs::write(format!("/proc/{}/setgroups", child_pid), "deny\n");
        let _ = std::fs::write(
            format!("/proc/{}/uid_map", child_pid),
            format!("0 {} 1\n", host_uid),
        );
        let _ = std::fs::write(
            format!("/proc/{}/gid_map", child_pid),
            format!("0 {} 1\n", host_gid),
        );

        // Signal child to proceed.
        unsafe {
            libc::write(done_w, [1u8].as_ptr() as *const libc::c_void, 1);
            libc::close(done_w);
        }

        // Wait for child and check exit code.
        let mut status: libc::c_int = 0;
        let ret = unsafe { libc::waitpid(pid, &mut status, 0) };
        if ret < 0 {
            return false;
        }
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0
    })
}

/// Check whether `fuse-overlayfs` is available on PATH.
fn is_fuse_overlayfs_available() -> bool {
    std::process::Command::new("fuse-overlayfs")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok()
}

/// Check whether the running kernel has `overlay` filesystem support.
///
/// Reads `/proc/filesystems` for a line containing "overlay".  This is the
/// same check used by runc and containerd before attempting an overlay mount.
/// Returns `false` if the file cannot be read (treated conservatively as
/// "not supported").
///
/// Cached via `OnceLock` so the file is read at most once per process.
fn kernel_supports_overlayfs() -> bool {
    use std::sync::OnceLock;
    static RESULT: OnceLock<bool> = OnceLock::new();
    *RESULT.get_or_init(|| {
        let supported = std::fs::read_to_string("/proc/filesystems")
            .map(|s| {
                s.lines()
                    .any(|l| l.split_whitespace().any(|w| w == "overlay"))
            })
            .unwrap_or(false);
        if supported {
            log::debug!("overlay: kernel supports overlayfs (found in /proc/filesystems)");
        } else {
            log::warn!(
                "overlay: kernel does not support overlayfs (not in /proc/filesystems); \
                 CONFIG_OVERLAY_FS may not be compiled in — container image runs will fail"
            );
        }
        supported
    })
}

/// Spawn a `fuse-overlayfs` subprocess to mount an overlay filesystem.
///
/// `rootless`: when true, squash all lower-layer uid/gid ownership to the
/// current host uid/gid.  Required for rootless containers where a user
/// namespace maps the host uid to container uid 0 — without squashing,
/// root-owned lower-layer files appear as "other" to the FUSE process and
/// writes fail EPERM.  When false (root mode), no squashing is applied so
/// files retain their real ownership inside the container.
///
/// Returns the child process handle. The caller must unmount (via `fusermount3 -u`)
/// and reap this child after the container exits.
fn spawn_fuse_overlayfs(
    lower: &str,
    upper: &std::path::Path,
    work: &std::path::Path,
    merged: &std::path::Path,
    rootless: bool,
) -> io::Result<std::process::Child> {
    let opts = if rootless {
        // squash_to_uid=0,squash_to_gid=0: fuse-overlayfs runs inside a user namespace
        // where it is uid=0 (mapped from HOST_UID).  With uid=0, it has CAP_DAC_OVERRIDE
        // on upper-layer files owned by mapped uids — this is what allows setxattr to
        // succeed on mode=0 staging directories created by dpkg (issue #195).
        //
        // The FUSE mount is created in fuse-overlayfs's own private mount namespace
        // (not the host namespace).  The container accesses it via an fd opened through
        // /proc/<fuse-pid>/root/<merged> and uses fchdir+chroot to root itself there.
        format!(
            "lowerdir={},upperdir={},workdir={},squash_to_uid=0,squash_to_gid=0,allow_other",
            lower,
            upper.display(),
            work.display(),
        )
    } else {
        // Root mode: preserve real file ownership; root can read/write everything.
        format!(
            "lowerdir={},upperdir={},workdir={},allow_other",
            lower,
            upper.display(),
            work.display(),
        )
    };

    let mut cmd = std::process::Command::new("fuse-overlayfs");
    // -f (foreground): prevents daemonization so the spawned pid stays valid.
    // Required for the rootless case where the parent opens /proc/<pid>/root to
    // reach into the FUSE namespace.  Root mode doesn't use /proc/<pid>/root but
    // -f is harmless there too (we reap the child explicitly after unmount).
    cmd.args(["-f", "-o", &opts])
        .arg(merged)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());

    if rootless {
        let host_uid = unsafe { libc::getuid() };
        let host_gid = unsafe { libc::getgid() };
        // Enter a new user+mount namespace so fuse-overlayfs:
        //   - is uid=0 (via HOST_UID → 0 mapping) with CAP_DAC_OVERRIDE
        //   - can call mount() in its own mount namespace (which it owns)
        // The FUSE mount lands in this private mount namespace; the container
        // accesses it via /proc/<fuse-pid>/root/<merged>.
        //
        // PR_SET_DUMPABLE=1 is required after writing uid_map: entering a user
        // namespace makes the process non-dumpable, which prevents the parent from
        // accessing /proc/<pid>/root to reach into the FUSE mount namespace.
        unsafe {
            cmd.pre_exec(move || {
                if libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) != 0 {
                    return Err(io::Error::last_os_error());
                }
                // A process may write its own uid_map when the mapped host uid
                // equals its current uid — no parent synchronisation needed.
                write_proc_file(b"/proc/self/setgroups\0", b"deny")?;
                write_uid_gid_map(b"/proc/self/uid_map\0", host_uid)?;
                write_uid_gid_map(b"/proc/self/gid_map\0", host_gid)?;
                // Restore dumpable so the parent can access /proc/<pid>/root.
                libc::prctl(libc::PR_SET_DUMPABLE, 1, 0, 0, 0);
                Ok(())
            });
        }
    }

    cmd.spawn()
}

/// Write `deny` or similar short strings to /proc/self/setgroups etc. from a
/// pre_exec hook.  Uses only stack-allocated buffers — no heap allocation.
fn write_proc_file(path: &[u8], content: &[u8]) -> io::Result<()> {
    unsafe {
        let fd = libc::open(path.as_ptr() as *const libc::c_char, libc::O_WRONLY, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let r = libc::write(fd, content.as_ptr() as *const libc::c_void, content.len());
        libc::close(fd);
        if r < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Write `"0 <id> 1\n"` to a uid_map or gid_map file using only stack buffers.
fn write_uid_gid_map(path: &[u8], host_id: u32) -> io::Result<()> {
    // Format "0 <host_id> 1\n" into a stack buffer (max 32 chars is plenty).
    let mut buf = [0u8; 32];
    let s = format!("0 {} 1\n", host_id);
    let bytes = s.as_bytes();
    buf[..bytes.len()].copy_from_slice(bytes);
    write_proc_file(path, &buf[..bytes.len()])
}

/// Path to the host CA certificate bundle, bind-mounted into pasta containers for TLS verification.
const HOST_CA_CERT: &str = "/etc/ssl/certs/ca-certificates.crt";

/// Read the host's real (non-stub) upstream DNS servers for injection into pasta containers.
///
/// The host's `/etc/resolv.conf` often points to a loopback stub (e.g., systemd-resolved
/// at 127.0.0.53) which is unreachable from a container with its own network namespace.
/// We prefer `/run/systemd/resolve/resolv.conf`, which lists actual upstream servers.
/// Loopback addresses (127.x, ::1) are always filtered out.
pub(crate) fn host_upstream_dns() -> Vec<String> {
    // Candidate resolv.conf files, in preference order.
    let candidates = ["/run/systemd/resolve/resolv.conf", "/etc/resolv.conf"];
    for path in &candidates {
        if let Ok(text) = std::fs::read_to_string(path) {
            let servers: Vec<String> = text
                .lines()
                .filter_map(|line| {
                    let line = line.trim();
                    let addr = line.strip_prefix("nameserver")?.trim();
                    // Skip loopback addresses — not reachable from the container netns.
                    if addr.starts_with("127.") || addr == "::1" {
                        return None;
                    }
                    Some(addr.to_owned())
                })
                .collect();
            if !servers.is_empty() {
                return servers;
            }
        }
    }
    // Ultimate fallback: well-known public DNS.
    vec!["1.1.1.1".to_owned(), "8.8.8.8".to_owned()]
}

/// Resolve a container's bridge IP by name.
///
/// Searches CLI state (`/run/pelagos/containers/{name}/state.json`) and OCI state
/// (`/run/pelagos/{name}/state.json`). Returns the bridge IP string if the container
/// is running and has bridge networking, or an error otherwise.
pub fn resolve_container_ip(name: &str) -> io::Result<String> {
    // Try CLI state first.
    let cli_path = crate::paths::containers_dir().join(name).join("state.json");
    if let Ok(data) = std::fs::read_to_string(&cli_path) {
        // Parse just the fields we need with serde_json::Value to avoid
        // coupling to the CLI crate's ContainerState type.
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&data) {
            if let Some(ip) = v.get("bridge_ip").and_then(|v| v.as_str()) {
                if !ip.is_empty() {
                    // Check liveness
                    if let Some(pid) = v.get("pid").and_then(|v| v.as_i64()) {
                        if pid > 0 && unsafe { libc::kill(pid as i32, 0) } == 0 {
                            return Ok(ip.to_string());
                        }
                    }
                    return Err(io::Error::other(format!(
                        "linked container '{}' is not running",
                        name
                    )));
                }
            }
            return Err(io::Error::other(format!(
                "linked container '{}' has no bridge IP (is it using bridge networking?)",
                name
            )));
        }
    }

    // Try OCI state.
    let oci_path = crate::paths::oci_state_dir(name).join("state.json");
    if let Ok(data) = std::fs::read_to_string(&oci_path) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&data) {
            if let Some(ip) = v.get("bridge_ip").and_then(|v| v.as_str()) {
                if !ip.is_empty() {
                    if let Some(pid) = v.get("pid").and_then(|v| v.as_i64()) {
                        if pid > 0 && unsafe { libc::kill(pid as i32, 0) } == 0 {
                            return Ok(ip.to_string());
                        }
                    }
                    return Err(io::Error::other(format!(
                        "linked container '{}' is not running",
                        name
                    )));
                }
            }
            return Err(io::Error::other(format!(
                "linked container '{}' has no bridge IP (is it using bridge networking?)",
                name
            )));
        }
    }

    Err(io::Error::other(format!(
        "container '{}' not found (searched CLI and OCI state)",
        name
    )))
}

/// Resolve a container's IP on a network shared with this container.
///
/// Reads the target container's `state.json`, checks the `network_ips` map
/// for any network in `my_networks`. Returns the first match.
pub fn resolve_container_ip_on_shared_network(
    name: &str,
    my_networks: &[String],
) -> io::Result<String> {
    let cli_path = crate::paths::containers_dir().join(name).join("state.json");
    if let Ok(data) = std::fs::read_to_string(&cli_path) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&data) {
            // Check liveness first.
            if let Some(pid) = v.get("pid").and_then(|v| v.as_i64()) {
                if pid <= 0 || unsafe { libc::kill(pid as i32, 0) } != 0 {
                    return Err(io::Error::other(format!(
                        "linked container '{}' is not running",
                        name
                    )));
                }
            }
            // Check network_ips map for a shared network.
            if let Some(ips) = v.get("network_ips").and_then(|v| v.as_object()) {
                for net_name in my_networks {
                    if let Some(ip) = ips.get(net_name).and_then(|v| v.as_str()) {
                        return Ok(ip.to_string());
                    }
                }
            }
        }
    }
    Err(io::Error::other(format!(
        "container '{}' has no IP on a shared network",
        name
    )))
}

bitflags! {
    /// Linux namespace types that can be unshared.
    ///
    /// Use bitwise OR to combine multiple namespaces:
    /// ```ignore
    /// let ns = Namespace::UTS | Namespace::PID | Namespace::MOUNT;
    /// ```
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Namespace: u32 {
        /// Mount namespace - isolate filesystem mount points
        const MOUNT  = 0b0000_0001;
        /// UTS namespace - isolate hostname and domain name
        const UTS    = 0b0000_0010;
        /// IPC namespace - isolate System V IPC and POSIX message queues
        const IPC    = 0b0000_0100;
        /// User namespace - isolate user and group IDs
        const USER   = 0b0000_1000;
        /// PID namespace - isolate process ID number space
        const PID    = 0b0001_0000;
        /// Network namespace - isolate network devices, stacks, ports, etc.
        const NET    = 0b0010_0000;
        /// Cgroup namespace - isolate cgroup hierarchy
        const CGROUP = 0b0100_0000;
    }
}

bitflags! {
    /// Linux capabilities that can be retained or dropped.
    ///
    /// By default, processes run with many capabilities. For security,
    /// you can drop capabilities and only keep the ones you need.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// // Keep only network and chown capabilities
    /// let caps = Capability::NET_BIND_SERVICE | Capability::CHOWN;
    /// cmd.with_capabilities(caps);
    /// ```
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Capability: u64 {
        // Bit positions match the Linux capability numbers exactly.
        // See linux/capability.h; the u64 bitmask is split lo/hi for capset(2).
        const CHOWN              = 1 <<  0; // CAP_CHOWN
        const DAC_OVERRIDE       = 1 <<  1; // CAP_DAC_OVERRIDE
        const DAC_READ_SEARCH    = 1 <<  2; // CAP_DAC_READ_SEARCH
        const FOWNER             = 1 <<  3; // CAP_FOWNER
        const FSETID             = 1 <<  4; // CAP_FSETID
        const KILL               = 1 <<  5; // CAP_KILL
        const SETGID             = 1 <<  6; // CAP_SETGID
        const SETUID             = 1 <<  7; // CAP_SETUID
        const SETPCAP            = 1 <<  8; // CAP_SETPCAP
        const LINUX_IMMUTABLE    = 1 <<  9; // CAP_LINUX_IMMUTABLE
        const NET_BIND_SERVICE   = 1 << 10; // CAP_NET_BIND_SERVICE
        const NET_BROADCAST      = 1 << 11; // CAP_NET_BROADCAST
        const NET_ADMIN          = 1 << 12; // CAP_NET_ADMIN
        const NET_RAW            = 1 << 13; // CAP_NET_RAW
        const IPC_LOCK           = 1 << 14; // CAP_IPC_LOCK
        const IPC_OWNER          = 1 << 15; // CAP_IPC_OWNER
        const SYS_MODULE         = 1 << 16; // CAP_SYS_MODULE
        const SYS_RAWIO          = 1 << 17; // CAP_SYS_RAWIO
        const SYS_CHROOT         = 1 << 18; // CAP_SYS_CHROOT
        const SYS_PTRACE         = 1 << 19; // CAP_SYS_PTRACE
        const SYS_PACCT          = 1 << 20; // CAP_SYS_PACCT
        const SYS_ADMIN          = 1 << 21; // CAP_SYS_ADMIN
        const SYS_BOOT           = 1 << 22; // CAP_SYS_BOOT
        const SYS_NICE           = 1 << 23; // CAP_SYS_NICE
        const SYS_RESOURCE       = 1 << 24; // CAP_SYS_RESOURCE
        const SYS_TIME           = 1 << 25; // CAP_SYS_TIME
        const SYS_TTY_CONFIG     = 1 << 26; // CAP_SYS_TTY_CONFIG
        const MKNOD              = 1 << 27; // CAP_MKNOD
        const LEASE              = 1 << 28; // CAP_LEASE
        const AUDIT_WRITE        = 1 << 29; // CAP_AUDIT_WRITE
        const AUDIT_CONTROL      = 1 << 30; // CAP_AUDIT_CONTROL
        const SETFCAP            = 1 << 31; // CAP_SETFCAP
        const MAC_OVERRIDE       = 1 << 32; // CAP_MAC_OVERRIDE
        const MAC_ADMIN          = 1 << 33; // CAP_MAC_ADMIN
        const SYSLOG             = 1 << 34; // CAP_SYSLOG
        const WAKE_ALARM         = 1 << 35; // CAP_WAKE_ALARM
        const BLOCK_SUSPEND      = 1 << 36; // CAP_BLOCK_SUSPEND
        const AUDIT_READ         = 1 << 37; // CAP_AUDIT_READ
        const PERFMON            = 1 << 38; // CAP_PERFMON
        const BPF                = 1 << 39; // CAP_BPF
        const CHECKPOINT_RESTORE = 1 << 40; // CAP_CHECKPOINT_RESTORE
    }
}

impl Capability {
    /// Default capability set for container runtimes — matches Podman's defaults.
    ///
    /// This is a safe, functional baseline: enough for images that manage users
    /// and file ownership at startup (postgres, nginx, etc.) while omitting
    /// the highest-risk caps (NET_RAW, MKNOD, AUDIT_WRITE).
    ///
    /// Use `drop_all_capabilities()` when you know a service needs nothing,
    /// or `with_capabilities(Capability::DEFAULT_CAPS - dropped + added)` for
    /// fine-grained control.
    pub const DEFAULT_CAPS: Capability = Capability::from_bits_retain(
        // The OCI/Docker default capability set (14 caps). Non-privileged
        // containers get exactly these — notably NOT NET_ADMIN/SYS_ADMIN/etc.
        Capability::CHOWN.bits()
            | Capability::DAC_OVERRIDE.bits()
            | Capability::FOWNER.bits()
            | Capability::FSETID.bits()
            | Capability::KILL.bits()
            | Capability::NET_BIND_SERVICE.bits()
            | Capability::NET_RAW.bits()
            | Capability::MKNOD.bits()
            | Capability::AUDIT_WRITE.bits()
            | Capability::SETFCAP.bits()
            | Capability::SETGID.bits()
            | Capability::SETPCAP.bits()
            | Capability::SETUID.bits()
            | Capability::SYS_CHROOT.bits(),
    );
}

impl Namespace {
    /// Convert namespace flags to nix CloneFlags
    fn to_clone_flags(self) -> CloneFlags {
        let mut flags = CloneFlags::empty();

        if self.contains(Namespace::MOUNT) {
            flags |= CloneFlags::CLONE_NEWNS;
        }
        if self.contains(Namespace::UTS) {
            flags |= CloneFlags::CLONE_NEWUTS;
        }
        if self.contains(Namespace::IPC) {
            flags |= CloneFlags::CLONE_NEWIPC;
        }
        if self.contains(Namespace::USER) {
            flags |= CloneFlags::CLONE_NEWUSER;
        }
        if self.contains(Namespace::PID) {
            flags |= CloneFlags::CLONE_NEWPID;
        }
        if self.contains(Namespace::NET) {
            flags |= CloneFlags::CLONE_NEWNET;
        }
        if self.contains(Namespace::CGROUP) {
            flags |= CloneFlags::CLONE_NEWCGROUP;
        }

        flags
    }
}

/// Standard I/O configuration for spawned processes.
///
/// Configures how stdin, stdout, and stderr should be handled for the child process.
/// This is a simplified version of [`std::process::Stdio`] for container use.
///
/// # Examples
///
/// ```no_run
/// use pelagos::container::{Command, Stdio};
///
/// let child = Command::new("/bin/cat")
///     .stdin(Stdio::Inherit)   // Read from parent's stdin
///     .stdout(Stdio::Inherit)  // Write to parent's stdout
///     .stderr(Stdio::Null)     // Discard error output
///     .spawn()?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stdio {
    /// Inherit stdio from parent process
    ///
    /// The child process will use the same stdin/stdout/stderr as the parent.
    Inherit,

    /// Redirect to /dev/null
    ///
    /// The stream will be discarded (for output) or return EOF (for input).
    Null,

    /// Create a pipe (not yet fully implemented)
    ///
    /// Creates a pipe between parent and child. The parent can read/write
    /// through the pipe to communicate with the child.
    Piped,

    /// Use an already-open file descriptor as the stream.
    ///
    /// Ownership of the fd is transferred to the spawned process (the
    /// underlying `std::process::Command` dup2's it onto the target stdio slot
    /// and closes the original after spawn). Used to wire a container's stdin to
    /// a persistent FIFO so a CRI `attach` can deliver input to the running
    /// process after launch.
    Fd(std::os::unix::io::RawFd),
}

impl From<Stdio> for process::Stdio {
    fn from(stdio: Stdio) -> Self {
        use std::os::unix::io::FromRawFd;
        match stdio {
            Stdio::Inherit => process::Stdio::inherit(),
            Stdio::Null => process::Stdio::null(),
            Stdio::Piped => process::Stdio::piped(),
            // Safety: the caller guarantees `fd` is a valid, owned descriptor it
            // no longer uses; `Stdio` takes ownership and closes it after spawn.
            Stdio::Fd(fd) => unsafe { process::Stdio::from_raw_fd(fd) },
        }
    }
}

/// A single OCI-config mount entry, preserving the original order from config.json.
///
/// Used by the OCI bundle handler to apply all mounts in one unified pre-chroot
/// loop so that `/proc/mountinfo` order matches OCI config order (required by
/// runtimetest's `validatePosixMounts`).
#[derive(Debug, Clone)]
pub enum OciMountEntry {
    Kernel(KernelMount),
    Tmpfs(TmpfsMount),
    Bind(BindMount),
}

/// Mount propagation mode for a bind mount (#341), mirroring the CRI
/// `MountPropagation` enum / the OCI `rprivate`/`rslave`/`rshared` options.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MountPropagation {
    /// `rprivate` — no propagation in either direction (the default, full isolation).
    #[default]
    Private,
    /// `rslave` — mounts created on the host under the source propagate INTO the
    /// container, but not vice versa (CRI `PROPAGATION_HOST_TO_CONTAINER`).
    HostToContainer,
    /// `rshared` — mounts propagate BOTH ways (CRI `PROPAGATION_BIDIRECTIONAL`).
    /// Required by CSI drivers to publish volumes into pods; lets the container
    /// create mounts visible on the host, so the source must be a shared mount.
    Bidirectional,
}

/// A bind mount that maps a host directory into the container.
#[derive(Debug, Clone)]
pub struct BindMount {
    /// Absolute path on the host to mount from.
    pub source: PathBuf,
    /// Absolute path inside the container where it will be mounted (e.g. `/data`).
    pub target: PathBuf,
    /// If true, the bind mount is read-only inside the container.
    pub readonly: bool,
    /// If true (and `readonly`), the read-only attribute is applied RECURSIVELY
    /// to every submount via `mount_setattr(AT_RECURSIVE)` — the CRI
    /// `recursive_read_only` semantics. When false, `readonly` is non-recursive
    /// (top mount only; submounts stay writable, see #356). Defaults to false.
    pub recursive_readonly: bool,
    /// Mount propagation mode (#341). Defaults to `Private`.
    pub propagation: MountPropagation,
}

/// Apply `MOUNT_ATTR_RDONLY` recursively (`AT_RECURSIVE`) to the mount at
/// `target` via `mount_setattr(2)` — the CRI `recursive_read_only` semantics
/// (#356 follow-up). Returns true on success; false (so the caller can fall back
/// to a non-recursive remount) on `ENOSYS`/older kernels (mount_setattr needs
/// kernel ≥ 5.12). Allocation-free, safe to call from the pre-exec hook.
fn mount_setattr_rdonly_recursive(target: &std::ffi::CStr) -> bool {
    #[repr(C)]
    struct MountAttr {
        attr_set: u64,
        attr_clr: u64,
        propagation: u64,
        userns_fd: u64,
    }
    const MOUNT_ATTR_RDONLY: u64 = 0x0000_0001;
    const AT_RECURSIVE: libc::c_uint = 0x8000;
    // __NR_mount_setattr is 442 on both x86_64 and aarch64.
    const SYS_MOUNT_SETATTR: libc::c_long = 442;
    let attr = MountAttr {
        attr_set: MOUNT_ATTR_RDONLY,
        attr_clr: 0,
        propagation: 0,
        userns_fd: 0,
    };
    let rc = unsafe {
        libc::syscall(
            SYS_MOUNT_SETATTR,
            libc::AT_FDCWD,
            target.as_ptr(),
            AT_RECURSIVE,
            &attr as *const MountAttr,
            std::mem::size_of::<MountAttr>(),
        )
    };
    rc == 0
}

/// Clear the `MS_RDONLY` flag on a bind-mounted path so that a writable host
/// directory bound into the container is actually writable inside it (#484).
///
/// A bind mount inherits the per-mount flags of the *source mount*, including
/// `MS_RDONLY` if the source was mounted (or propagated) read-only.  The old
/// `MS_REMOUNT|MS_BIND` call without additional flags can fail with `EINVAL` if
/// the source mount has flags like `MS_NOSUID`/`MS_NODEV` that must be preserved
/// — the kernel requires a bind-remount to specify ALL current flags or it rejects
/// the call.  This function:
///   1. Tries `mount_setattr(2)` with `attr_clr=MOUNT_ATTR_RDONLY` and
///      `AT_RECURSIVE` (Linux ≥ 5.12) — the modern, flag-preserving API that
///      clears RDONLY on the top-level bind AND any nested mounts (e.g. a tmpfs
///      a previous Cilium run left at /run/cilium/envoy/sockets).
///   2. Falls back to a legacy `MS_REMOUNT|MS_BIND` with the current per-mount flags
///      read from `/proc/self/mountinfo`, so only `MS_RDONLY` is removed and all
///      other flags are preserved (non-recursive; covers the common single-mount case).
///
/// Returns `true` if the mount is now writable (or was already writable), `false`
/// if both attempts fail.
fn clear_mount_rdonly(target: &std::ffi::CStr, target_path: &std::path::Path) -> bool {
    #[repr(C)]
    struct MountAttr {
        attr_set: u64,
        attr_clr: u64,
        propagation: u64,
        userns_fd: u64,
    }
    const MOUNT_ATTR_RDONLY: u64 = 0x0000_0001;
    const AT_RECURSIVE: libc::c_uint = 0x8000;
    const SYS_MOUNT_SETATTR: libc::c_long = 442;

    log::debug!(
        "container: clear_mount_rdonly: target={} flags_before={}",
        target_path.display(),
        read_mountinfo_flags(target_path)
    );

    // Attempt 1: mount_setattr(AT_RECURSIVE | attr_clr=RDONLY) — preserves all
    // other flags and recursively clears RDONLY on nested mounts (#484: a prior
    // Cilium run may leave a read-only tmpfs at the same path on the host).
    let attr = MountAttr {
        attr_set: 0,
        attr_clr: MOUNT_ATTR_RDONLY,
        propagation: 0,
        userns_fd: 0,
    };
    let rc = unsafe {
        libc::syscall(
            SYS_MOUNT_SETATTR,
            libc::AT_FDCWD,
            target.as_ptr(),
            AT_RECURSIVE,
            &attr as *const MountAttr,
            std::mem::size_of::<MountAttr>(),
        )
    };
    if rc == 0 {
        log::debug!(
            "container: clear_mount_rdonly: mount_setattr(AT_RECURSIVE) succeeded for {}",
            target_path.display()
        );
        return true;
    }
    let setattr_errno = unsafe { *libc::__errno_location() };

    // Attempt 2: legacy MS_REMOUNT|MS_BIND with full current flags minus RDONLY.
    // Read the current mount flags from /proc/self/mountinfo so we can pass all
    // of them to the remount, preventing the kernel from rejecting the call with
    // EINVAL due to "changed" flags we didn't intend to clear.
    let current_flags = read_mountinfo_flags(target_path);
    let remount_flags =
        (current_flags & !libc::MS_RDONLY as libc::c_ulong) | libc::MS_REMOUNT | libc::MS_BIND;
    let ret = unsafe {
        libc::mount(
            std::ptr::null(),
            target.as_ptr(),
            std::ptr::null(),
            remount_flags,
            std::ptr::null(),
        )
    };
    if ret == 0 {
        return true;
    }
    let remount_errno = unsafe { *libc::__errno_location() };
    log::warn!(
        "container: could not clear MS_RDONLY on writable bind mount {}: \
         mount_setattr(AT_RECURSIVE) errno={}, remount errno={}; \
         bind may be read-only inside container",
        target_path.display(),
        setattr_errno,
        remount_errno,
    );
    false
}

/// Parse `/proc/self/mountinfo` and return the per-mount flags for the mount
/// whose mountpoint matches `target`.  Returns `0` if the path is not found or
/// the file cannot be read — the caller should still attempt the remount with
/// `MS_REMOUNT|MS_BIND` alone.
fn read_mountinfo_flags(target: &std::path::Path) -> libc::c_ulong {
    let Ok(content) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return 0;
    };
    let target_str = target.to_string_lossy();
    for line in content.lines() {
        // Format: mountid parentid major:minor root mountpoint mount-options ...
        let mut it = line.splitn(7, ' ');
        let _mountid = it.next();
        let _parentid = it.next();
        let _devno = it.next();
        let _root = it.next();
        let mountpoint = it.next().unwrap_or("");
        let opts = it.next().unwrap_or("");
        if mountpoint != target_str {
            continue;
        }
        let mut flags: libc::c_ulong = 0;
        for opt in opts.split(',') {
            match opt {
                "ro" => flags |= libc::MS_RDONLY,
                "nosuid" => flags |= libc::MS_NOSUID,
                "nodev" => flags |= libc::MS_NODEV,
                "noexec" => flags |= libc::MS_NOEXEC,
                "sync" => flags |= libc::MS_SYNCHRONOUS,
                "dirsync" => flags |= libc::MS_DIRSYNC,
                "mandlock" => flags |= libc::MS_MANDLOCK,
                "noatime" => flags |= libc::MS_NOATIME,
                "nodiratime" => flags |= libc::MS_NODIRATIME,
                "relatime" => flags |= libc::MS_RELATIME,
                _ => {}
            }
        }
        return flags;
    }
    0
}

/// Log all mounts under `prefix` that appear read-only in `/proc/self/mountinfo`.
/// Called (at debug level) after establishing a writable bind mount so that any
/// nested RO sub-mounts are visible in the logs even when `clear_mount_rdonly`
/// returns `true` (mount_setattr succeeded but an inner mount is still blocked).
fn log_nested_ro_mounts(prefix: &std::path::Path) {
    let Ok(content) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return;
    };
    let prefix_str = prefix.to_string_lossy();
    for line in content.lines() {
        let mut it = line.splitn(7, ' ');
        let _mountid = it.next();
        let _parentid = it.next();
        let _devno = it.next();
        let _root = it.next();
        let mountpoint = it.next().unwrap_or("");
        let opts = it.next().unwrap_or("");
        if !mountpoint.starts_with(prefix_str.as_ref()) {
            continue;
        }
        if opts.split(',').any(|o| o == "ro") {
            log::warn!(
                "container: nested mount {} is still read-only after RDONLY clear \
                 (opts={}); writes to this path will fail with EROFS (#484)",
                mountpoint,
                opts
            );
        } else {
            log::debug!(
                "container: nested mount {} is writable (opts={})",
                mountpoint,
                opts
            );
        }
    }
}

/// Emit trace-level mountinfo lines for a given container target path.
/// Called after non-deferred bind mounts (and after deferred /sys re-binds)
/// so mount-table anomalies are visible when RUST_LOG includes pelagos=trace.
fn log_mountinfo_for_target(target: &std::path::Path) {
    if !log::log_enabled!(log::Level::Trace) {
        return;
    }
    let Ok(content) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return;
    };
    let target_str = target.to_string_lossy();
    let mut count = 0usize;
    for line in content.lines() {
        let mut it = line.splitn(7, ' ');
        let _mountid = it.next();
        let _parentid = it.next();
        let _devno = it.next();
        let _root = it.next();
        let mountpoint = it.next().unwrap_or("");
        if mountpoint == target_str.as_ref() || mountpoint.starts_with(&format!("{}/", target_str))
        {
            log::trace!("[mountinfo] {}", line);
            if mountpoint == target_str.as_ref() {
                count += 1;
            }
        }
    }
    if count > 1 {
        log::warn!(
            "container: {} mountinfo entries at {} — unexpected duplicate",
            count,
            target_str
        );
    }
}

/// Default propagation flags for the container's root mount when
/// `linux.rootfsPropagation` is not explicitly set (#341).
///
/// Normally `rprivate` (`MS_PRIVATE | MS_REC`) for full isolation. But if any
/// bind requests host→container (`rslave`) or bidirectional (`rshared`)
/// propagation we instead make `/` a NON-recursive slave: a recursive
/// private/slave would sever every bind source from its host peer group *before*
/// the bind mounts run, so host↔container propagation could never be
/// established. A non-recursive slave on `/` leaves the inherited submounts
/// (the bind sources) in their peer groups, which is exactly what lets a
/// propagated bind join the host's peer group; each bind then gets its own
/// explicit propagation applied after it is established.
///
/// Note: /sys-targeted non-private binds are applied post-pivot (after sysfs is
/// mounted) via the stash mechanism in #492b; `MS_SLAVE` is still the right
/// choice because the initial root propagation must be set before any bind runs.
fn default_rootfs_propagation(bind_mounts: &[BindMount]) -> libc::c_ulong {
    let needs_propagation = bind_mounts
        .iter()
        .any(|b| b.propagation != MountPropagation::Private);
    if needs_propagation {
        libc::MS_REC | libc::MS_SLAVE
    } else {
        libc::MS_REC | libc::MS_PRIVATE
    }
}

/// Resolve a mount destination path within the container rootfs, following any
/// symlinks encountered along the way — the same handling containerd and CRI-O
/// apply when realizing mounts.
///
/// Mainstream base images (Alpine, Debian, Ubuntu) ship `/var/run` as a symlink
/// to `/run`.  A naive `root.join("var/run/secrets/...")` would land the bind
/// mount inside (or on top of) the symlink rather than at the real path the
/// container process resolves to (`/run/secrets/...`), silently dropping the
/// mount — most visibly the projected Kubernetes ServiceAccount token, which
/// breaks `rest.InClusterConfig()` (see issue #334).
///
/// Resolution rules, confined to `root` so a symlink can never escape the rootfs:
/// - absolute symlink targets are reinterpreted relative to `root`;
/// - `..` is clamped at `root`;
/// - resolution stops at the first component that does not yet exist, so a
///   not-yet-created leaf directory is returned unresolved for the caller to
///   `mkdir` (its already-existing symlinked parents are still resolved);
/// - a finite link budget guards against symlink loops.
fn resolve_mount_target_in_root(root: &std::path::Path, target: &std::path::Path) -> PathBuf {
    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::path::Component;

    let to_queue = |p: &std::path::Path| -> Vec<OsString> {
        p.components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(s.to_os_string()),
                Component::ParentDir => Some(OsString::from("..")),
                // RootDir / CurDir / Prefix carry no path segment to resolve.
                _ => None,
            })
            .collect()
    };

    let mut pending: VecDeque<OsString> = to_queue(target).into();
    let mut resolved = PathBuf::new(); // relative to `root`
    let mut link_budget = 40u32;

    while let Some(comp) = pending.pop_front() {
        if comp == ".." {
            resolved.pop();
            continue;
        }
        let candidate = resolved.join(&comp);
        match std::fs::read_link(root.join(&candidate)) {
            Ok(link) if link_budget > 0 => {
                link_budget -= 1;
                // An absolute target restarts from the rootfs; a relative one is
                // resolved against the symlink's parent (`resolved`, since we
                // have not appended `comp`).
                if link.is_absolute() {
                    resolved = PathBuf::new();
                }
                for seg in to_queue(&link).into_iter().rev() {
                    pending.push_front(seg);
                }
            }
            // Not a symlink, does not exist, or budget exhausted: accept it.
            _ => resolved = candidate,
        }
    }

    root.join(resolved)
}

/// Like [`resolve_mount_target_in_root`], but checks a *stack* of layer
/// roots (topmost first, matching overlayfs `lowerdir=A:B:C` priority —
/// `A` wins) instead of a single root. Needed because a path component can
/// be a symlink that only exists in a lower-priority (or even the very
/// bottom) layer — checking only the topmost layer silently treats it as a
/// literal directory name instead of following the redirect (#522: this
/// caused `/lib` — a symlink to `usr/lib` present only in the base OS
/// layer of a 5-layer image — to be mis-resolved as a literal path, and a
/// real directory created there in the overlay upperdir then shadowed the
/// symlink entirely, making `/lib` vanish from the merged view and
/// breaking the dynamic linker).
fn resolve_mount_target_in_layers(roots: &[&std::path::Path], target: &std::path::Path) -> PathBuf {
    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::path::Component;

    let Some(&primary_root) = roots.first() else {
        return target.to_path_buf();
    };

    let to_queue = |p: &std::path::Path| -> Vec<OsString> {
        p.components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(s.to_os_string()),
                Component::ParentDir => Some(OsString::from("..")),
                _ => None,
            })
            .collect()
    };

    let mut pending: VecDeque<OsString> = to_queue(target).into();
    let mut resolved = PathBuf::new();
    let mut link_budget = 40u32;

    while let Some(comp) = pending.pop_front() {
        if comp == ".." {
            resolved.pop();
            continue;
        }
        let candidate = resolved.join(&comp);
        // Check each layer, topmost first, for an entry at this path — the
        // first layer that has ANYTHING there (symlink or not) wins,
        // matching overlayfs's own top-layer-priority merge semantics.
        let mut link_target: Option<PathBuf> = None;
        for root in roots {
            match std::fs::symlink_metadata(root.join(&candidate)) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    if let Ok(link) = std::fs::read_link(root.join(&candidate)) {
                        link_target = Some(link);
                    }
                    break;
                }
                Ok(_) => break, // real entry (file/dir) at this layer — not a symlink, stop searching
                Err(_) => continue, // not present in this layer, check the next
            }
        }
        if let (Some(link), true) = (link_target, link_budget > 0) {
            link_budget -= 1;
            if link.is_absolute() {
                resolved = PathBuf::new();
            }
            for seg in to_queue(&link).into_iter().rev() {
                pending.push_front(seg);
            }
        } else {
            resolved = candidate;
        }
    }

    primary_root.join(resolved)
}

/// A tmpfs mount inside the container.
#[derive(Debug, Clone)]
pub struct TmpfsMount {
    /// Absolute path inside the container where tmpfs is mounted (e.g. `/tmp`).
    pub target: PathBuf,
    /// Mount options passed to the kernel (e.g. `"size=100m,mode=1777"`).
    pub options: String,
}

/// A kernel filesystem mount (proc, sysfs, devpts, mqueue, cgroup, etc.).
///
/// Used by the OCI bundle handler to mount special filesystems that are specified
/// in `config.json` rather than being auto-detected by pelagos.
#[derive(Debug, Clone)]
pub struct KernelMount {
    /// Filesystem type passed to `mount(2)` (e.g. `"proc"`, `"sysfs"`, `"devpts"`).
    pub fs_type: String,
    /// Source argument passed to `mount(2)` (often same as `fs_type` or `"none"`).
    pub source: String,
    /// Absolute path inside the container where the fs is mounted.
    pub target: PathBuf,
    /// `MS_*` mount flags (e.g. `MS_NOSUID | MS_NOEXEC`).
    pub flags: libc::c_ulong,
    /// Optional data string (e.g. `"newinstance,ptmxmode=0666"` for devpts).
    pub data: String,
}

/// Overlay filesystem configuration — lower layer is `chroot_dir`; upper and work
/// are user-supplied. The merged mount point is managed by Pelagos.
#[derive(Debug, Clone)]
pub struct OverlayConfig {
    /// Writable layer — container writes land here; persists after container exit.
    pub upper_dir: PathBuf,
    /// Required by overlayfs; must be on the same filesystem as `upper_dir`.
    pub work_dir: PathBuf,
    /// Additional lower layers (top-first). When non-empty, these are used as the
    /// overlayfs `lowerdir=` stack instead of the single `chroot_dir`.
    pub lower_dirs: Vec<PathBuf>,
}

/// A named volume backed by a host directory under `/var/lib/pelagos/volumes/<name>/`.
///
/// Volumes provide persistent storage that survives container restarts.
///
/// # Examples
///
/// ```ignore
/// let vol = Volume::create("mydata")?;
/// Command::new("/bin/sh")
///     .with_volume(&vol, "/data")
///     .spawn()?;
/// ```
pub struct Volume {
    /// The volume name (used as directory name under `/var/lib/pelagos/volumes/`).
    pub name: String,
    /// Resolved absolute host path to the volume directory.
    pub path: PathBuf,
}

impl Volume {
    fn volumes_dir() -> PathBuf {
        crate::paths::volumes_dir()
    }

    /// Create a new named volume, creating the backing directory if needed.
    pub fn create(name: &str) -> io::Result<Self> {
        let path = Self::volumes_dir().join(name);
        std::fs::create_dir_all(&path)?;
        Ok(Self {
            name: name.to_string(),
            path,
        })
    }

    /// Open an existing named volume, returning an error if it does not exist.
    pub fn open(name: &str) -> io::Result<Self> {
        let path = Self::volumes_dir().join(name);
        if !path.exists() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("volume '{}' not found at {}", name, path.display()),
            ));
        }
        Ok(Self {
            name: name.to_string(),
            path,
        })
    }

    /// Delete a named volume and its contents.
    pub fn delete(name: &str) -> io::Result<()> {
        let path = Self::volumes_dir().join(name);
        std::fs::remove_dir_all(&path)
    }

    /// Returns the absolute host path of this volume.
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }
}

/// Builder for spawning processes in Linux namespaces.
///
/// Similar to [`std::process::Command`] but with support for Linux namespaces,
/// chroot, and container-specific operations. Uses a consuming builder pattern
/// where each method takes ownership and returns `Self`.
///
/// # Examples
///
/// ```no_run
/// use pelagos::container::{Command, Namespace, Stdio};
///
/// // Create and configure a containerized process
/// let child = Command::new("/bin/sh")
///     .args(["-c", "echo hello"])
///     .with_namespaces(Namespace::UTS | Namespace::PID)
///     .with_chroot("/path/to/rootfs")
///     .stdin(Stdio::Inherit)
///     .spawn()
///     .expect("Failed to spawn");
/// ```
///
/// # Method Chaining
///
/// All builder methods consume `self` and return `Self`, enabling fluent chaining:
///
/// ```no_run
/// # use pelagos::container::{Command, Namespace};
/// Command::new("/bin/ls")
///     .args(["-la"])
///     .with_namespaces(Namespace::MOUNT)
///     .spawn()?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct Command {
    inner: process::Command,
    namespaces: Namespace,
    chroot_dir: Option<PathBuf>,
    pre_exec: Option<Box<dyn Fn() -> io::Result<()> + Send + Sync>>,
    uid_maps: Vec<UidMap>,
    gid_maps: Vec<GidMap>,
    uid: Option<u32>,
    gid: Option<u32>,
    join_namespaces: Vec<(PathBuf, Namespace)>,
    /// Suppress the automatic `Namespace::USER` unshare in rootless mode.
    /// Used by `pelagos exec` which manages the user-namespace join itself
    /// inside the pre_exec callback (must happen before the mount-ns join).
    skip_rootless_user_ns: bool,
    // Mount configuration
    mount_proc: bool,
    mount_sys: bool,
    mount_dev: bool,
    mount_run: bool,
    // Security configuration
    capabilities: Option<Capability>, // None = keep all, Some = keep only these
    seccomp_profile: Option<SeccompProfile>, // None = no seccomp, Some = apply profile
    no_new_privileges: bool,          // Prevent privilege escalation via setuid
    readonly_rootfs: bool,            // Make rootfs read-only
    masked_paths: Vec<PathBuf>,       // Paths to mask with /dev/null
    readonly_paths: Vec<PathBuf>,     // Paths to remount read-only
    // Filesystem mounts
    bind_mounts: Vec<BindMount>,
    tmpfs_mounts: Vec<TmpfsMount>,
    kernel_mounts: Vec<KernelMount>,
    /// OCI-ordered mount list — when non-empty, replaces the per-type vectors for
    /// pre-chroot mounting so that /proc/mountinfo order matches OCI config order.
    oci_ordered_mounts: Vec<OciMountEntry>,
    // Resource limits
    rlimits: Vec<ResourceLimit>,
    // Cgroup-based resource management
    cgroup_config: Option<crate::cgroup::CgroupConfig>,
    // Network configuration
    network_config: Option<crate::network::NetworkConfig>,
    // Whether to enable NAT (MASQUERADE) for bridge-mode containers.
    nat: bool,
    // Port-forward rules: (host_port, container_port, proto). Requires Bridge + NAT.
    port_forwards: Vec<(u16, u16, crate::network::PortProto)>,
    // DNS servers to write into the container's /etc/resolv.conf.
    dns_servers: Vec<String>,
    // DNS search domains (search line in resolv.conf).
    dns_searches: Vec<String>,
    // DNS resolver options (options line in resolv.conf, e.g. "ndots:5").
    dns_options: Vec<String>,
    // Overlay filesystem (upper + work dirs; lower = chroot_dir).
    overlay: Option<OverlayConfig>,
    // Put the overlay scratch (upper/work/merged) on the RAM-backed runtime
    // tmpfs instead of the disk default. Fast + auto-freed but RAM-capped —
    // opt-in for small, short-lived containers. See paths::overlay_scratch_base.
    overlay_tmpfs: bool,
    // OCI sync: (ready_write_fd, listen_fd). Used by cmd_create to block the container
    // in pre_exec until "pelagos start" connects to exec.sock.
    oci_sync: Option<(i32, i32)>,
    // PTY slave fd for OCI terminal mode (process.terminal = true).
    // When set, pre_exec calls setsid()+dup2(slave,0/1/2)+TIOCSCTTY before exec.
    pty_slave: Option<i32>,
    // Container working directory (set after chroot; relative to new root).
    container_cwd: Option<PathBuf>,
    // Sysctl key=value pairs to write to /proc/sys/ in pre_exec.
    sysctl: Vec<(String, String)>,
    // Device nodes to create inside the container in pre_exec.
    devices: Vec<DeviceNode>,
    // Pre-compiled seccomp BPF program (takes priority over seccomp_profile).
    seccomp_program: Option<seccompiler::BpfProgram>,
    // Mount propagation flags applied to the rootfs mountpoint after pivot_root/chroot.
    // None → default (MS_PRIVATE|MS_REC). Some(flags) → apply those flags instead.
    rootfs_propagation: Option<libc::c_ulong>,
    // Hostname to set inside the container's UTS namespace.
    hostname: Option<String>,
    // Whether to use newuidmap/newgidmap helpers for multi-range UID/GID mapping.
    use_id_helpers: bool,
    // Container links: (container_name, alias) → resolved to /etc/hosts entries at spawn time.
    links: Vec<(String, String)>,
    // Additional bridge networks to attach (secondary interfaces: eth1, eth2, ...).
    additional_networks: Vec<String>,
    // Propagation-only remounts applied after all other mounts:
    // each entry is (target, MS_SHARED|MS_SLAVE|MS_PRIVATE|...).
    propagation_mounts: Vec<(PathBuf, libc::c_ulong)>,
    // Symlinks to create inside /dev when it is a fresh tmpfs.
    // Each entry is (link_path, target) — created via symlink(2) in pre_exec.
    dev_symlinks: Vec<(PathBuf, PathBuf)>,
    // Directories to run `ldconfig` against in pre_exec (CDI update-ldcache hook).
    ldconfig_folders: Vec<PathBuf>,
    // Ambient capability numbers (0–40) to raise via PR_CAP_AMBIENT_RAISE in pre_exec.
    ambient_cap_numbers: Vec<u8>,
    // OOM score adjustment to write to /proc/self/oom_score_adj in pre_exec.
    oom_score_adj: Option<i32>,
    // Supplementary group IDs (process.user.additionalGids in OCI spec).
    additional_gids: Vec<u32>,
    // Process umask (process.user.umask in OCI spec).
    umask: Option<u32>,
    // Landlock filesystem access rules applied in pre_exec before seccomp.
    landlock_rules: Vec<crate::landlock::LandlockRule>,
    // AppArmor profile name to apply at exec time via /proc/self/attr/apparmor/exec.
    // Silently skipped when AppArmor is not running.
    apparmor_profile: Option<String>,
    // SELinux process label to apply at exec time via /proc/self/attr/exec.
    // Silently skipped when SELinux is not running.
    selinux_label: Option<String>,
    // Syscall numbers to intercept with SECCOMP_RET_USER_NOTIF.
    user_notif_syscalls: Vec<i64>,
    // Handler invoked by the supervisor thread for each intercepted syscall.
    user_notif_handler: Option<std::sync::Arc<dyn crate::notif::SyscallHandler>>,
    // Wasm/WASI runtime configuration. When set (or auto-detected by magic bytes),
    // spawn() routes through crate::wasm::spawn_wasm() instead of the Linux fork path.
    wasi_config: Option<crate::wasm::WasiConfig>,
    // Cached stdio modes for forwarding to the Wasm runtime subprocess.
    stdio_in: Stdio,
    stdio_out: Stdio,
    stdio_err: Stdio,
    // Privileged mode: all capabilities, no seccomp, /sys mounted RW.
    privileged: bool,
}

/// Perform `pivot_root(new_root, new_root/<put_old_name>)` and detach the old root.
///
/// `pivot_root(2)` requires `new_root` to be a mountpoint.  Overlay merged dirs
/// already satisfy this.  Plain rootfs directories are self-bind-mounted first
/// (EINVAL from that bind indicates the dir is already a mountpoint — treated as
/// success).
///
/// `put_old_name` must be a unique directory name generated by the caller in the
/// parent process (before any fork/PID-namespace changes) so that it is unique
/// even when many parallel containers share the same rootfs directory.
///
/// # Safety
/// Must be called from a child process that has already called
/// `unshare(CLONE_NEWNS)` and made mounts private (`MS_PRIVATE|MS_REC`).
unsafe fn do_pivot_root(new_root: &std::path::Path, put_old_name: &str) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let new_root_c = CString::new(new_root.as_os_str().as_bytes()).unwrap();

    // pivot_root(2) requires new_root to be a mountpoint.  Overlay merged dirs
    // already are.  Plain directories need a bind-mount to themselves.
    let bind_rc = libc::mount(
        new_root_c.as_ptr(),
        new_root_c.as_ptr(),
        std::ptr::null(),
        libc::MS_BIND | libc::MS_REC,
        std::ptr::null(),
    );
    // EINVAL usually means it is already a mountpoint — ignore.
    if bind_rc != 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EINVAL) {
            return Err(pre_exec_err(
                &format!("bind-mount {} to itself", new_root.display()),
                e,
            ));
        }
    }

    // Create the put_old directory inside new_root to receive the old root.
    // The name was generated in the parent process and is unique per container.
    let put_old = new_root.join(put_old_name);
    std::fs::create_dir_all(&put_old)?;
    let put_old_c = CString::new(put_old.as_os_str().as_bytes()).unwrap();

    #[cfg(target_arch = "x86_64")]
    const SYS_PIVOT_ROOT: i64 = 155;
    #[cfg(target_arch = "aarch64")]
    const SYS_PIVOT_ROOT: i64 = 41;

    let rc = libc::syscall(SYS_PIVOT_ROOT, new_root_c.as_ptr(), put_old_c.as_ptr());
    if rc != 0 {
        return Err(pre_exec_err(
            &format!("pivot_root({}, {})", new_root.display(), put_old.display()),
            io::Error::last_os_error(),
        ));
    }

    // We are now inside new_root.  Chdir to the new "/".
    std::env::set_current_dir("/")?;

    // Detach and remove the old root.
    //
    // First take the old root's mounts out of every peer group (#695). A bind
    // with `rshared`/`rslave` propagation keeps the copied submounts in the same
    // peer group as the old root's originals; detaching the old root would then
    // propagate the unmount to those copies, so submounts that existed before the
    // container started (a kubelet hostPath, KubeVirt's container-disk binds)
    // silently vanished from the container. runc does the same before its
    // unmount of the old root.
    let put_old_rel = CString::new(put_old_name).unwrap();
    libc::mount(
        std::ptr::null(),
        put_old_rel.as_ptr(),
        std::ptr::null(),
        libc::MS_REC | libc::MS_PRIVATE,
        std::ptr::null(),
    );
    libc::umount2(put_old_rel.as_ptr(), libc::MNT_DETACH);
    // Best-effort rmdir; ignored if non-empty or otherwise fails.
    libc::rmdir(put_old_rel.as_ptr());

    Ok(())
}

impl Command {
    /// Create a new command builder for the given program.
    pub fn new<S: AsRef<OsStr>>(program: S) -> Self {
        Self {
            inner: process::Command::new(program),
            namespaces: Namespace::empty(),
            chroot_dir: None,
            pre_exec: None,
            uid_maps: Vec::new(),
            gid_maps: Vec::new(),
            uid: None,
            gid: None,
            join_namespaces: Vec::new(),
            skip_rootless_user_ns: false,
            mount_proc: false,
            mount_sys: false,
            mount_dev: false,
            mount_run: false,
            capabilities: None,
            seccomp_profile: None,
            no_new_privileges: false,
            readonly_rootfs: false,
            masked_paths: Vec::new(),
            readonly_paths: Vec::new(),
            bind_mounts: Vec::new(),
            tmpfs_mounts: Vec::new(),
            kernel_mounts: Vec::new(),
            oci_ordered_mounts: Vec::new(),
            rlimits: Vec::new(),
            cgroup_config: None,
            network_config: None,
            nat: false,
            port_forwards: Vec::new(),
            dns_servers: Vec::new(),
            dns_searches: Vec::new(),
            dns_options: Vec::new(),
            overlay: None,
            overlay_tmpfs: false,
            oci_sync: None,
            pty_slave: None,
            container_cwd: None,
            sysctl: Vec::new(),
            devices: Vec::new(),
            seccomp_program: None,
            rootfs_propagation: None,
            hostname: None,
            links: Vec::new(),
            use_id_helpers: false,
            additional_networks: Vec::new(),
            propagation_mounts: Vec::new(),
            dev_symlinks: Vec::new(),
            ldconfig_folders: Vec::new(),
            ambient_cap_numbers: Vec::new(),
            oom_score_adj: None,
            additional_gids: Vec::new(),
            umask: None,
            landlock_rules: Vec::new(),
            apparmor_profile: None,
            selinux_label: None,
            user_notif_syscalls: Vec::new(),
            user_notif_handler: None,
            wasi_config: None,
            stdio_in: Stdio::Inherit,
            stdio_out: Stdio::Inherit,
            stdio_err: Stdio::Inherit,
            privileged: false,
        }
    }

    /// Add arguments to pass to the program.
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.inner.args(args);
        self
    }

    /// Configure stdin for the child process.
    pub fn stdin(mut self, cfg: Stdio) -> Self {
        self.stdio_in = cfg;
        self.inner.stdin(cfg);
        self
    }

    /// Set an environment variable for the child process.
    pub fn env<K, V>(mut self, key: K, val: V) -> Self
    where
        K: AsRef<std::ffi::OsStr>,
        V: AsRef<std::ffi::OsStr>,
    {
        self.inner.env(key, val);
        self
    }

    /// Configure stdout for the child process.
    pub fn stdout(mut self, cfg: Stdio) -> Self {
        self.stdio_out = cfg;
        self.inner.stdout(cfg);
        self
    }

    /// Configure stderr for the child process.
    pub fn stderr(mut self, cfg: Stdio) -> Self {
        self.stdio_err = cfg;
        self.inner.stderr(cfg);
        self
    }

    /// Set the root directory for the child process (chroot).
    ///
    /// This will be executed after namespace creation in the pre_exec callback.
    pub fn with_chroot<P: Into<PathBuf>>(mut self, dir: P) -> Self {
        self.chroot_dir = Some(dir.into());
        self
    }

    /// Legacy API for setting chroot directory
    #[deprecated(since = "0.2.0", note = "Use with_chroot() instead")]
    pub fn chroot_dir<P: Into<PathBuf>>(self, dir: P) -> Self {
        self.with_chroot(dir)
    }

    /// Specify which namespaces to unshare for the child process.
    ///
    /// The namespaces will be created when the process spawns, before exec.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// // Combine multiple namespaces with bitwise OR
    /// cmd.with_namespaces(Namespace::UTS | Namespace::PID | Namespace::MOUNT);
    /// ```
    pub fn with_namespaces(mut self, namespaces: Namespace) -> Self {
        self.namespaces = namespaces;
        self
    }

    /// OR additional namespace flags into the current set without clearing existing flags.
    pub fn add_namespaces(mut self, namespaces: Namespace) -> Self {
        self.namespaces |= namespaces;
        self
    }

    /// Return the current namespace flags.
    pub fn namespaces(&self) -> Namespace {
        self.namespaces
    }

    /// Legacy API: accepts iterator of namespace references (for backwards compatibility)
    #[deprecated(since = "0.2.0", note = "Use with_namespaces() with bitflags instead")]
    pub fn unshare<'a, I>(mut self, namespaces: I) -> Self
    where
        I: IntoIterator<Item = &'a Namespace>,
    {
        self.namespaces = namespaces
            .into_iter()
            .fold(Namespace::empty(), |acc, &ns| acc | ns);
        self
    }

    /// Register a callback to run in the child process before exec.
    ///
    /// The callback runs after namespace creation and chroot, but before
    /// the target program is executed. Useful for mounting filesystems, etc.
    ///
    /// Note: The callback must not allocate or perform complex operations.
    /// It runs in a fork context where many operations are unsafe.
    pub fn with_pre_exec<F>(mut self, f: F) -> Self
    where
        F: Fn() -> io::Result<()> + Send + Sync + 'static,
    {
        self.pre_exec = Some(Box::new(f));
        self
    }

    /// Legacy API for setting pre_exec callback
    #[deprecated(since = "0.2.0", note = "Use with_pre_exec() instead")]
    pub fn pre_exec<F>(self, f: F) -> Self
    where
        F: Fn() -> io::Result<()> + Send + Sync + 'static,
    {
        self.with_pre_exec(f)
    }

    /// Set UID mappings for user namespace.
    ///
    /// Requires `Namespace::USER` to be set. Maps UIDs from inside the container
    /// to outside the container, allowing unprivileged containers.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// // Run as root inside, but uid 1000 outside
    /// cmd.with_namespaces(Namespace::USER)
    ///    .with_uid_maps(&[UidMap { inside: 0, outside: 1000, count: 1 }])
    ///    .with_uid(0);
    /// ```
    pub fn with_uid_maps(mut self, maps: &[UidMap]) -> Self {
        self.uid_maps = maps.to_vec();
        self
    }

    /// Set GID mappings for user namespace.
    ///
    /// Requires `Namespace::USER` to be set. Maps GIDs from inside the container
    /// to outside the container.
    pub fn with_gid_maps(mut self, maps: &[GidMap]) -> Self {
        self.gid_maps = maps.to_vec();
        self
    }

    /// Set the user ID to run as inside the container.
    ///
    /// This is the UID the process will have after exec, typically used
    /// with user namespace mapping.
    pub fn with_uid(mut self, uid: u32) -> Self {
        self.uid = Some(uid);
        self
    }

    /// Set the group ID to run as inside the container.
    ///
    /// This is the GID the process will have after exec.
    pub fn with_gid(mut self, gid: u32) -> Self {
        self.gid = Some(gid);
        self
    }

    /// Join an existing namespace instead of creating a new one.
    ///
    /// Opens the namespace file and calls `setns()` to join it before exec.
    /// Can be called multiple times to join different namespace types.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// // Join existing network namespace
    /// cmd.with_namespace_join("/var/run/netns/con", Namespace::NET);
    ///
    /// // Join multiple namespaces
    /// cmd.with_namespace_join("/proc/1234/ns/net", Namespace::NET)
    ///    .with_namespace_join("/proc/1234/ns/pid", Namespace::PID);
    /// ```
    pub fn with_namespace_join<P: Into<PathBuf>>(mut self, path: P, ns: Namespace) -> Self {
        self.join_namespaces.push((path.into(), ns));
        self
    }

    /// Suppress the automatic `Namespace::USER` unshare in rootless mode.
    ///
    /// Use this when the caller manages the user-namespace join itself inside
    /// a `with_pre_exec` callback — e.g. `pelagos exec`, which must join USER
    /// before MOUNT so the mount-namespace join has the right credentials.
    pub fn skip_rootless_user_ns(mut self) -> Self {
        self.skip_rootless_user_ns = true;
        self
    }

    /// Join an existing pod sandbox's NET, IPC, and UTS namespaces.
    ///
    /// The sandbox must have been created with `pelagos sandbox create`.
    /// This is equivalent to calling `with_namespace_join` three times for
    /// the sandbox's NET (named netns), IPC, and UTS namespaces.
    ///
    /// Containers joining a sandbox share the same IP address and can reach
    /// each other via `localhost`.
    ///
    /// # Errors
    ///
    /// Returns an error if the sandbox state cannot be loaded (sandbox not
    /// found or pause process dead).
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use pelagos::container::Command;
    ///
    /// let child = Command::new("/bin/sh")
    ///     .with_chroot("/path/to/rootfs")
    ///     .with_sandbox("abc123def456")?
    ///     .spawn()?;
    /// ```
    pub fn with_sandbox(self, sandbox_id: &str) -> Result<Self, crate::sandbox::SandboxError> {
        let state = crate::sandbox::SandboxState::load(sandbox_id)
            .map_err(|e| crate::sandbox::SandboxError::NotFound(e.to_string()))?;

        if !state.is_alive() {
            return Err(crate::sandbox::SandboxError::NotRunning(
                sandbox_id.to_string(),
            ));
        }

        let ipc_ns = state.ipc_ns_path();
        let uts_ns = state.uts_ns_path();

        // IPC and UTS are always joined (the pause holds the pod's — or, for
        // hostIPC, the host's — IPC/UTS namespace open).
        let mut cmd = self
            .with_namespace_join(ipc_ns, Namespace::IPC)
            .with_namespace_join(uts_ns, Namespace::UTS);

        // NET: for a hostNetwork pod there is no named netns and the pause stays
        // in the host network namespace. The container already inherits the host
        // netns (it does not unshare NET and `--sandbox` skips standard net
        // setup), so we must NOT join anything. For a normal pod, join the
        // sandbox's netns via /proc/<pause_pid>/ns/net (#394, #461).
        if !state.namespaces.host_network() {
            cmd = cmd.with_namespace_join(state.net_ns_path(), Namespace::NET);
        }

        // PID: for a shared-PID pod (shareProcessNamespace) join the pod PID
        // namespace held by the pause's PID-1 child, so containers see each
        // other's processes and the pause is PID 1. The caller must NOT also
        // unshare PID (CreateContainer passes --no-pid-ns); the spawn's existing
        // setns(CLONE_NEWPID)+fork path puts the container into the pod PID ns as
        // a non-1 PID. Container/Node PID modes don't join here (#398).
        if state.namespaces.shared_pid() {
            cmd = cmd.with_namespace_join(state.pid_ns_path(), Namespace::PID);
        }

        Ok(cmd)
    }

    /// Automatically mount /proc filesystem after chroot.
    ///
    /// This mounts a new proc filesystem at /proc inside the container.
    /// Requires `Namespace::MOUNT` to be set.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// cmd.with_namespaces(Namespace::MOUNT)
    ///    .with_chroot("/path/to/rootfs")
    ///    .with_proc_mount();
    /// ```
    pub fn with_proc_mount(mut self) -> Self {
        self.mount_proc = true;
        self
    }

    /// Automatically mount /sys filesystem after chroot.
    ///
    /// This bind mounts /sys from the host into the container.
    /// Requires `Namespace::MOUNT` to be set.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// cmd.with_namespaces(Namespace::MOUNT)
    ///    .with_chroot("/path/to/rootfs")
    ///    .with_sys_mount();
    /// ```
    pub fn with_sys_mount(mut self) -> Self {
        self.mount_sys = true;
        self
    }

    /// Automatically mount /dev filesystem after chroot.
    ///
    /// This bind mounts essential device files into the container.
    /// Requires `Namespace::MOUNT` to be set.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// cmd.with_namespaces(Namespace::MOUNT)
    ///    .with_chroot("/path/to/rootfs")
    ///    .with_dev_mount();
    /// ```
    pub fn with_dev_mount(mut self) -> Self {
        self.mount_dev = true;
        self
    }

    /// Automatically mount a fresh tmpfs over `/run` after chroot.
    ///
    /// This masks any image-layer content baked into `/run` at build time with
    /// an empty, root-owned tmpfs, matching the conventional guarantee that
    /// `/run` is fresh and writable at container start (systemd's `/run`
    /// contract). Without this, software that expects to create runtime state
    /// under `/run` (e.g. sshd's `/run/sshd`) can see stale or incorrectly
    /// owned content left over from the image build (#559).
    ///
    /// Requires `Namespace::MOUNT` to be set.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// cmd.with_namespaces(Namespace::MOUNT)
    ///    .with_chroot("/path/to/rootfs")
    ///    .with_run_mount();
    /// ```
    pub fn with_run_mount(mut self) -> Self {
        self.mount_run = true;
        self
    }

    /// Deprecated: `with_chroot()` now uses `pivot_root(2)` internally.
    ///
    /// The `put_old` argument is ignored — the old root is automatically detached
    /// inside `.pivot_root_old/` and cleaned up.  Use `with_chroot(new_root)` instead.
    #[deprecated(
        since = "0.27.0",
        note = "with_chroot() now uses pivot_root(2) internally; use with_chroot() and omit put_old"
    )]
    pub fn with_pivot_root<P1: Into<PathBuf>, P2: Into<PathBuf>>(
        self,
        new_root: P1,
        _put_old: P2,
    ) -> Self {
        self.with_chroot(new_root)
    }

    /// Set which capabilities to keep (all others will be dropped).
    ///
    /// For security, containers should run with minimal capabilities.
    /// By default, all capabilities are kept. Use this to drop unnecessary ones.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// // Keep only network and chown capabilities
    /// cmd.with_capabilities(Capability::NET_BIND_SERVICE | Capability::CHOWN);
    ///
    /// // Drop all capabilities
    /// cmd.with_capabilities(Capability::empty());
    /// ```
    pub fn with_capabilities(mut self, caps: Capability) -> Self {
        self.capabilities = Some(caps);
        self
    }

    /// Drop all capabilities for maximum security.
    ///
    /// Equivalent to `with_capabilities(Capability::empty())`.
    pub fn drop_all_capabilities(mut self) -> Self {
        self.capabilities = Some(Capability::empty());
        self
    }

    /// Run in privileged mode: all capabilities, no seccomp filtering, /sys mounted read-write.
    ///
    /// This matches the CRI `privileged: true` semantics (e.g. `securityContext.privileged`
    /// in a Kubernetes pod spec).  Privileged containers have full access to host devices
    /// and kernel interfaces — only use when required (e.g. kubeadm, CNI plugins, SPIRE agent).
    pub fn with_privileged(mut self) -> Self {
        self.privileged = true;
        self
    }

    /// Set a resource limit (rlimit) for the container.
    ///
    /// Controls resource usage such as memory, CPU time, file descriptors, etc.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// // Limit open file descriptors to 1024
    /// cmd.with_rlimit(libc::RLIMIT_NOFILE, 1024, 1024);
    ///
    /// // Limit address space to 512 MB
    /// cmd.with_rlimit(libc::RLIMIT_AS, 512 * 1024 * 1024, 512 * 1024 * 1024);
    /// ```
    pub fn with_rlimit(
        mut self,
        resource: RlimitResource,
        soft: libc::rlim_t,
        hard: libc::rlim_t,
    ) -> Self {
        self.rlimits.push(ResourceLimit {
            resource,
            soft,
            hard,
        });
        self
    }

    /// Convenience method to limit the number of open file descriptors.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// cmd.with_max_fds(1024);  // Limit to 1024 open files
    /// ```
    pub fn with_max_fds(self, limit: libc::rlim_t) -> Self {
        self.with_rlimit(libc::RLIMIT_NOFILE, limit, limit)
    }

    /// Convenience method to limit address space (virtual memory).
    ///
    /// # Examples
    ///
    /// ```ignore
    /// cmd.with_memory_limit(512 * 1024 * 1024);  // 512 MB limit
    /// ```
    pub fn with_memory_limit(self, bytes: libc::rlim_t) -> Self {
        self.with_rlimit(libc::RLIMIT_AS, bytes, bytes)
    }

    /// Convenience method to limit CPU time.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// cmd.with_cpu_time_limit(60);  // 60 seconds of CPU time
    /// ```
    pub fn with_cpu_time_limit(self, seconds: libc::rlim_t) -> Self {
        self.with_rlimit(libc::RLIMIT_CPU, seconds, seconds)
    }

    /// Set a cgroup memory hard limit in bytes (`memory.max`).
    ///
    /// The container will be OOM-killed if it exceeds this limit. This uses
    /// cgroups v2 and applies to the entire container process group, unlike
    /// `with_memory_limit()` which uses `RLIMIT_AS` (per-process address space).
    ///
    /// Requires root or `CAP_SYS_ADMIN`.
    pub fn with_cgroup_memory(mut self, bytes: i64) -> Self {
        self.cgroup_config
            .get_or_insert_with(Default::default)
            .memory_limit = Some(bytes);
        self
    }

    /// Set the CPU weight (shares) for the container's cgroup.
    ///
    /// Maps to `cpu.weight` in cgroups v2 (range 1–10000; default 100) and
    /// `cpu.shares` in v1. Higher values receive proportionally more CPU time.
    pub fn with_cgroup_cpu_shares(mut self, shares: u64) -> Self {
        self.cgroup_config
            .get_or_insert_with(Default::default)
            .cpu_shares = Some(shares);
        self
    }

    /// Set a CPU quota for the container's cgroup.
    ///
    /// `quota_us` is the maximum CPU time (in microseconds) the container may
    /// use per `period_us`. Example: `(50_000, 100_000)` = 50% of one CPU core.
    pub fn with_cgroup_cpu_quota(mut self, quota_us: i64, period_us: u64) -> Self {
        self.cgroup_config
            .get_or_insert_with(Default::default)
            .cpu_quota = Some((quota_us, period_us));
        self
    }

    /// Set the maximum number of processes/threads in the container's cgroup.
    ///
    /// Maps to `pids.max`. Forks beyond this limit will fail with `EAGAIN`.
    pub fn with_cgroup_pids_limit(mut self, max: u64) -> Self {
        self.cgroup_config
            .get_or_insert_with(Default::default)
            .pids_limit = Some(max);
        self
    }

    /// Override the cgroup path/name for this container (OCI `linux.cgroupsPath`).
    ///
    /// By default pelagos names the cgroup `pelagos-{child_pid}`. When the OCI config
    /// specifies `linux.cgroupsPath`, pass it here to use that name instead.
    pub fn with_cgroup_path(mut self, path: impl Into<String>) -> Self {
        self.cgroup_config.get_or_insert_with(Default::default).path = Some(path.into());
        self
    }

    /// Set the memory + swap combined limit in bytes (`memory.swap.max` on v2).
    /// -1 means unlimited swap.
    pub fn with_cgroup_memory_swap(mut self, bytes: i64) -> Self {
        self.cgroup_config
            .get_or_insert_with(Default::default)
            .memory_swap = Some(bytes);
        self
    }

    /// Set the soft memory limit / low-water mark in bytes (`memory.low` on v2).
    pub fn with_cgroup_memory_reservation(mut self, bytes: i64) -> Self {
        self.cgroup_config
            .get_or_insert_with(Default::default)
            .memory_reservation = Some(bytes);
        self
    }

    /// Set the memory swappiness hint (0–100, v1 only; silently ignored on v2).
    pub fn with_cgroup_memory_swappiness(mut self, swappiness: u64) -> Self {
        self.cgroup_config
            .get_or_insert_with(Default::default)
            .memory_swappiness = Some(swappiness);
        self
    }

    /// Set the CPUs allowed for this cgroup (cpuset string, e.g. `"0-3,6"`).
    pub fn with_cgroup_cpuset_cpus(mut self, cpus: impl Into<String>) -> Self {
        self.cgroup_config
            .get_or_insert_with(Default::default)
            .cpuset_cpus = Some(cpus.into());
        self
    }

    /// Set the memory nodes allowed for this cgroup (cpuset string, e.g. `"0-1"`).
    pub fn with_cgroup_cpuset_mems(mut self, mems: impl Into<String>) -> Self {
        self.cgroup_config
            .get_or_insert_with(Default::default)
            .cpuset_mems = Some(mems.into());
        self
    }

    /// Add a hugepage limit for the given page size.
    ///
    /// `page_size` is the kernel's canonical size string (e.g. `"2MB"`, `"1GB"`).
    /// `limit_bytes` is the maximum number of bytes of that page size the cgroup may use.
    /// Written to `hugetlb.<size>.max` (cgroupv2) or `hugetlb.<size>.limit_in_bytes` (v1).
    /// Silently skipped if the file doesn't exist (hugepage support not compiled in kernel).
    pub fn with_cgroup_hugepage_limit(
        mut self,
        page_size: impl Into<String>,
        limit_bytes: u64,
    ) -> Self {
        self.cgroup_config
            .get_or_insert_with(Default::default)
            .hugepage_limits
            .push((page_size.into(), limit_bytes));
        self
    }

    /// Set the block I/O weight (10–1000; maps to `io.weight` on v2, `blkio.weight` on v1).
    pub fn with_cgroup_blkio_weight(mut self, weight: u16) -> Self {
        self.cgroup_config
            .get_or_insert_with(Default::default)
            .blkio_weight = Some(weight);
        self
    }

    /// Add a per-device read BPS throttle rule `(major, minor, bytes_per_sec)`.
    pub fn with_cgroup_blkio_throttle_read_bps(
        mut self,
        major: u64,
        minor: u64,
        rate: u64,
    ) -> Self {
        self.cgroup_config
            .get_or_insert_with(Default::default)
            .blkio_throttle_read_bps
            .push((major, minor, rate));
        self
    }

    /// Add a per-device write BPS throttle rule `(major, minor, bytes_per_sec)`.
    pub fn with_cgroup_blkio_throttle_write_bps(
        mut self,
        major: u64,
        minor: u64,
        rate: u64,
    ) -> Self {
        self.cgroup_config
            .get_or_insert_with(Default::default)
            .blkio_throttle_write_bps
            .push((major, minor, rate));
        self
    }

    /// Add a per-device read IOPS throttle rule `(major, minor, iops)`.
    pub fn with_cgroup_blkio_throttle_read_iops(
        mut self,
        major: u64,
        minor: u64,
        rate: u64,
    ) -> Self {
        self.cgroup_config
            .get_or_insert_with(Default::default)
            .blkio_throttle_read_iops
            .push((major, minor, rate));
        self
    }

    /// Add a per-device write IOPS throttle rule `(major, minor, iops)`.
    pub fn with_cgroup_blkio_throttle_write_iops(
        mut self,
        major: u64,
        minor: u64,
        rate: u64,
    ) -> Self {
        self.cgroup_config
            .get_or_insert_with(Default::default)
            .blkio_throttle_write_iops
            .push((major, minor, rate));
        self
    }

    /// Add a device cgroup allow/deny rule (v1 only; gracefully skipped on v2).
    pub fn with_cgroup_device_rule(
        mut self,
        allow: bool,
        kind: char,
        major: i64,
        minor: i64,
        access: impl Into<String>,
    ) -> Self {
        self.cgroup_config
            .get_or_insert_with(Default::default)
            .device_rules
            .push(crate::cgroup::CgroupDeviceRule {
                allow,
                kind,
                major,
                minor,
                access: access.into(),
            });
        self
    }

    /// Set the net_cls classid (v1 only; silently ignored on v2).
    pub fn with_cgroup_net_classid(mut self, classid: u64) -> Self {
        self.cgroup_config
            .get_or_insert_with(Default::default)
            .net_classid = Some(classid);
        self
    }

    /// Add a net_prio interface priority entry (v1 only; silently ignored on v2).
    pub fn with_cgroup_net_priority(mut self, ifname: impl Into<String>, priority: u64) -> Self {
        self.cgroup_config
            .get_or_insert_with(Default::default)
            .net_priorities
            .push((ifname.into(), priority));
        self
    }

    /// Configure container networking.
    ///
    /// - [`NetworkMode::None`](crate::network::NetworkMode::None) — share the host
    ///   network stack (default, no changes).
    /// - [`NetworkMode::Loopback`](crate::network::NetworkMode::Loopback) — create an
    ///   isolated network namespace with only the loopback interface (`lo`, 127.0.0.1).
    /// - [`NetworkMode::Bridge`](crate::network::NetworkMode::Bridge) — create an isolated
    ///   network namespace connected to the `pelagos0` bridge (172.19.0.x/24).
    ///
    /// `Loopback` and `Bridge` modes automatically add [`Namespace::NET`] to the
    /// namespace set, so you don't need to call `.with_namespaces(Namespace::NET)` separately.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use pelagos::network::NetworkMode;
    ///
    /// // Isolated loopback only
    /// Command::new("/bin/sh").with_network(NetworkMode::Loopback).spawn()?;
    ///
    /// // Full bridge networking
    /// Command::new("/bin/sh").with_network(NetworkMode::Bridge).spawn()?;
    /// ```
    pub fn with_network(mut self, mode: crate::network::NetworkMode) -> Self {
        // Normalize Bridge → BridgeNamed("pelagos0") so internal code only
        // needs to match BridgeNamed(_).
        let mode = match mode {
            crate::network::NetworkMode::Bridge => {
                crate::network::NetworkMode::BridgeNamed("pelagos0".into())
            }
            other => other,
        };
        // Loopback requires a new NET namespace (unshare in pre_exec).
        // Bridge does NOT unshare NET — the child joins a pre-configured named
        // netns via setns() in pre_exec instead.
        if mode == crate::network::NetworkMode::Loopback {
            self.namespaces |= Namespace::NET;
        }
        self.network_config = Some(crate::network::NetworkConfig { mode });
        self
    }

    /// Attach an additional bridge network to this container.
    ///
    /// The container must already have a primary bridge network set via
    /// [`Self::with_network`]. Each additional network gets a secondary interface
    /// (`eth1`, `eth2`, ...) with a subnet route only (no default route).
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use pelagos::container::Command;
    /// # use pelagos::network::NetworkMode;
    /// let cmd = Command::new("/bin/sh")
    ///     .with_network(NetworkMode::BridgeNamed("frontend".into()))
    ///     .with_additional_network("backend");
    /// ```
    pub fn with_additional_network(mut self, network_name: &str) -> Self {
        self.additional_networks.push(network_name.to_string());
        self
    }

    /// Enable NAT (MASQUERADE) for a bridge-mode container.
    ///
    /// Requires `.with_network(NetworkMode::Bridge)` — silently ignored for
    /// other network modes.  Installs an nftables MASQUERADE rule on the first
    /// NAT container and removes it when the last one exits (reference-counted).
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use pelagos::network::NetworkMode;
    /// Command::new("/bin/sh")
    ///     .with_network(NetworkMode::Bridge)
    ///     .with_nat()
    ///     .spawn()?;
    /// ```
    pub fn with_nat(mut self) -> Self {
        self.nat = true;
        self
    }

    /// Forward a host port into the container (TCP only).
    ///
    /// Requires [`crate::network::NetworkMode::Bridge`] and [`with_nat`](Self::with_nat) (for the
    /// nftables table to already exist). Installs a DNAT rule via nftables so that
    /// connections to `host_port` on any host interface are redirected to
    /// `container_port` on the container's IP.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use pelagos::network::NetworkMode;
    /// Command::new("/bin/sh")
    ///     .with_network(NetworkMode::Bridge)
    ///     .with_nat()
    ///     .with_port_forward(8080, 80)   // host:8080 → container:80
    ///     .spawn()?;
    /// ```
    pub fn with_port_forward(mut self, host_port: u16, container_port: u16) -> Self {
        self.port_forwards
            .push((host_port, container_port, crate::network::PortProto::Tcp));
        self
    }

    /// Map `host_port` → `container_port` for UDP traffic.
    pub fn with_port_forward_udp(mut self, host_port: u16, container_port: u16) -> Self {
        self.port_forwards
            .push((host_port, container_port, crate::network::PortProto::Udp));
        self
    }

    /// Map `host_port` → `container_port` for both TCP and UDP traffic.
    pub fn with_port_forward_both(mut self, host_port: u16, container_port: u16) -> Self {
        self.port_forwards
            .push((host_port, container_port, crate::network::PortProto::Both));
        self
    }

    /// Write DNS nameservers into the container's `/etc/resolv.conf`.
    ///
    /// Writes nameserver lines to a per-container temp file under
    /// `/run/pelagos/dns-{pid}-{n}/resolv.conf` (never touches the shared rootfs)
    /// and bind-mounts it over `/etc/resolv.conf` inside the container.
    /// The temp file is removed in `wait()` / `wait_with_output()`.
    ///
    /// Requires [`Namespace::MOUNT`] (so the bind mount stays inside the
    /// container's private mount namespace) and [`with_chroot`](Self::with_chroot).
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use pelagos::network::NetworkMode;
    /// Command::new("/bin/sh")
    ///     .with_network(NetworkMode::Bridge)
    ///     .with_nat()
    ///     .with_dns(&["1.1.1.1", "8.8.8.8"])
    ///     .spawn()?;
    /// ```
    pub fn with_dns<S: AsRef<str>>(mut self, servers: &[S]) -> Self {
        self.dns_servers = servers.iter().map(|s| s.as_ref().to_owned()).collect();
        self
    }

    /// Set DNS search domains written to the container's `/etc/resolv.conf`.
    /// Produces a `search` line, e.g. `search svc.cluster.local cluster.local`.
    pub fn with_dns_search<S: AsRef<str>>(mut self, searches: &[S]) -> Self {
        self.dns_searches = searches.iter().map(|s| s.as_ref().to_owned()).collect();
        self
    }

    /// Set DNS resolver options written to the container's `/etc/resolv.conf`.
    /// Produces an `options` line, e.g. `options ndots:5`.
    pub fn with_dns_options<S: AsRef<str>>(mut self, options: &[S]) -> Self {
        self.dns_options = options.iter().map(|s| s.as_ref().to_owned()).collect();
        self
    }

    /// Link to another running container by name.
    ///
    /// At spawn time, the target container's bridge IP is looked up and an
    /// `/etc/hosts` entry is injected via bind-mount. Requires both containers
    /// to use bridge networking, and requires [`Namespace::MOUNT`] + [`with_chroot`](Self::with_chroot).
    ///
    /// The container name is used as the hostname alias.
    pub fn with_link(mut self, container_name: &str) -> Self {
        self.links
            .push((container_name.to_string(), container_name.to_string()));
        self
    }

    /// Link to another running container with a custom alias.
    ///
    /// Like [`with_link`](Self::with_link), but the target is reachable by `alias`
    /// in addition to its original name.
    pub fn with_link_alias(mut self, container_name: &str, alias: &str) -> Self {
        self.links
            .push((container_name.to_string(), alias.to_string()));
        self
    }

    /// Mount an overlay filesystem on top of the chroot rootfs.
    ///
    /// Requires [`Namespace::MOUNT`] and [`with_chroot`](Self::with_chroot).
    /// Container writes land in `upper_dir` (visible on the host after exit);
    /// the lower layer (`chroot_dir`) is never modified.
    ///
    /// `upper_dir` and `work_dir` must be on the same filesystem and must not
    /// themselves reside on an overlayfs mount.
    ///
    /// The merged mount point is created by Pelagos at
    /// `/run/pelagos/overlay-{pid}-{n}/merged/` and removed after `wait()`.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// Command::new("/bin/sh")
    ///     .with_chroot("/shared/alpine-rootfs")
    ///     .with_namespaces(Namespace::MOUNT | Namespace::UTS)
    ///     .with_overlay("/scratch/upper", "/scratch/work")
    ///     .spawn()?;
    /// ```
    pub fn with_overlay<P1: Into<PathBuf>, P2: Into<PathBuf>>(
        mut self,
        upper_dir: P1,
        work_dir: P2,
    ) -> Self {
        self.overlay = Some(OverlayConfig {
            upper_dir: upper_dir.into(),
            work_dir: work_dir.into(),
            lower_dirs: Vec::new(),
        });
        self
    }

    /// Set up a multi-layer overlay from pre-extracted OCI image layers.
    ///
    /// `layer_dirs` must be ordered **top-first** (as overlayfs expects for `lowerdir=`).
    /// The bottom (last) layer is used as the chroot directory.  An ephemeral upper and
    /// work directory are auto-created under `/run/pelagos/overlay-{pid}-{n}/` and removed
    /// after `wait()`.
    ///
    /// Automatically enables `Namespace::MOUNT` and `/proc` mount.
    ///
    /// Do not combine with `with_chroot()` or `with_overlay()` — this method sets both.
    pub fn with_image_layers(mut self, layer_dirs: Vec<PathBuf>) -> Self {
        assert!(
            !layer_dirs.is_empty(),
            "with_image_layers requires at least one layer"
        );
        // Bottom layer (last element) serves as the chroot anchor.
        self.chroot_dir = Some(layer_dirs.last().unwrap().clone());
        self.overlay = Some(OverlayConfig {
            upper_dir: PathBuf::new(), // placeholder — auto-created by spawn
            work_dir: PathBuf::new(),  // placeholder — auto-created by spawn
            lower_dirs: layer_dirs,
        });
        self.namespaces |= Namespace::MOUNT;
        self.mount_proc = true;
        self.mount_sys = true;
        self.mount_dev = true;
        self.mount_run = true;
        self
    }

    /// Override the auto-generated upper and work directories for the overlay.
    ///
    /// Call this *after* [`with_image_layers`](Self::with_image_layers) to reuse a
    /// persisted writable layer from a previous container run.  `upper_dir` must
    /// already exist.  `work_dir` must be an empty directory on the same filesystem
    /// as `upper_dir` — create and pass a fresh empty directory each run.
    pub fn with_upper_dir<P1: Into<PathBuf>, P2: Into<PathBuf>>(
        mut self,
        upper_dir: P1,
        work_dir: P2,
    ) -> Self {
        if let Some(ref mut ov) = self.overlay {
            ov.upper_dir = upper_dir.into();
            ov.work_dir = work_dir.into();
        }
        self
    }

    /// Clear the environment for the child process (inherit nothing from parent).
    ///
    /// After calling this, only environment variables set via [`env`](Self::env)
    /// will be present in the container. Used by OCI `build_command` to apply
    /// exactly the env specified in `config.json`.
    pub fn env_clear(mut self) -> Self {
        self.inner.env_clear();
        self
    }

    /// Set the working directory inside the container (applied after chroot).
    ///
    /// Must be an absolute path relative to the new root. Defaults to `/`.
    /// Used by OCI to apply `process.cwd` from `config.json`.
    pub fn with_cwd<P: Into<PathBuf>>(mut self, path: P) -> Self {
        self.container_cwd = Some(path.into());
        self
    }

    /// Set the hostname inside the container.
    ///
    /// Requires `Namespace::UTS` to be active; the hostname is set via
    /// `sethostname(2)` in the container's UTS namespace after unshare.
    pub fn with_hostname(mut self, name: impl Into<String>) -> Self {
        self.hostname = Some(name.into());
        self
    }

    /// Configure OCI create/start synchronization.
    ///
    /// Internal — used by `pelagos create`. The child's pre_exec writes its PID
    /// to `ready_write_fd`, then blocks on `accept(listen_fd)` waiting for
    /// `pelagos start` to connect and send a byte.
    pub fn with_oci_sync(mut self, ready_write_fd: i32, listen_fd: i32) -> Self {
        self.oci_sync = Some((ready_write_fd, listen_fd));
        self
    }

    /// Wire a PTY slave fd as the container's stdin/stdout/stderr.
    ///
    /// Used by `pelagos create` when `process.terminal: true`. The pre_exec
    /// closure calls `setsid()`, `dup2(slave, 0/1/2)`, and `TIOCSCTTY` so the
    /// container process gets a controlling terminal backed by the PTY.
    ///
    /// The slave fd must NOT be `O_CLOEXEC` — it must survive the fork chain
    /// to reach pre_exec.  The caller closes the slave in the parent after fork
    /// and sends the master fd to `--console-socket` via `SCM_RIGHTS`.
    pub fn with_pty_slave(mut self, slave_fd: i32) -> Self {
        self.pty_slave = Some(slave_fd);
        self
    }

    /// Apply Docker's default seccomp profile (recommended).
    ///
    /// This blocks ~44 dangerous syscalls commonly used in container escapes
    /// while allowing normal application behavior. Matches Docker's default.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// cmd.with_seccomp_default();
    /// ```
    ///
    /// # Security
    ///
    /// Blocked syscalls include: ptrace, mount, reboot, bpf, perf_event_open,
    /// and many others. See [`crate::seccomp`] module for full list.
    pub fn with_seccomp_default(mut self) -> Self {
        self.seccomp_profile = Some(SeccompProfile::Docker);
        self
    }

    /// Apply minimal seccomp profile (highly restrictive).
    ///
    /// Only allows ~40 essential syscalls needed for basic process execution.
    /// Use for highly constrained containers where you control the application.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// cmd.with_seccomp_minimal();
    /// ```
    pub fn with_seccomp_minimal(mut self) -> Self {
        self.seccomp_profile = Some(SeccompProfile::Minimal);
        self
    }

    /// Apply Docker's default profile with io_uring syscalls permitted.
    ///
    /// Identical to [`Command::with_seccomp_default`] except that
    /// `io_uring_setup`, `io_uring_enter`, and `io_uring_register` are allowed.
    /// Use this for database or storage workloads that require high-throughput
    /// async I/O via io_uring.
    pub fn with_seccomp_allow_io_uring(mut self) -> Self {
        self.seccomp_profile = Some(SeccompProfile::DockerWithIoUring);
        self
    }

    /// Set a specific seccomp profile.
    ///
    /// Allows choosing between different security profiles programmatically.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// cmd.with_seccomp_profile(SeccompProfile::Docker);
    /// cmd.with_seccomp_profile(SeccompProfile::Minimal);
    /// cmd.with_seccomp_profile(SeccompProfile::None); // No filtering
    /// ```
    pub fn with_seccomp_profile(mut self, profile: SeccompProfile) -> Self {
        self.seccomp_profile = Some(profile);
        self
    }

    /// Disable seccomp filtering (unsafe, for debugging).
    ///
    /// WARNING: Containers without seccomp are less secure and more vulnerable
    /// to escape attacks. Only use when debugging or when security is not critical.
    pub fn without_seccomp(mut self) -> Self {
        self.seccomp_profile = Some(SeccompProfile::None);
        self
    }

    /// Enable no-new-privileges flag to prevent privilege escalation.
    ///
    /// This prevents the process from gaining new privileges via setuid/setgid
    /// binaries or file capabilities. Essential for running untrusted code.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// cmd.with_no_new_privileges(true);
    /// ```
    ///
    /// # Security
    ///
    /// This flag:
    /// - Prevents setuid/setgid binaries from elevating privileges
    /// - Blocks file capability-based privilege escalation
    /// - Required for unprivileged seccomp filtering
    /// - Cannot be unset once enabled
    ///
    /// Recommended for all production containers running untrusted code.
    pub fn with_no_new_privileges(mut self, enabled: bool) -> Self {
        self.no_new_privileges = enabled;
        self
    }

    /// Place the overlay scratch (upper/work/merged) on the RAM-backed runtime
    /// tmpfs instead of the disk default.
    ///
    /// Disk is the default — the writable layer is bounded by disk (not RAM) and
    /// can't OOM the node, matching docker/containerd/podman. Opt into tmpfs for
    /// small, short-lived, write-light containers that want RAM speed + auto-clean.
    /// Equivalent to `PELAGOS_OVERLAY_TMPFS=1` / the `--overlay-tmpfs` CLI flag.
    pub fn with_overlay_tmpfs(mut self, enabled: bool) -> Self {
        self.overlay_tmpfs = enabled;
        self
    }

    /// Add a Landlock read-only rule: allow the container to read and execute
    /// files beneath `path` but not modify them.
    ///
    /// Landlock is applied in pre_exec before seccomp.  On kernels < 5.13
    /// (no Landlock support) the rule is silently ignored.  Multiple calls
    /// accumulate rules; access to paths not covered by any rule is denied.
    ///
    /// `path` is relative to the **container root** (resolved after chroot).
    pub fn with_landlock_ro<P: AsRef<std::path::Path>>(mut self, path: P) -> Self {
        self.landlock_rules.push(crate::landlock::LandlockRule {
            path: path.as_ref().to_path_buf(),
            access: crate::landlock::FS_ACCESS_RO,
        });
        self
    }

    /// Add a Landlock read-write rule: allow all filesystem operations beneath
    /// `path`.
    ///
    /// `path` is relative to the **container root** (resolved after chroot).
    pub fn with_landlock_rw<P: AsRef<std::path::Path>>(mut self, path: P) -> Self {
        self.landlock_rules.push(crate::landlock::LandlockRule {
            path: path.as_ref().to_path_buf(),
            access: crate::landlock::FS_ACCESS_RW,
        });
        self
    }

    /// Confine the container process under the named AppArmor profile.
    ///
    /// The profile name is written to `/proc/self/attr/apparmor/exec` before
    /// chroot in the pre-exec hook, causing the kernel to transition the process
    /// into the named profile when `exec(2)` replaces the process image.
    ///
    /// If AppArmor is not running (the attr path is absent) the write is silently
    /// skipped and the container starts normally (unconfined).  If the profile
    /// name is not loaded in the kernel, the write returns `EINVAL` and
    /// `spawn()` propagates the error.
    ///
    /// Use `"unconfined"` to explicitly run the container without AppArmor
    /// confinement regardless of any parent profile inheritance.
    pub fn with_apparmor_profile(mut self, profile: &str) -> Self {
        self.apparmor_profile = Some(profile.to_string());
        self
    }

    /// Apply a SELinux process label to the container at exec time.
    ///
    /// The label (e.g. `"system_u:system_r:container_t:s0"`) is written to
    /// `/proc/self/attr/exec` before chroot in the pre-exec hook.  If SELinux
    /// is not loaded the write is silently skipped and the container starts
    /// normally.
    pub fn with_selinux_label(mut self, label: &str) -> Self {
        self.selinux_label = Some(label.to_string());
        self
    }

    /// Intercept specific syscalls via `SECCOMP_RET_USER_NOTIF` (Linux ≥ 5.0).
    ///
    /// For each syscall number in `syscalls`, the container thread is suspended
    /// mid-call and a notification is delivered to a supervisor thread in the
    /// parent process.  The `handler` is called with the syscall details and
    /// must return [`crate::notif::SyscallResponse::Allow`],
    /// [`crate::notif::SyscallResponse::Deny`], or
    /// [`crate::notif::SyscallResponse::Return`].
    ///
    /// The user-notif filter is layered **on top of** any regular seccomp profile
    /// (`with_seccomp_default()` etc.) — it intercepts listed syscalls before the
    /// regular filter gets a chance to block them.
    ///
    /// Requires Linux ≥ 5.0 and either `CAP_SYS_ADMIN` or `no_new_privs`.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use pelagos::notif::{SyscallHandler, SyscallNotif, SyscallResponse};
    ///
    /// struct DenyConnect;
    /// impl SyscallHandler for DenyConnect {
    ///     fn handle(&self, _: &SyscallNotif) -> SyscallResponse {
    ///         SyscallResponse::Deny(libc::EPERM)
    ///     }
    /// }
    ///
    /// Command::new("/bin/server")
    ///     .with_seccomp_default()
    ///     .with_seccomp_user_notif(vec![libc::SYS_connect], DenyConnect)
    ///     .spawn()?;
    /// ```
    pub fn with_seccomp_user_notif(
        mut self,
        syscalls: Vec<i64>,
        handler: impl crate::notif::SyscallHandler,
    ) -> Self {
        self.user_notif_syscalls = syscalls;
        self.user_notif_handler = Some(std::sync::Arc::new(handler));
        self
    }

    /// Make the root filesystem read-only.
    ///
    /// This prevents the container from modifying the filesystem, enforcing
    /// immutable infrastructure and preventing malware persistence.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// cmd.with_readonly_rootfs(true);
    /// ```
    ///
    /// # Note
    ///
    /// You'll typically want writable tmpfs mounts for /tmp, /var/tmp, etc:
    /// ```ignore
    /// cmd.with_readonly_rootfs(true)
    ///    .with_pre_exec(|| {
    ///        // Mount tmpfs for writable areas
    ///        mount_tmpfs("/tmp")?;
    ///        Ok(())
    ///    });
    /// ```
    pub fn with_readonly_rootfs(mut self, readonly: bool) -> Self {
        self.readonly_rootfs = readonly;
        self
    }

    /// Mask sensitive paths by mounting /dev/null over them.
    ///
    /// This hides sensitive kernel information from the container, preventing
    /// information leakage and some escape vectors.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// // Use default masked paths
    /// cmd.with_masked_paths_default();
    ///
    /// // Or specify custom paths
    /// cmd.with_masked_paths(&["/proc/kcore", "/sys/firmware"]);
    /// ```
    pub fn with_masked_paths(mut self, paths: &[&str]) -> Self {
        self.masked_paths = paths.iter().map(PathBuf::from).collect();
        self
    }

    /// Use Docker's default set of masked paths.
    ///
    /// Masks the following sensitive paths:
    /// - `/proc/kcore` - Physical memory access
    /// - `/proc/keys` - Kernel keyring
    /// - `/proc/timer_list` - Timing information
    /// - `/proc/sched_debug` - Scheduler debugging
    /// - `/sys/firmware` - Firmware access
    /// - `/sys/devices/virtual/powercap` - Power capping info
    pub fn with_masked_paths_default(mut self) -> Self {
        self.masked_paths = vec![
            PathBuf::from("/proc/kcore"),
            PathBuf::from("/proc/keys"),
            PathBuf::from("/proc/timer_list"),
            PathBuf::from("/proc/sched_debug"),
            PathBuf::from("/sys/firmware"),
            PathBuf::from("/sys/devices/virtual/powercap"),
        ];
        self
    }

    /// Make specific paths inside the container read-only.
    ///
    /// Each path is bind-mounted to itself, then remounted with `MS_RDONLY`.
    /// This is equivalent to `linux.readonlyPaths` in an OCI config.
    pub fn with_readonly_paths(mut self, paths: &[&str]) -> Self {
        self.readonly_paths = paths.iter().map(PathBuf::from).collect();
        self
    }

    /// Set a kernel parameter inside the container's UTS/network namespace.
    ///
    /// Equivalent to `linux.sysctl` in OCI config. The key uses dot notation
    /// (e.g. `"net.ipv4.ip_forward"`); it is translated to `/proc/sys/net/ipv4/ip_forward`
    /// and written in pre_exec.
    pub fn with_sysctl(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.sysctl.push((key.into(), value.into()));
        self
    }

    /// Create a device node inside the container.
    ///
    /// Equivalent to `linux.devices` in OCI config. The node is created with
    /// `mknod` in pre_exec after chroot, so `path` is relative to the container root.
    pub fn with_device(mut self, device: DeviceNode) -> Self {
        self.devices.push(device);
        self
    }

    /// Create a symlink inside /dev when it is freshly mounted as a tmpfs.
    ///
    /// Called from OCI `build_command()` to install the OCI-required default symlinks
    /// (/dev/fd, /dev/stdin, /dev/stdout, /dev/stderr, /dev/ptmx).
    /// The symlink is created via `symlink(target, link)` in pre_exec after the /dev
    /// tmpfs is mounted and device nodes are created. Errors are silently ignored.
    pub fn with_dev_symlink<P: Into<PathBuf>>(
        mut self,
        link: P,
        target: impl Into<PathBuf>,
    ) -> Self {
        self.dev_symlinks.push((link.into(), target.into()));
        self
    }

    /// Run `ldconfig <folder>` inside the container's mount namespace in pre_exec,
    /// after chroot/pivot_root but before the user command execs.
    ///
    /// Mirrors the CDI `update-ldcache` hook (see `CdiHook::update_ldcache_folder()`):
    /// driver libraries dropped into `folder` (e.g. by `create-symlinks`) are not
    /// picked up by dlopen-based resolution — Triton, PyTorch's inductor backend,
    /// and anything else that resolves via the ldconfig cache rather than a
    /// hardcoded path — until `/etc/ld.so.cache` is regenerated to include them.
    /// `ldconfig` is resolved from the container's own rootfs, not the host's.
    pub fn with_ldconfig_folder(mut self, folder: impl Into<PathBuf>) -> Self {
        self.ldconfig_folders.push(folder.into());
        self
    }

    /// Raise a capability in the ambient set (PR_CAP_AMBIENT_RAISE).
    ///
    /// `cap_num` is the kernel capability number (0 = CAP_CHOWN, 1 = CAP_DAC_OVERRIDE, …).
    /// Called after `capset()` sets the inheritable/permitted sets, so the cap must already
    /// be in both for this to succeed. Errors are silently ignored (unsupported kernel, etc.).
    pub fn with_ambient_capability(mut self, cap_num: u8) -> Self {
        self.ambient_cap_numbers.push(cap_num);
        self
    }

    /// Set the OOM score adjustment for the container process.
    ///
    /// Written to `/proc/self/oom_score_adj` in pre_exec. Range is -1000 to 1000.
    pub fn with_oom_score_adj(mut self, score: i32) -> Self {
        self.oom_score_adj = Some(score);
        self
    }

    /// Set supplementary group IDs (process.user.additionalGids in OCI spec).
    pub fn with_additional_gids(mut self, gids: &[u32]) -> Self {
        self.additional_gids = gids.to_vec();
        self
    }

    /// Set the process umask (process.user.umask in OCI spec).
    pub fn with_umask(mut self, umask: u32) -> Self {
        self.umask = Some(umask);
        self
    }

    /// Apply a pre-compiled seccomp BPF program instead of a named profile.
    ///
    /// Takes priority over `with_seccomp_default()` / `with_seccomp_profile()`.
    /// Used by the OCI `linux.seccomp` path.
    pub fn with_seccomp_program(mut self, program: seccompiler::BpfProgram) -> Self {
        self.seccomp_program = Some(program);
        self
    }

    /// Override the rootfs mount propagation applied after chroot/pivot_root.
    ///
    /// Pass `MS_SHARED`, `MS_SLAVE`, `MS_PRIVATE`, or `MS_UNBINDABLE` (optionally OR'd
    /// with `MS_REC`). By default pelagos applies `MS_PRIVATE | MS_REC`.
    pub fn with_rootfs_propagation(mut self, flags: libc::c_ulong) -> Self {
        self.rootfs_propagation = Some(flags);
        self
    }

    /// Add a read-write bind mount from a host directory into the container.
    ///
    /// The `source` is an absolute path on the host; `target` is the absolute
    /// path inside the container where it will appear.
    ///
    /// Requires `Namespace::MOUNT` to be set.
    pub fn with_bind_mount<P1, P2>(mut self, source: P1, target: P2) -> Self
    where
        P1: Into<PathBuf>,
        P2: Into<PathBuf>,
    {
        self.bind_mounts.push(BindMount {
            source: source.into(),
            target: target.into(),
            readonly: false,
            recursive_readonly: false,
            propagation: MountPropagation::Private,
        });
        self
    }

    /// Add a read-only bind mount from a host directory into the container.
    ///
    /// Identical to [`Self::with_bind_mount`] but the mount is read-only inside the container.
    pub fn with_bind_mount_ro<P1, P2>(mut self, source: P1, target: P2) -> Self
    where
        P1: Into<PathBuf>,
        P2: Into<PathBuf>,
    {
        self.bind_mounts.push(BindMount {
            source: source.into(),
            target: target.into(),
            readonly: true,
            recursive_readonly: false,
            propagation: MountPropagation::Private,
        });
        self
    }

    /// Add a bind mount with an explicit [`MountPropagation`] mode (#341) and
    /// optional recursive read-only (#356 `recursive_read_only`).
    pub fn with_bind_mount_propagated<P1, P2>(
        mut self,
        source: P1,
        target: P2,
        readonly: bool,
        recursive_readonly: bool,
        propagation: MountPropagation,
    ) -> Self
    where
        P1: Into<PathBuf>,
        P2: Into<PathBuf>,
    {
        self.bind_mounts.push(BindMount {
            source: source.into(),
            target: target.into(),
            readonly,
            recursive_readonly,
            propagation,
        });
        self
    }

    /// Mount a tmpfs filesystem at `target` inside the container.
    ///
    /// `options` are passed directly to the kernel (e.g. `"size=100m,mode=1777"`).
    /// Use an empty string for default options.
    ///
    /// tmpfs mounts are always writable and provide in-memory scratch space even
    /// when the rootfs is read-only.
    ///
    /// Requires `Namespace::MOUNT` to be set.
    pub fn with_tmpfs<P: Into<PathBuf>>(mut self, target: P, options: &str) -> Self {
        self.tmpfs_mounts.push(TmpfsMount {
            target: target.into(),
            options: options.to_string(),
        });
        self
    }

    /// Mount a kernel filesystem (proc, sysfs, devpts, mqueue, cgroup2, …) at `target`.
    ///
    /// Used by the OCI bundle handler to honour arbitrary `mounts` entries from
    /// `config.json`. `flags` should be `MS_*` constants from `libc`; `data` is
    /// passed verbatim to the kernel (e.g. `"newinstance,ptmxmode=0666"` for devpts).
    ///
    /// The mount is performed inside the container's mount namespace, after chroot/pivot_root.
    pub fn with_kernel_mount<P: Into<PathBuf>>(
        mut self,
        fs_type: impl Into<String>,
        source: impl Into<String>,
        target: P,
        flags: libc::c_ulong,
        data: impl Into<String>,
    ) -> Self {
        self.kernel_mounts.push(KernelMount {
            fs_type: fs_type.into(),
            source: source.into(),
            target: target.into(),
            flags,
            data: data.into(),
        });
        self
    }

    /// Add a mount to the OCI-ordered mount list.
    ///
    /// Caller is responsible for also adding to the per-type vector so that
    /// non-OCI code paths still work. In OCI bundle mode, the pre-chroot loop
    /// uses `oci_ordered_mounts` exclusively and skips the per-type loops.
    pub fn with_oci_mount(mut self, entry: OciMountEntry) -> Self {
        self.oci_ordered_mounts.push(entry);
        self
    }

    /// Apply a propagation-only remount to `target` inside the container.
    ///
    /// This performs `mount(NULL, target, NULL, flags, NULL)` after all other mounts,
    /// which sets the mount propagation mode (MS_SHARED, MS_SLAVE, MS_PRIVATE, etc.).
    /// Required by OCI: propagation flags must be a separate mount(2) call.
    pub fn with_propagation_remount<P: Into<PathBuf>>(
        mut self,
        target: P,
        flags: libc::c_ulong,
    ) -> Self {
        self.propagation_mounts.push((target.into(), flags));
        self
    }

    /// Mount a named volume at `target` inside the container.
    ///
    /// This is syntactic sugar for [`Self::with_bind_mount`] using the volume's host path.
    pub fn with_volume<P: Into<PathBuf>>(self, vol: &Volume, target: P) -> Self {
        self.with_bind_mount(vol.path.clone(), target)
    }

    // -----------------------------------------------------------------------
    // Wasm/WASI builder methods
    // -----------------------------------------------------------------------

    /// Select the Wasm runtime to use when executing a `.wasm` module.
    ///
    /// Calling this method forces Wasm execution mode regardless of the binary's
    /// magic bytes. Use `WasmRuntime::Auto` to let pelagos choose (wasmtime
    /// preferred, WasmEdge as fallback).
    pub fn with_wasm_runtime(mut self, runtime: crate::wasm::WasmRuntime) -> Self {
        let cfg = self.wasi_config.get_or_insert_with(Default::default);
        cfg.runtime = runtime;
        self
    }

    /// Set a WASI environment variable that is passed to the Wasm module.
    ///
    /// These supplement (not replace) the process environment set via
    /// [`Command::env`].
    pub fn with_wasi_env(mut self, key: impl Into<String>, val: impl Into<String>) -> Self {
        let cfg = self.wasi_config.get_or_insert_with(Default::default);
        cfg.env.push((key.into(), val.into()));
        self
    }

    /// Preopen a host directory for WASI filesystem access (identity mapping).
    ///
    /// The directory is visible inside the Wasm module at the same path as on
    /// the host.  Use `with_wasi_preopened_dir_mapped` when the host and guest
    /// paths differ.
    pub fn with_wasi_preopened_dir(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        let p = path.into();
        let cfg = self.wasi_config.get_or_insert_with(Default::default);
        cfg.preopened_dirs.push((p.clone(), p));
        self
    }

    /// Preopen a host directory for WASI filesystem access with an explicit guest path.
    ///
    /// `host` is the directory on the host filesystem; `guest` is the path
    /// the Wasm module will see it under.
    pub fn with_wasi_preopened_dir_mapped(
        mut self,
        host: impl Into<std::path::PathBuf>,
        guest: impl Into<std::path::PathBuf>,
    ) -> Self {
        let cfg = self.wasi_config.get_or_insert_with(Default::default);
        cfg.preopened_dirs.push((host.into(), guest.into()));
        self
    }

    // -----------------------------------------------------------------------
    // spawn
    // -----------------------------------------------------------------------

    /// Spawn the child process with configured namespaces and settings.
    ///
    /// This combines namespace creation, chroot, and user pre_exec callbacks
    /// into a single pre_exec hook for std::process::Command.
    pub fn spawn(mut self) -> Result<Child, Error> {
        // --- Wasm fast-path ---
        // If a WASI config was explicitly set, or the program binary starts with
        // the WebAssembly magic bytes, bypass the Linux fork/exec path entirely
        // and delegate to an installed Wasm runtime (wasmtime / wasmedge).
        let wasi_cfg = self.wasi_config.take();
        let prog_path = std::path::PathBuf::from(self.inner.get_program());
        let use_wasm =
            wasi_cfg.is_some() || crate::wasm::is_wasm_binary(&prog_path).unwrap_or(false);
        if use_wasm {
            return self.spawn_wasm_impl(prog_path, wasi_cfg.unwrap_or_default());
        }

        // Privileged mode: all capabilities, no seccomp, /sys mounted read-write.
        if self.privileged {
            // Keep all caps (None = no drop).
            self.capabilities = None;
            // Disable seccomp.
            self.seccomp_profile = None;
            self.seccomp_program = None;
        }

        // Compile seccomp filter in parent process (requires allocation, can't be done in pre_exec)
        let seccomp_filter: Option<seccompiler::BpfProgram> =
            if let Some(prog) = self.seccomp_program.take() {
                Some(prog)
            } else if let Some(profile) = &self.seccomp_profile {
                match profile {
                    SeccompProfile::Docker => {
                        Some(crate::seccomp::docker_default_filter().map_err(Error::Seccomp)?)
                    }
                    SeccompProfile::DockerWithIoUring => {
                        Some(crate::seccomp::docker_iouring_filter().map_err(Error::Seccomp)?)
                    }
                    SeccompProfile::Minimal => {
                        Some(crate::seccomp::minimal_filter().map_err(Error::Seccomp)?)
                    }
                    SeccompProfile::None => None,
                }
            } else {
                None
            };

        // Open namespace files in parent process (can't safely open files in pre_exec)
        // Keep File objects alive so their fds remain valid through spawn
        let join_ns_files: Vec<(File, Namespace)> = self
            .join_namespaces
            .iter()
            .map(|(path, ns)| File::open(path).map(|f| (f, *ns)).map_err(Error::Io))
            .collect::<Result<Vec<_>, _>>()?;

        // Extract raw fds for use in pre_exec
        let join_ns_fds: Vec<(i32, Namespace)> = join_ns_files
            .iter()
            .map(|(f, ns)| (f.as_raw_fd(), *ns))
            .collect();

        // Detect rootless mode (running as non-root) and auto-configure.
        let is_rootless = unsafe { libc::getuid() } != 0;
        // uid 0 is not sufficient on its own: when pelagos runs inside a
        // capability-restricted container (a k8s pod, a nested pelagos
        // container), it is uid 0 but lacks CAP_SYS_ADMIN, so unsharing
        // NS/PID/NET/… directly fails with EPERM/EINVAL.  Treat "uid 0 without
        // CAP_SYS_ADMIN" like rootless and create a user namespace to obtain the
        // capabilities within it.  This is what makes `pelagos build` RUN steps
        // work in-pod (#426).  A normal host root process HAS CAP_SYS_ADMIN, so
        // this leaves the host path (host CRI, integration tests) unchanged.
        let lacks_sys_admin = !has_effective_cap_sys_admin();
        let needs_user_ns = is_rootless || lacks_sys_admin;
        if needs_user_ns && !is_rootless {
            log::info!(
                "uid 0 without CAP_SYS_ADMIN (nested/in-pod) — creating a user \
                 namespace so RUN/container namespaces can be unshared"
            );
        }
        // Don't unshare a new USER namespace if we're joining an existing one
        // (e.g. `pelagos exec` on a rootless container): setns to a sibling
        // user namespace after unshare(CLONE_NEWUSER) returns EINVAL.
        // Also skip if the caller opted out via skip_rootless_user_ns() (exec
        // manages the user-ns join itself inside its pre_exec callback).
        let joining_user_ns = self
            .join_namespaces
            .iter()
            .any(|(_, ns)| *ns == Namespace::USER);
        if needs_user_ns && !joining_user_ns && !self.skip_rootless_user_ns {
            // Pre-flight: catch host configurations that will fail with a
            // confusing EACCES on /proc/self/setgroups and emit a targeted
            // hint instead. Pure UX; bypassed by PELAGOS_SKIP_ROOTLESS_CHECK=1.
            // Only for true rootless (uid ≠ 0), which relies on subordinate-id
            // mappings; the uid-0-without-CAP_SYS_ADMIN case maps 0→0 and needs
            // no /etc/subuid entries.
            if is_rootless {
                crate::rootless_check::check()
                    .map_err(|e| Error::Io(io::Error::other(e.to_string())))?;
            }
            // Unprivileged containers require a user namespace.
            self.namespaces |= Namespace::USER;
            let host_uid = unsafe { libc::getuid() };
            let host_gid = unsafe { libc::getgid() };

            // Try multi-range subordinate UID/GID mapping via newuidmap/newgidmap.
            // Skip if egid ≠ passwd pw_gid (e.g. newgrp shell) — newuidmap/newgidmap
            // reject processes where effective GID doesn't match the passwd primary GID.
            if self.uid_maps.is_empty() {
                if crate::idmap::has_newuidmap()
                    && crate::idmap::has_newgidmap()
                    && crate::idmap::newuidmap_will_work()
                {
                    if let Ok(username) = crate::idmap::current_username() {
                        let uid_ranges = crate::idmap::parse_subid_file(
                            std::path::Path::new("/etc/subuid"),
                            &username,
                            host_uid,
                        )
                        .unwrap_or_default();
                        let gid_ranges = crate::idmap::parse_subid_file(
                            std::path::Path::new("/etc/subgid"),
                            &username,
                            host_gid,
                        )
                        .unwrap_or_default();

                        if !uid_ranges.is_empty() && !gid_ranges.is_empty() {
                            self.uid_maps.push(UidMap {
                                inside: 0,
                                outside: host_uid,
                                count: 1,
                            });
                            self.uid_maps.push(UidMap {
                                inside: 1,
                                outside: uid_ranges[0].start,
                                count: uid_ranges[0].count,
                            });
                            self.gid_maps.push(GidMap {
                                inside: 0,
                                outside: host_gid,
                                count: 1,
                            });
                            self.gid_maps.push(GidMap {
                                inside: 1,
                                outside: gid_ranges[0].start,
                                count: gid_ranges[0].count,
                            });
                            self.use_id_helpers = true;
                            log::info!(
                                "rootless multi-UID: {} subordinate UIDs, {} subordinate GIDs",
                                uid_ranges[0].count,
                                gid_ranges[0].count
                            );
                        }
                    }
                }
                // Fallback map.  Two cases reach here:
                //
                // 1. Nested uid-0 (in-pod, no CAP_SYS_ADMIN — the #426 path).
                //    A single `0→0` map is NOT enough: container image layers own
                //    files as arbitrary uids/gids (rust's `/usr/local/cargo` is
                //    gid 983).  overlayfs copy-up must preserve that ownership onto
                //    the new upper file, and an id that is *unmapped* in the user
                //    namespace cannot be represented — so creating any file beneath
                //    such a directory fails with `EOVERFLOW` (#432; surfaces as
                //    cargo's misleading "failed to acquire package cache lock").
                //    We hold CAP_SETUID/CAP_SETGID here (only CAP_SYS_ADMIN was
                //    dropped), so identity-map the whole id space; the parent
                //    writes the multi-count map (`needs_parent_idmap`).
                //
                // 2. True rootless with no subuid delegation: keep the single-UID
                //    map — an unprivileged process may only map its own id.
                const FULL_ID_RANGE: u32 = u32::MAX; // maps [0, 0xFFFFFFFE]; excludes (id_t)-1
                const CAP_SETGID: u32 = 6;
                const CAP_SETUID: u32 = 7;
                if self.uid_maps.is_empty() {
                    if !is_rootless && has_effective_cap(CAP_SETUID) {
                        self.uid_maps.push(UidMap {
                            inside: 0,
                            outside: 0,
                            count: FULL_ID_RANGE,
                        });
                    } else {
                        self.uid_maps.push(UidMap {
                            inside: 0,
                            outside: host_uid,
                            count: 1,
                        });
                    }
                }
                if self.gid_maps.is_empty() {
                    if !is_rootless && has_effective_cap(CAP_SETGID) {
                        self.gid_maps.push(GidMap {
                            inside: 0,
                            outside: 0,
                            count: FULL_ID_RANGE,
                        });
                    } else {
                        self.gid_maps.push(GidMap {
                            inside: 0,
                            outside: host_gid,
                            count: 1,
                        });
                    }
                }
            }
            // Bridge networking requires root-level capabilities on the host network.
            if self
                .network_config
                .as_ref()
                .is_some_and(|c| c.mode.is_bridge())
            {
                return Err(Error::Io(io::Error::other(
                    "NetworkMode::Bridge requires root; use NetworkMode::Pasta for rootless internet access",
                )));
            }
        }

        // Pasta mode: validate pasta is available and auto-add NET namespace.
        let is_pasta = self
            .network_config
            .as_ref()
            .is_some_and(|c| c.mode == crate::network::NetworkMode::Pasta);
        if is_pasta {
            if !crate::network::is_pasta_available() {
                return Err(Error::Io(io::Error::other(
                    "NetworkMode::Pasta requires pasta — install from https://passt.top",
                )));
            }
            self.namespaces |= Namespace::NET;
        }

        // pivot_root(2) requires a private mount namespace.  Auto-add it when a
        // rootfs is configured — this matches runc's behavior (runc always creates
        // a private mount namespace when rootfs is set, regardless of config.json).
        // MUST come before the namespaces variable is captured below.
        if self.chroot_dir.is_some() {
            self.namespaces |= Namespace::MOUNT;
        }

        // Generate a unique put_old name for pivot_root now, in the parent process,
        // before any fork or PID-namespace changes.  Using the parent PID + a
        // per-process counter guarantees uniqueness even when many parallel
        // containers share the same rootfs directory.  getpid() inside a PID-ns
        // grandchild returns 1, so the name MUST be generated here, not in do_pivot_root.
        let pivot_put_old_name: Option<String> = if self.chroot_dir.is_some() {
            let n = PIVOT_ROOT_COUNTER.fetch_add(1, Ordering::Relaxed);
            Some(format!(
                ".pivot_root_old_{}_{}",
                unsafe { libc::getpid() },
                n
            ))
        } else {
            None
        };

        // Collect configuration to move into pre_exec closure
        let namespaces = self.namespaces;
        let chroot_dir = self.chroot_dir.clone();
        let user_pre_exec = self.pre_exec.take();
        let uid_maps = self.uid_maps.clone();
        let gid_maps = self.gid_maps.clone();
        let uid = self.uid;
        let gid = self.gid;
        let mount_proc = self.mount_proc;
        let mount_sys = self.mount_sys;
        let mount_dev = self.mount_dev;
        let mount_run = self.mount_run;
        let capabilities = self.capabilities;
        let rlimits = self.rlimits.clone();
        let no_new_privileges = self.no_new_privileges;
        let readonly_rootfs = self.readonly_rootfs;
        let masked_paths = self.masked_paths.clone();
        let readonly_paths = self.readonly_paths.clone();
        let sysctl = self.sysctl.clone();
        let devices = self.devices.clone();
        let dev_symlinks = self.dev_symlinks.clone();
        let ldconfig_folders = self.ldconfig_folders.clone();
        let ambient_cap_numbers = self.ambient_cap_numbers.clone();
        let oom_score_adj = self.oom_score_adj;
        let additional_gids = self.additional_gids.clone();
        let umask_val = self.umask;
        let landlock_rules = self.landlock_rules.clone();
        // Capture whether stdin should be /dev/null so pre_exec can re-assert
        // it explicitly.  In some host environments (e.g. vsock-invoked builds
        // on pelagos-mac) pelagos's own stderr fd 2 can alias the container's
        // stdin fd through a dup2 ordering quirk in Command setup.  Explicitly
        // opening /dev/null and dup2-ing it to fd 0 at the start of pre_exec
        // (from the HOST filesystem, before pivot_root) closes this window.
        let null_stdin = matches!(self.stdio_in, Stdio::Null);
        let privileged = self.privileged;
        // MAC: only activate AppArmor / SELinux if the respective LSM is running.
        // Checked in the parent so we can use is_apparmor_enabled() / is_selinux_enabled()
        // (which allocate) rather than deferring the check to the async-signal-safe pre_exec.
        let apparmor_profile: Option<String> = self
            .apparmor_profile
            .clone()
            .filter(|_| crate::mac::is_apparmor_enabled());
        let selinux_label: Option<String> = self
            .selinux_label
            .clone()
            .filter(|_| crate::mac::is_selinux_enabled());
        let mut bind_mounts = self.bind_mounts.clone();
        // #444 / #452 / #455: inject /sys/fs/cgroup so statfs("/sys/fs/cgroup") works inside
        // the container (needed by runc's IsCgroup2UnifiedMode and virt-launcher's
        // GetPodCPUSet). Privileged containers get RW; non-privileged get READ-ONLY
        // so libvirt/virtqemud sees EROFS when attempting to write cgroup.procs and
        // skips host-level cgroup placement gracefully (#453).
        // Skipped when CAP_SYS_ADMIN is absent (nested/in-pod builds): inside a
        // user namespace you cannot bind-mount the host cgroup hierarchy — EPERM.
        //
        // When mount_sys is true we mount a fresh sysfs at /sys AFTER pivot_root.
        // A pre-pivot cgroupfs bind at /sys/fs/cgroup ends up shadowed by sysfs
        // (path traversal through /sys enters sysfs and finds sysfs's own fs/cgroup/
        // virtual node instead of the cgroupfs mount).  In that case we defer the
        // bind to post-sysfs, using an O_PATH fd opened just before pivot_root to
        // survive the root switch (#455).
        let inject_cgroup_after_sysfs = self.chroot_dir.is_some()
            && !lacks_sys_admin
            && self.mount_sys
            && std::path::Path::new("/sys/fs/cgroup").exists();
        if self.chroot_dir.is_some()
            && !lacks_sys_admin
            && !self.mount_sys
            && std::path::Path::new("/sys/fs/cgroup").exists()
        {
            let cgroup_target = std::path::PathBuf::from("/sys/fs/cgroup");
            if !bind_mounts.iter().any(|bm| bm.target == cgroup_target) {
                bind_mounts.push(BindMount {
                    source: std::path::PathBuf::from("/sys/fs/cgroup"),
                    target: cgroup_target,
                    readonly: !self.privileged,
                    recursive_readonly: false,
                    propagation: MountPropagation::Private,
                });
            }
        }
        let tmpfs_mounts = self.tmpfs_mounts.clone();
        let kernel_mounts = self.kernel_mounts.clone();
        let propagation_mounts = self.propagation_mounts.clone();
        let rootfs_propagation = self.rootfs_propagation;
        let hostname = self.hostname.clone();
        let use_id_helpers = self.use_id_helpers;
        // When root creates a user namespace with explicit uid/gid maps, the child
        // cannot write /proc/self/uid_map after unshare(CLONE_NEWUSER) because it
        // loses CAP_SETUID in the parent user namespace.  The parent process must
        // write the maps (same mechanism as use_id_helpers but writing directly).
        let needs_parent_idmap = !is_rootless
            && namespaces.contains(Namespace::USER)
            && (!uid_maps.is_empty() || !gid_maps.is_empty());
        // Loopback/Pasta mode: bring up lo inside pre_exec (after unshare(NEWNET)).
        // Bridge mode uses setns instead — lo is configured by setup_bridge_network.
        let bring_up_loopback = self.network_config.as_ref().is_some_and(|c| {
            c.mode == crate::network::NetworkMode::Loopback
                || c.mode == crate::network::NetworkMode::Pasta
        });
        let bridge_network_name: Option<String> = self
            .network_config
            .as_ref()
            .and_then(|c| c.mode.bridge_network_name().map(|s| s.to_owned()));
        // Bridge mode: create and fully configure the named netns BEFORE fork.
        // The child's pre_exec will join it via setns — no race whatsoever.
        let bridge_network: Option<crate::network::NetworkSetup> =
            if let Some(ref net_name) = bridge_network_name {
                let ns_name = crate::network::generate_ns_name();
                Some(
                    crate::network::setup_bridge_network(
                        &ns_name,
                        net_name,
                        self.nat,
                        self.port_forwards.clone(),
                    )
                    .map_err(Error::Io)?,
                )
            } else {
                None
            };
        // Pre-allocate the netns path CString so pre_exec can open it without allocating.
        let bridge_ns_path: Option<std::ffi::CString> = bridge_network
            .as_ref()
            .map(|n| std::ffi::CString::new(format!("/run/netns/{}", n.ns_name)).unwrap());

        // Attach additional bridge networks to the same netns (secondary interfaces).
        let mut secondary_networks: Vec<crate::network::NetworkSetup> = Vec::new();
        if let Some(ref primary) = bridge_network {
            for (i, net_name) in self.additional_networks.iter().enumerate() {
                let iface = format!("eth{}", i + 1);
                secondary_networks.push(
                    crate::network::attach_network_to_netns(&primary.ns_name, net_name, &iface)
                        .map_err(Error::Io)?,
                );
            }
        }

        // Validate overlay prerequisites before fork.
        if self.overlay.is_some() && !self.namespaces.contains(Namespace::MOUNT) {
            return Err(Error::Io(io::Error::other(
                "with_overlay requires Namespace::MOUNT",
            )));
        }
        if self.overlay.is_some() && self.chroot_dir.is_none() {
            return Err(Error::Io(io::Error::other(
                "with_overlay requires with_chroot",
            )));
        }

        // Create the overlay merged dir before fork. The actual mount happens in
        // pre_exec (after unshare(NEWNS)), but the directory must exist first.
        // When upper/work are empty (image-layer mode), auto-create them as siblings of merged.
        let overlay_merged_dir: Option<PathBuf> = if let Some(ref mut ov) = self.overlay {
            let pid = unsafe { libc::getpid() };
            let n = OVERLAY_COUNTER.fetch_add(1, Ordering::Relaxed);
            let base = crate::paths::overlay_scratch_base(pid, n, self.overlay_tmpfs);
            let merged = base.join("merged");
            std::fs::create_dir_all(&merged).map_err(Error::Io)?;
            // Auto-create ephemeral upper/work for image-layer mode.
            // Directories are 0755 so that after setuid() to a non-root UID
            // the overlay merged view remains accessible (the kernel checks
            // upper/work dir permissions against the caller's fsuid).
            if ov.upper_dir.as_os_str().is_empty() {
                let upper = base.join("upper");
                let work = base.join("work");
                std::fs::create_dir_all(&upper).map_err(Error::Io)?;
                std::fs::create_dir_all(&work).map_err(Error::Io)?;
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o755));
                let _ = std::fs::set_permissions(&upper, std::fs::Permissions::from_mode(0o755));
                let _ = std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o755));
                let _ = std::fs::set_permissions(&merged, std::fs::Permissions::from_mode(0o755));
                ov.upper_dir = upper;
                ov.work_dir = work;
                // For pasta containers: pre-seed the overlay upper dir with the host CA cert
                // as a plain file.  A bind-mount (the non-overlay fallback) would cause EBUSY
                // when apt's post-install hook runs `update-ca-certificates`, which renames a
                // .crt.new file onto the bind-mount target.  A plain file in the upper dir can
                // be freely renamed over by the container.
                if is_pasta && std::path::Path::new(HOST_CA_CERT).exists() {
                    let cert_dir = ov.upper_dir.join("etc/ssl/certs");
                    if std::fs::create_dir_all(&cert_dir).is_ok() {
                        let _ = std::fs::copy(HOST_CA_CERT, cert_dir.join("ca-certificates.crt"));
                    }
                }
            }
            Some(merged)
        } else {
            None
        };

        // Pre-allocate CStrings for the overlay mount (lower, upper, work, merged).
        // Must be done in the parent — no allocation allowed in pre_exec.
        let mut overlay_cstrings: Option<(
            std::ffi::CString,
            std::ffi::CString,
            std::ffi::CString,
            std::ffi::CString,
        )> = match (&self.overlay, &overlay_merged_dir) {
            (Some(ov), Some(merged)) => {
                use std::os::unix::ffi::OsStrExt as _;
                // Build lowerdir: use lower_dirs if present, else chroot_dir.
                let lower_str = if !ov.lower_dirs.is_empty() {
                    ov.lower_dirs
                        .iter()
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join(":")
                } else {
                    self.chroot_dir
                        .as_ref()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned()
                };
                let cstrings = (
                    std::ffi::CString::new(lower_str.as_bytes()).unwrap(),
                    std::ffi::CString::new(ov.upper_dir.as_os_str().as_bytes()).unwrap(),
                    std::ffi::CString::new(ov.work_dir.as_os_str().as_bytes()).unwrap(),
                    std::ffi::CString::new(merged.as_os_str().as_bytes()).unwrap(),
                );
                log::debug!(
                    "overlay config: lowerdir={} upperdir={} workdir={} merged={}",
                    cstrings.0.to_string_lossy(),
                    cstrings.1.to_string_lossy(),
                    cstrings.2.to_string_lossy(),
                    cstrings.3.to_string_lossy(),
                );
                // Verify each lower dir exists before fork so the error is clear.
                for lower_path in &ov.lower_dirs {
                    if !lower_path.is_dir() {
                        return Err(Error::Io(io::Error::other(format!(
                            "overlay lowerdir does not exist: {}",
                            lower_path.display()
                        ))));
                    }
                }
                Some(cstrings)
            }
            _ => None,
        };

        // Overlay backend selection: native kernel overlayfs vs fuse-overlayfs.
        let mut fuse_overlay_child: Option<std::process::Child> = None;
        let mut fuse_overlay_merged: Option<PathBuf> = None;
        let use_fuse_overlay: bool;
        // Pre-built fuse-overlayfs option string for rootless inline launch (in pre_exec).
        // None in all other cases.
        let fuse_overlay_opts_c: Option<std::ffi::CString>;
        if is_rootless && self.overlay.is_some() {
            // #522: with only a single 1:1 uid/gid map (no subordinate range —
            // `use_id_helpers` false), any lower-layer file NOT owned by our own
            // uid/gid is unrepresentable in the user namespace. Native kernel
            // overlayfs's copy-up path fails to preserve such unmapped ownership
            // and returns EOVERFLOW (same mechanism already documented for the
            // nested-build case, #432 — just triggered here by ordinary
            // multi-owner image content, e.g. apt-installed files in real base
            // images). fuse-overlayfs's squash_to_uid/gid=0 presents every
            // lower-layer file as owned by 0, sidestepping the mapping problem
            // entirely, so prefer it whenever we lack a real subordinate range.
            let single_id_map = !use_id_helpers;
            if !single_id_map && native_rootless_overlay_supported() {
                log::debug!("rootless overlay: using native overlay+userxattr");
                use_fuse_overlay = false;
                fuse_overlay_opts_c = None;
            } else if is_fuse_overlayfs_available() {
                log::info!(
                    "rootless overlay: mounting fuse-overlayfs inline in container namespace"
                );
                use_fuse_overlay = true;
                // Build the opts CString now (no heap alloc allowed in pre_exec).
                if let Some((lower, upper, work, _merged)) = &overlay_cstrings {
                    let opts_str = format!(
                        "lowerdir={},upperdir={},workdir={},squash_to_uid=0,squash_to_gid=0,allow_other",
                        lower.to_string_lossy(),
                        upper.to_string_lossy(),
                        work.to_string_lossy(),
                    );
                    fuse_overlay_opts_c = std::ffi::CString::new(opts_str.as_bytes()).ok();
                } else {
                    fuse_overlay_opts_c = None;
                }
            } else if native_rootless_overlay_supported() {
                log::warn!(
                    "rootless overlay: no subordinate uid/gid range and fuse-overlayfs is \
                     unavailable — falling back to native overlay+userxattr; files owned by \
                     uids/gids other than ours in image layers may fail with EOVERFLOW on \
                     copy-up (#522); install fuse-overlayfs for full compatibility"
                );
                use_fuse_overlay = false;
                fuse_overlay_opts_c = None;
            } else {
                return Err(Error::Io(io::Error::other(
                    "rootless overlay requires kernel 5.11+ or fuse-overlayfs; \
                     install fuse-overlayfs or run as root",
                )));
            }
        } else {
            // Root (privileged) mode with overlay: prefer native kernel overlayfs.
            // Fall back to fuse-overlayfs when CONFIG_OVERLAY_FS is not compiled in
            // (common on generic/cloud/VM kernels).  Probe before forking so we can
            // surface a clear error rather than a cryptic EINVAL from inside the child.
            fuse_overlay_opts_c = None;
            if self.overlay.is_some() && !kernel_supports_overlayfs() {
                if is_fuse_overlayfs_available() {
                    log::info!(
                        "overlay: kernel overlayfs unavailable (root) — falling back to fuse-overlayfs"
                    );
                    if let (Some(ov), Some(merged)) = (&self.overlay, &overlay_merged_dir) {
                        let lower_str = if !ov.lower_dirs.is_empty() {
                            ov.lower_dirs
                                .iter()
                                .map(|p| p.to_string_lossy().into_owned())
                                .collect::<Vec<_>>()
                                .join(":")
                        } else {
                            self.chroot_dir
                                .as_ref()
                                .unwrap()
                                .to_string_lossy()
                                .into_owned()
                        };
                        let child = spawn_fuse_overlayfs(
                            &lower_str,
                            &ov.upper_dir,
                            &ov.work_dir,
                            merged,
                            false,
                        )
                        .map_err(Error::Io)?;
                        fuse_overlay_merged = Some(merged.clone());
                        fuse_overlay_child = Some(child);
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                    use_fuse_overlay = true;
                } else {
                    return Err(Error::Io(io::Error::other(
                        "kernel does not support overlayfs (CONFIG_OVERLAY_FS not compiled in) \
                         and fuse-overlayfs is not installed; \
                         install fuse-overlayfs: sudo apt-get install fuse-overlayfs",
                    )));
                }
            } else {
                if self.overlay.is_some() {
                    log::debug!("overlay: root mode — using native kernel overlayfs");
                }
                use_fuse_overlay = false;
            }
        }

        // Mount native overlayfs in the HOST mount namespace (#451).
        //
        // Previously the overlay mount was created inside pre_exec — after
        // unshare(CLONE_NEWNS) — making it invisible to the host.  Tools like
        // KubeVirt's virt-handler inspect /proc/1/mountinfo to locate container
        // rootfs paths; without a host-namespace mount they fail with "no mount
        // containing / found in the mount namespace of pid 1".
        //
        // Fix: mount here (parent, host namespace) so the overlay is visible in
        // /proc/1/mountinfo.  After fork + unshare(CLONE_NEWNS), the child
        // inherits a copy; pre_exec skips the redundant mount and proceeds
        // directly to pivot_root.  Cleanup calls umount2(MNT_DETACH).
        //
        // Excluded: fuse-overlayfs (mounted by parent fuse child or inline in
        // container namespace), rootless native overlay, and any spawn where the
        // caller lacks CAP_SYS_ADMIN (e.g. uid-0 nested/in-pod builds, #426).
        // In that last case pelagos automatically creates a user namespace so the
        // overlay is mounted inside pre_exec after unshare(CLONE_NEWUSER) where
        // the new userns provides the required CAP_SYS_ADMIN — attempting the
        // mount here in the parent would fail EPERM.
        // The kernel overlay's mount options must fit one page; with many image layers
        // the lowerdir list does not (#612), so mount through short symlink aliases.
        // fuse-overlayfs takes its options on the command line and has no such limit.
        let mut overlay_alias_dir: Option<PathBuf> = None;
        if !use_fuse_overlay {
            if let (Some(ov), Some(merged), Some(cs)) = (
                &self.overlay,
                &overlay_merged_dir,
                overlay_cstrings.as_mut(),
            ) {
                if !ov.lower_dirs.is_empty() {
                    let alias = overlay_alias_dir_for(merged);
                    let aliased = alias_long_overlay_lowers(
                        &ov.lower_dirs,
                        &ov.upper_dir,
                        &ov.work_dir,
                        &alias,
                    )
                    .map_err(|e| {
                        // Nothing was started: do not leave the scratch dirs created
                        // above behind (an image with too many layers lands here).
                        if let Some(base) = merged.parent() {
                            let _ = crate::paths::guarded_remove_dir_all(base);
                        }
                        Error::Io(e)
                    })?;
                    if let Some(joined) = aliased {
                        log::debug!(
                            "overlay: {} layers; mounting through short aliases in {}",
                            ov.lower_dirs.len(),
                            alias.display()
                        );
                        cs.0 = std::ffi::CString::new(joined.as_bytes()).map_err(|e| {
                            Error::Io(io::Error::other(format!("overlay lowerdir nul: {e}")))
                        })?;
                        overlay_alias_dir = Some(alias);
                    }
                }
            }
        }

        let native_overlay_host_mounted =
            if !use_fuse_overlay && !is_rootless && !lacks_sys_admin && self.overlay.is_some() {
                match &overlay_cstrings {
                    Some((lower, upper, work, merged)) => {
                        let opts = format!(
                            "lowerdir={},upperdir={},workdir={},metacopy=off",
                            lower.to_string_lossy(),
                            upper.to_string_lossy(),
                            work.to_string_lossy(),
                        );
                        let opts_c = std::ffi::CString::new(opts.as_bytes()).map_err(|e| {
                            Error::Io(io::Error::other(format!("overlay opts nul: {}", e)))
                        })?;
                        let ov_type = c"overlay";
                        let ret = unsafe {
                            libc::mount(
                                ov_type.as_ptr(),
                                merged.as_ptr(),
                                ov_type.as_ptr(),
                                0,
                                opts_c.as_ptr() as *const libc::c_void,
                            )
                        };
                        if ret != 0 {
                            return Err(Error::Io(io::Error::other(format!(
                                "mount overlay in host namespace: {}",
                                io::Error::last_os_error()
                            ))));
                        }
                        true
                    }
                    None => false,
                }
            } else {
                false
            };

        // Collect OCI sync fds (captured by value — i32 is Copy).
        let oci_sync = self.oci_sync;
        let pty_slave = self.pty_slave;
        let container_cwd = self.container_cwd.clone();

        // DNS: auto-inject bridge gateway IP(s) as primary nameservers for the
        // embedded DNS daemon, then append user-specified --dns servers as fallback.
        let mut auto_dns: Vec<String> = Vec::new();
        if let Some(ref net) = bridge_network {
            if let Ok(net_def) = crate::network::load_network_def(&net.network_name) {
                auto_dns.push(net_def.gateway.to_string());
            }
        }
        for sec in &secondary_networks {
            if let Ok(net_def) = crate::network::load_network_def(&sec.network_name) {
                let gw = net_def.gateway.to_string();
                if !auto_dns.contains(&gw) {
                    auto_dns.push(gw);
                }
            }
        }
        // Pasta mode: inject the host's real upstream DNS servers.
        // The container has its own netns; loopback addresses (127.x, ::1) like
        // systemd-resolved's stub at 127.0.0.53 are unreachable from inside it.
        // We read the actual upstream servers from /run/systemd/resolve/resolv.conf
        // (which bypasses the stub) and fall back to /etc/resolv.conf, filtering
        // out any loopback addresses.
        if is_pasta && self.dns_servers.is_empty() {
            for server in host_upstream_dns() {
                if !auto_dns.contains(&server) {
                    auto_dns.push(server);
                }
            }
        }
        // Auto-inject host DNS for isolated containers with no explicit DNS config.
        // Mirrors Docker's behaviour: read the host's resolv.conf at container start,
        // filter loopback addresses (127.x / ::1 are unreachable from the container's
        // netns), and write the result to a per-container temp file that is bind-mounted
        // read-write inside the container's private MOUNT namespace.
        //
        // This is strictly safer than bind-mounting the host file directly:
        //   - Writes inside the container go to the temp copy, not the host file.
        //   - No shared mutable state between containers.
        //   - Loopback stub resolvers (systemd-resolved 127.0.0.53) are filtered out.
        if auto_dns.is_empty()
            && self.dns_servers.is_empty()
            && self.namespaces.contains(Namespace::MOUNT)
            && self.chroot_dir.is_some()
        {
            for server in host_upstream_dns() {
                if !auto_dns.contains(&server) {
                    auto_dns.push(server);
                }
            }
        }
        // Append user-specified DNS servers as fallback.
        auto_dns.extend(self.dns_servers.iter().cloned());

        // DNS: write nameservers to a per-container temp file; bind-mount into container.
        // Requires Namespace::MOUNT so the bind mount stays in the container's private namespace.
        if !auto_dns.is_empty() {
            if !self.namespaces.contains(Namespace::MOUNT) {
                return Err(Error::Io(io::Error::other(
                    "with_dns requires Namespace::MOUNT",
                )));
            }
            if self.chroot_dir.is_none() {
                return Err(Error::Io(io::Error::other("with_dns requires with_chroot")));
            }
        }
        let dns_temp_dir: Option<PathBuf> = if !auto_dns.is_empty() {
            let pid = unsafe { libc::getpid() };
            let n = DNS_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = crate::paths::dns_dir(pid, n);
            std::fs::create_dir_all(&dir).map_err(Error::Io)?;
            let mut content = String::new();
            for s in &auto_dns {
                content.push_str("nameserver ");
                content.push_str(s);
                content.push('\n');
            }
            if !self.dns_searches.is_empty() {
                content.push_str("search ");
                content.push_str(&self.dns_searches.join(" "));
                content.push('\n');
            }
            if !self.dns_options.is_empty() {
                content.push_str("options ");
                content.push_str(&self.dns_options.join(" "));
                content.push('\n');
            }
            std::fs::write(dir.join("resolv.conf"), content).map_err(Error::Io)?;
            Some(dir)
        } else {
            None
        };
        // Pre-allocate the CString for the temp resolv.conf path (used in pre_exec).
        // For native-overlay containers: pre-seed resolv.conf as a plain file in the overlay
        // upper dir (same pattern as the CA cert pre-seeding, issue #112).  Bind-mounting a
        // tmpfs file onto an overlayfs path returns EINVAL in user namespaces.  If pre-seeding
        // succeeds we set dns_temp_file_cstring to None so the bind-mount step is skipped.
        let dns_temp_file_cstring: Option<std::ffi::CString> = if let Some(ref dir) = dns_temp_dir {
            use std::os::unix::ffi::OsStrExt as _;
            let cstring =
                std::ffi::CString::new(dir.join("resolv.conf").as_os_str().as_bytes()).unwrap();
            // Try to pre-seed into the overlay upper dir (if one has been configured).
            let preseeded = if let Some(ref ov) = self.overlay {
                if !ov.upper_dir.as_os_str().is_empty() {
                    let etc_dir = ov.upper_dir.join("etc");
                    std::fs::create_dir_all(&etc_dir).is_ok()
                        && std::fs::copy(dir.join("resolv.conf"), etc_dir.join("resolv.conf"))
                            .is_ok()
                } else {
                    false
                }
            } else {
                false
            };
            if preseeded {
                None // bind-mount in pre_exec not needed
            } else {
                Some(cstring) // no overlay or pre-seed failed — fall back to bind-mount
            }
        } else {
            None
        };

        // Pasta containers need CA certs for HTTPS. Alpine base images don't include them.
        // Bind-mount the host's trust store read-only into the container so wget/curl/etc
        // can verify TLS certificates without any image changes.
        let pasta_ca_cert_cstring: Option<std::ffi::CString> = if is_pasta
            && self.namespaces.contains(Namespace::MOUNT)
            && self.chroot_dir.is_some()
            && std::path::Path::new(HOST_CA_CERT).exists()
        {
            use std::os::unix::ffi::OsStrExt as _;
            Some(
                std::ffi::CString::new(std::path::Path::new(HOST_CA_CERT).as_os_str().as_bytes())
                    .unwrap(),
            )
        } else {
            None
        };

        // Links: resolve container names → IPs and write /etc/hosts temp file.
        if !self.links.is_empty() {
            if !self.namespaces.contains(Namespace::MOUNT) {
                return Err(Error::Io(io::Error::other(
                    "with_link requires Namespace::MOUNT",
                )));
            }
            if self.chroot_dir.is_none() {
                return Err(Error::Io(io::Error::other(
                    "with_link requires with_chroot",
                )));
            }
        }
        // Collect this container's network names for smart link resolution.
        let my_networks: Vec<String> = {
            let mut nets = Vec::new();
            if let Some(ref name) = bridge_network_name {
                nets.push(name.clone());
            }
            for name in &self.additional_networks {
                nets.push(name.clone());
            }
            nets
        };
        // Always create /etc/hosts when MOUNT namespace + chroot is active.
        // Docker always provides this file so that getaddrinfo("localhost") works
        // without mDNS or any other resolver being present in the container.
        // Links (container-name → IP) are appended after the localhost block.
        let hosts_temp_dir: Option<PathBuf> =
            if self.namespaces.contains(Namespace::MOUNT) && self.chroot_dir.is_some() {
                let pid = unsafe { libc::getpid() };
                let n = HOSTS_COUNTER.fetch_add(1, Ordering::Relaxed);
                let dir = crate::paths::hosts_dir(pid, n);
                std::fs::create_dir_all(&dir).map_err(Error::Io)?;
                // Docker-compatible localhost block.
                let mut content = String::from(
                    "127.0.0.1\tlocalhost\n\
                     ::1\t\tlocalhost ip6-localhost ip6-loopback\n\
                     fe00::0\tip6-localnet\n",
                );
                // If a hostname is set, add a 127.0.1.1 alias (mirrors Docker).
                if let Some(ref h) = hostname {
                    content.push_str(&format!("127.0.1.1\t{}\n", h));
                }
                for (container_name, alias) in &self.links {
                    // Try to resolve on a shared network first, fall back to any IP.
                    let ip = resolve_container_ip_on_shared_network(container_name, &my_networks)
                        .or_else(|_| resolve_container_ip(container_name))
                        .map_err(Error::Io)?;
                    if alias == container_name {
                        content.push_str(&format!("{}\t{}\n", ip, alias));
                    } else {
                        content.push_str(&format!("{}\t{}\t{}\n", ip, alias, container_name));
                    }
                }
                std::fs::write(dir.join("hosts"), content).map_err(Error::Io)?;
                Some(dir)
            } else {
                None
            };
        // Pre-allocate the CString for the temp hosts path (used in pre_exec).
        // For native-overlay containers: pre-seed hosts as a plain file in the overlay
        // upper dir (same pattern as resolv.conf and the CA cert, issue #112).  Bind-mounting a
        // tmpfs file onto an overlayfs path returns EINVAL in user namespaces.  If pre-seeding
        // succeeds we set hosts_temp_file_cstring to None so the bind-mount step is skipped.
        let hosts_temp_file_cstring: Option<std::ffi::CString> = if let Some(ref dir) =
            hosts_temp_dir
        {
            use std::os::unix::ffi::OsStrExt as _;
            let cstring = std::ffi::CString::new(dir.join("hosts").as_os_str().as_bytes()).unwrap();
            let preseeded = if let Some(ref ov) = self.overlay {
                if !ov.upper_dir.as_os_str().is_empty() {
                    let etc_dir = ov.upper_dir.join("etc");
                    std::fs::create_dir_all(&etc_dir).is_ok()
                        && std::fs::copy(dir.join("hosts"), etc_dir.join("hosts")).is_ok()
                } else {
                    false
                }
            } else {
                false
            };
            if preseeded {
                None // bind-mount in pre_exec not needed
            } else {
                Some(cstring) // no overlay or pre-seed failed — fall back to bind-mount
            }
        } else {
            None
        };

        // #522: under rootless native-overlay+userxattr (even with a full
        // subordinate uid/gid range), the kernel's copy-up of a lower-layer
        // path that has not yet been materialized into the upper dir can
        // fail with EOVERFLOW on `mkdirat`/`openat` inside pre_exec (root
        // cause not fully understood on the kernel/overlayfs side). The
        // /etc/hosts and /etc/resolv.conf pre-seeding above already
        // sidesteps this by writing directly into the upper dir on the host
        // filesystem before the overlay is even mounted (originally to work
        // around a DIFFERENT bug — EINVAL bind-mounting a tmpfs file onto
        // overlayfs — but it happens to avoid the copy-up path entirely,
        // which is how this fix was found). Apply the same technique to
        // every bind-mount target: pre-create the needed parent directory
        // (and, for file-target binds, an empty placeholder file) directly
        // in the upper dir before fork, so the kernel never has to copy up
        // that path. Symlinks in the path (e.g. `/lib` -> `usr/lib`) must be
        // resolved against ALL lower layers, not just the topmost one —
        // resolve_mount_target_in_layers() handles that.
        if is_rootless {
            if let Some(ref ov) = self.overlay {
                let layer_roots: Vec<&std::path::Path> = if !ov.lower_dirs.is_empty() {
                    ov.lower_dirs.iter().map(|p| p.as_path()).collect()
                } else {
                    self.chroot_dir.as_deref().into_iter().collect()
                };
                if let Some(&lower_base) = layer_roots.first() {
                    for bm in &bind_mounts {
                        let resolved_target =
                            resolve_mount_target_in_layers(&layer_roots, &bm.target);
                        let Ok(rel) = resolved_target.strip_prefix(lower_base) else {
                            continue;
                        };
                        let upper_target = ov.upper_dir.join(rel);
                        let source_is_dir = !bm.source.exists() || bm.source.is_dir();
                        if source_is_dir {
                            let _ = std::fs::create_dir_all(&upper_target);
                        } else if let Some(parent) = upper_target.parent() {
                            if std::fs::create_dir_all(parent).is_ok() && !upper_target.exists() {
                                let _ = std::fs::File::create(&upper_target);
                            }
                        }
                    }
                }
                // do_pivot_root() creates its own bookkeeping directory
                // (put_old_name, e.g. ".pivot_root_old_<pid>_<n>") directly
                // under the merged root — not part of bind_mounts, so the
                // loop above never touches it, but it hits the exact same
                // copy-up EOVERFLOW for the same reason. Pre-seed it too.
                if let Some(ref put_old_name) = pivot_put_old_name {
                    let _ = std::fs::create_dir_all(ov.upper_dir.join(put_old_name));
                }
            }
        }

        // Create idmap sync pipes before the pre_exec closure so it can capture the FDs.
        // (ready_w, done_r) go into the child closure; (ready_r, done_w) stay for the parent thread.
        let (idmap_ready_w, idmap_done_r, idmap_ready_r, idmap_done_w) =
            if use_id_helpers || needs_parent_idmap {
                let mut ready_fds = [0i32; 2];
                let mut done_fds = [0i32; 2];
                if unsafe { libc::pipe(ready_fds.as_mut_ptr()) } != 0
                    || unsafe { libc::pipe(done_fds.as_mut_ptr()) } != 0
                {
                    return Err(Error::Io(io::Error::last_os_error()));
                }
                (ready_fds[1], done_fds[0], ready_fds[0], done_fds[1])
            } else {
                (-1, -1, -1, -1)
            };

        // Create pasta sync pipes before the pre_exec closure, same shape as the
        // idmap pipes above: the child announces its own pid once its NET/USER
        // namespaces are set up (but *before* the PID-namespace double-fork that
        // would spawn the eventual command process), then blocks until the
        // parent's helper thread has finished handing that pid to `pasta` and
        // signals go-ahead.
        //
        // This replaces an earlier approach of a plain `kill(pid, SIGSTOP)` from
        // the parent *after* `self.inner.spawn()` returns: `std::process::Command`
        // only returns once the child has actually exec'd (its internal CLOEXEC
        // status pipe only closes on exec or error), so by the time the parent
        // could look up and signal the pid, a fast-exiting command (e.g. `true`)
        // could already be gone — the double-forked intermediate reaps it and
        // exits within milliseconds under Namespace::PID (#526). Racing a signal
        // after the fact can't close that window; blocking the child *before* it
        // ever reaches exec, using the same pre-spawn background-thread pattern
        // as the idmap handshake above, can — the child simply never proceeds to
        // exec until the parent has already succeeded.
        let (pasta_pid_w, pasta_go_r, pasta_pid_r, pasta_go_w) = if is_pasta {
            let mut pid_fds = [0i32; 2];
            let mut go_fds = [0i32; 2];
            if unsafe { libc::pipe(pid_fds.as_mut_ptr()) } != 0
                || unsafe { libc::pipe(go_fds.as_mut_ptr()) } != 0
            {
                return Err(Error::Io(io::Error::last_os_error()));
            }
            (pid_fds[1], go_fds[0], pid_fds[0], go_fds[1])
        } else {
            (-1, -1, -1, -1)
        };

        // Pre-compile user_notif BPF filter and create socketpair for fd transfer.
        // Done in parent (pre-fork) because BPF compilation requires allocation.
        let user_notif_handler = self.user_notif_handler.take();
        let (user_notif_bpf, notif_parent_sock, notif_child_sock): (
            Vec<libc::sock_filter>,
            i32,
            i32,
        ) = if user_notif_handler.is_some() && !self.user_notif_syscalls.is_empty() {
            let bpf = crate::notif::build_user_notif_bpf(&self.user_notif_syscalls);
            let mut sv = [-1i32; 2];
            if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sv.as_mut_ptr()) }
                != 0
            {
                return Err(Error::Io(io::Error::last_os_error()));
            }
            (bpf, sv[0], sv[1])
        } else {
            (Vec::new(), -1, -1)
        };

        // Pre-create the cgroup BEFORE fork (root mode only) so the container
        // process can add its own PID during pre_exec — before any exec'd code
        // runs — eliminating the race between the parent's post-fork cgroup
        // assignment and the container starting memory-intensive work.
        //
        // Rootless cgroups are still set up parent-side (handled below).
        let (pre_cgroup_handle, pre_cgroup_procs_path): (
            Option<cgroups_rs::fs::Cgroup>,
            Option<String>,
        ) = if let Some(ref cfg) = self.cgroup_config {
            if !is_rootless {
                // Use explicit path (e.g. kubepods hierarchy) when set; otherwise
                // generate a unique name.  create_cgroup_no_task reads cfg.path
                // internally, so the fallback name is only used when cfg.path is None.
                let cg_name = cfg
                    .path
                    .clone()
                    .unwrap_or_else(crate::cgroup::cgroup_unique_name);
                let (cg, procs_path) =
                    crate::cgroup::create_cgroup_no_task(cfg, &cg_name).map_err(Error::Io)?;
                (Some(cg), Some(procs_path))
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };

        // For PID-namespace containers with an EXPLICIT cgroup path (kubepods hierarchy),
        // the cgroup.procs write must come from the host process after spawn:
        //   (a) writing "1" from the grandchild's new PID namespace would place the
        //       grandchild in the cgroup, but only works when the cgroup is at the root
        //       level visible from the new CGROUP namespace — kubepods is typically under
        //       the kubelet's slice which is NOT visible from pelagos-cri's CGROUP ns.
        //   (b) the intermediate (P) has done unshare(CLONE_NEWCGROUP) at step 1, so P
        //       can no longer see the host-root-anchored cgroup path either.
        // For GENERATED cgroup names (memory/PID/CPU limits without explicit path),
        // the grandchild writes its own PID (1 in the new namespace) in pre_exec at
        // step 1.65 — the generated path is at the host root and visible from the new
        // CGROUP namespace, and "1" correctly identifies the grandchild.
        let has_explicit_cgroup_path = self
            .cgroup_config
            .as_ref()
            .and_then(|c| c.path.as_ref())
            .is_some();
        // For explicit cgroup paths the parent always writes cgroup.procs after
        // spawn, regardless of PID namespace.  For PID-namespace containers the
        // grandchild can't write its host PID from within the new CGROUP namespace;
        // for non-PID containers the parent write is still correct (it uses the
        // direct child PID which is the host-namespace PID).  Generated cgroup
        // names (no explicit path) are written by the child in pre_exec instead.
        let parent_cgroup_procs_path: Option<String> = if has_explicit_cgroup_path {
            pre_cgroup_procs_path.clone()
        } else {
            None
        };

        // Sort bind mounts by destination path depth (ascending) so parent
        // paths are established before child paths.  Without this ordering,
        // a child bind processed before its parent can leave the child path
        // unreachable: the kernel walks through the parent bind's source
        // directory which may be empty, causing ENOENT or EROFS (#484).
        // containerd/CRI-O apply the same sort before mounting.
        bind_mounts.sort_by_key(|bm| bm.target.components().count());

        // Install our combined pre_exec hook
        unsafe {
            self.inner.pre_exec(move || {
                use std::ffi::CString;
                use std::ptr;

                // Step -1: Belt-and-suspenders stdin isolation.
                //
                // When stdin is configured as Null, explicitly open /dev/null from
                // the HOST filesystem (before pivot_root / chroot) and dup2 it to
                // fd 0.  This is redundant when Rust's Command setup works correctly,
                // but guards against an fd aliasing edge case in certain host
                // environments (e.g. vsock-invoked builds in pelagos-mac) where
                // pelagos's own stderr (fd 2) can alias the container's stdin fd
                // number due to a dup2 ordering quirk during Command setup.
                //
                // We use O_RDONLY | O_CLOEXEC: O_RDONLY is correct for stdin;
                // O_CLOEXEC ensures the temp fd is closed across any nested exec
                // that might occur during pre_exec (e.g. newuidmap).
                if null_stdin {
                    let dev_null_path = b"/dev/null\0";
                    let dev_null_fd = libc::open(
                        dev_null_path.as_ptr() as *const libc::c_char,
                        libc::O_RDONLY | libc::O_CLOEXEC,
                    );
                    if dev_null_fd >= 0 {
                        libc::dup2(dev_null_fd, 0);
                        if dev_null_fd != 0 {
                            libc::close(dev_null_fd);
                        }
                    }
                }

                // Pre-step: Become a process group leader so that compose/stop can
                // kill the entire container subtree (including shell-entrypoint children)
                // via kill(-pid, sig).  Safe for all spawn paths: in PTY mode setsid()
                // runs shortly after and supersedes this; everywhere else pgid == pid.
                libc::setpgid(0, 0);

                // Pre-step: Ensure this process is killed when its parent (the
                // detached watcher) dies for any reason, including SIGKILL (#472).
                // Without this, the watcher dying (e.g. during a pelagos upgrade)
                // leaves the container as an orphan reparented to PID 1 — it keeps
                // running and holding ports, causing CrashLoopBackOff on restart.
                //
                // PR_SET_PDEATHSIG is preserved across execve() for non-setuid/
                // setgid/file-cap binaries and is not affected by capability drops.
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0);

                // Step 0: Add ourselves to the pre-created cgroup BEFORE unshare and
                // exec, so all subsequent memory allocations (including the exec'd
                // workload's) are charged to it and the OOM killer fires at the limit
                // (#343). cgroup v2 does NOT migrate existing charges on move, so a
                // late assignment leaves memory the workload already faulted charged to
                // the wrong cgroup — the limit never bites.
                if let Some(ref procs_path) = pre_cgroup_procs_path {
                    if !namespaces.contains(Namespace::PID) {
                        // Single-fork: our own (host) PID identifies us, and the path is
                        // still visible (no CGROUP-namespace unshare yet).
                        let pid = libc::getpid();
                        let pid_str = format!("{}\n", pid);
                        std::fs::write(procs_path, pid_str.as_bytes())
                            .map_err(|e| pre_exec_err("cgroup self-assign", e))?;
                    } else if has_explicit_cgroup_path {
                        // PID-namespace + explicit (kubepods-style) path: the grandchild
                        // can't write this host-anchored path after unshare(CLONE_NEWCGROUP)
                        // (step 1.65 skips it for explicit paths). Join HERE instead, before
                        // the unshare hides the path: "0" tells the kernel to move the
                        // calling process; the PID-ns intermediate and the container
                        // grandchild both inherit this cgroup. Best-effort — the host-side
                        // parent's post-spawn cgroup.procs write remains the fallback, so a
                        // race here never breaks startup.
                        let _ = std::fs::write(procs_path, b"0\n");
                    }
                }

                // Step 1: Unshare namespaces.
                if !namespaces.is_empty() {
                    if is_rootless && namespaces.contains(Namespace::USER) {
                        // Rootless two-phase unshare:
                        // 1a. Unshare user namespace alone first.
                        unshare(CloneFlags::CLONE_NEWUSER)
                            .map_err(|e| pre_exec_err("unshare USER", e))?;
                        // 1b. Write uid/gid maps.
                        if use_id_helpers {
                            // Multi-range maps: signal parent thread to run newuidmap/newgidmap.
                            let pid: u32 = libc::getpid() as u32;
                            let pid_bytes = pid.to_ne_bytes();
                            libc::write(
                                idmap_ready_w,
                                pid_bytes.as_ptr() as *const libc::c_void,
                                4,
                            );
                            libc::close(idmap_ready_w);
                            // Block until parent has written the maps.
                            // Parent writes 0x01 on success, 0x00 on failure.
                            let mut buf = [0u8; 1];
                            let n =
                                libc::read(idmap_done_r, buf.as_mut_ptr() as *mut libc::c_void, 1);
                            libc::close(idmap_done_r);
                            if n != 1 || buf[0] == 0 {
                                return Err(io::Error::other("rootless UID/GID map setup failed"));
                            }
                        } else {
                            // Single-UID map: write directly to /proc/self/{uid,gid}_map.
                            use std::io::Write;
                            if !gid_maps.is_empty() {
                                let mut sg = std::fs::OpenOptions::new()
                                    .write(true)
                                    .open("/proc/self/setgroups")
                                    .map_err(|e| pre_exec_err("setgroups", e))?;
                                sg.write_all(b"deny\n")
                                    .map_err(|e| pre_exec_err("setgroups write", e))?;
                            }
                            if !uid_maps.is_empty() {
                                let mut content = String::new();
                                for map in &uid_maps {
                                    content.push_str(&format!(
                                        "{} {} {}\n",
                                        map.inside, map.outside, map.count
                                    ));
                                }
                                let mut f = std::fs::OpenOptions::new()
                                    .write(true)
                                    .open("/proc/self/uid_map")
                                    .map_err(|e| pre_exec_err("uid_map", e))?;
                                f.write_all(content.as_bytes())
                                    .map_err(|e| pre_exec_err("uid_map write", e))?;
                            }
                            if !gid_maps.is_empty() {
                                let mut content = String::new();
                                for map in &gid_maps {
                                    content.push_str(&format!(
                                        "{} {} {}\n",
                                        map.inside, map.outside, map.count
                                    ));
                                }
                                let mut f = std::fs::OpenOptions::new()
                                    .write(true)
                                    .open("/proc/self/gid_map")
                                    .map_err(|e| pre_exec_err("gid_map", e))?;
                                f.write_all(content.as_bytes())
                                    .map_err(|e| pre_exec_err("gid_map write", e))?;
                            }
                        }
                        // 1c. Unshare remaining namespaces — now with proper uid/gid mapping
                        //     and full capabilities in the user namespace.
                        let remaining = namespaces & !Namespace::USER;
                        if !remaining.is_empty() {
                            unshare(remaining.to_clone_flags())
                                .map_err(|e| pre_exec_err("unshare remaining", e))?;
                        }
                    } else {
                        // Privileged (root) mode: unshare all namespaces at once.
                        unshare(namespaces.to_clone_flags())
                            .map_err(|e| pre_exec_err("unshare error", e))?;

                        // If the OCI config specifies uid/gid maps for a root-created user
                        // namespace, the child cannot write /proc/self/uid_map after
                        // unshare(CLONE_NEWUSER) (loses CAP_SETUID in parent ns).
                        // Signal the parent to write maps and wait for confirmation.
                        if needs_parent_idmap {
                            let pid: u32 = libc::getpid() as u32;
                            libc::write(
                                idmap_ready_w,
                                pid.to_ne_bytes().as_ptr() as *const libc::c_void,
                                4,
                            );
                            libc::close(idmap_ready_w);
                            let mut buf = [0u8; 1];
                            libc::read(idmap_done_r, buf.as_mut_ptr() as *mut libc::c_void, 1);
                            libc::close(idmap_done_r);
                            // After uid_map is written by the parent, the child process
                            // (running as host UID 0) has no mapping in the new user
                            // namespace (uid_map maps container 0 → host 1000, not host 0).
                            // Without setuid(0) here, the child appears as overflow UID
                            // (65534) and loses all capabilities, causing mounts to fail.
                            // Switch to container UID/GID 0 immediately to gain full
                            // capabilities in the new user namespace.
                            if let Some(g) = gid {
                                libc::setgid(g);
                            } else {
                                libc::setgid(0);
                            }
                            if let Some(u) = uid {
                                libc::setuid(u);
                            } else {
                                libc::setuid(0);
                            }
                        }
                    }

                    // Step 1.5: If we created a mount namespace, make all mounts private
                    // to prevent mount propagation leaking to the parent namespace.
                    // linux.rootfsPropagation overrides the default MS_PRIVATE|MS_REC.
                    if namespaces.contains(Namespace::MOUNT) {
                        use std::ptr;

                        let prop_flags = rootfs_propagation
                            .unwrap_or_else(|| default_rootfs_propagation(&bind_mounts));
                        let root = c"/";
                        let result = libc::mount(
                            ptr::null(),   // source: NULL (remount)
                            root.as_ptr(), // target: root
                            ptr::null(),   // fstype: NULL (remount)
                            prop_flags,
                            ptr::null(), // data: NULL
                        );

                        if result != 0 {
                            let err = io::Error::last_os_error();
                            // Any USER namespace (rootless or root-created) causes inherited mounts
                            // to be marked MNT_LOCKED by the kernel — their propagation cannot be
                            // changed, returning EINVAL. Safe to skip: the new mount namespace
                            // already provides isolation even without re-labelling propagation.
                            let has_user_ns = is_rootless || namespaces.contains(Namespace::USER);
                            if !has_user_ns || err.raw_os_error() != Some(libc::EINVAL) {
                                return Err(pre_exec_err("MS_PRIVATE", err));
                            }
                        }
                    }

                    // Step 1.6: Loopback mode — bring up lo after unshare(CLONE_NEWNET).
                    if bring_up_loopback {
                        crate::network::bring_up_loopback()
                            .map_err(|e| pre_exec_err("loopback up", e))?;
                    }

                    // Step 1.61: Pasta (root mode) — bind-mount this process's
                    // netns to a stable path BEFORE exec so the parent can pass
                    // it to pasta even if this process exits before the parent
                    // reaches setup_pasta_network.
                    //
                    // We are still in the host mount namespace here (CLONE_NEWMNT
                    // has not happened yet), so mounts made here are visible to
                    // the parent.  The bind-mount survives exec and process exit.
                    if is_pasta && !is_rootless {
                        let pid = libc::getpid() as u32;
                        let dir = b"/run/pelagos/pasta-ns\0";
                        libc::mkdir(dir.as_ptr() as *const libc::c_char, 0o755);
                        let mount_path = format!("/run/pelagos/pasta-ns/{}\0", pid);
                        let mp = mount_path.as_ptr() as *const libc::c_char;
                        // Create the empty bind-mount target file.
                        let fd = libc::open(mp, libc::O_CREAT | libc::O_WRONLY, 0o644);
                        if fd >= 0 {
                            libc::close(fd);
                        }
                        // Bind-mount /proc/thread-self/ns/net onto the stable path.
                        let src = b"/proc/thread-self/ns/net\0";
                        let fstype = b"\0";
                        let rc = libc::mount(
                            src.as_ptr() as *const libc::c_char,
                            mp,
                            fstype.as_ptr() as *const libc::c_char,
                            libc::MS_BIND,
                            std::ptr::null(),
                        );
                        if rc != 0 {
                            return Err(io::Error::last_os_error());
                        }
                    }

                    // Step 1.62: Set container hostname in the UTS namespace.
                    if let Some(ref name) = hostname {
                        let r = libc::sethostname(name.as_ptr() as *const libc::c_char, name.len());
                        if r != 0 {
                            return Err(io::Error::last_os_error());
                        }
                    }
                }

                // Step 1.63: Pasta — announce our own pid to the parent, then
                // block until its background thread (spawned before
                // self.inner.spawn(), see there for the full rationale) has
                // handed that pid to `pasta` and signals go-ahead. We do this
                // before the PID-namespace double-fork below, i.e. before the
                // eventual command process even exists, so there is no window
                // in which the pid we announced could already have exited.
                if is_pasta {
                    let pid = libc::getpid() as u32;
                    let pid_bytes = pid.to_ne_bytes();
                    libc::write(pasta_pid_w, pid_bytes.as_ptr() as *const libc::c_void, 4);
                    libc::close(pasta_pid_w);
                    let mut buf = [0u8; 1];
                    let n = libc::read(pasta_go_r, buf.as_mut_ptr() as *mut libc::c_void, 1);
                    libc::close(pasta_go_r);
                    if n != 1 || buf[0] == 0 {
                        return Err(io::Error::other("pasta network setup failed"));
                    }
                }

                // Step 1.65: PID namespace double-fork.
                //
                // Two cases handled here:
                //
                // A. Creating a new PID namespace (namespaces contains Namespace::PID):
                //    unshare(CLONE_NEWPID) puts our CHILDREN into a new PID namespace —
                //    we ourselves stay in the parent namespace.  This means:
                //      (a) we are NOT PID 1 in the new namespace
                //      (b) the first child we fork becomes PID 1
                //      (c) when that PID 1 exits, the kernel marks the namespace defunct
                //      (d) every subsequent fork() fails with ENOMEM
                //    Fix: fork once more so the child IS PID 1 in the new namespace.
                //
                // B. Joining an existing PID namespace (join_ns_fds contains PID):
                //    setns(CLONE_NEWPID) only updates pid_for_children for the calling
                //    process — it does NOT move the calling process into the namespace.
                //    exec() alone does not trigger the transition; only a subsequent
                //    fork() puts children into the new namespace.  So we must double-fork:
                //    setns → fork → grandchild is in the target namespace → grandchild execs.
                //
                // In both cases the intermediate (us, inner_pid > 0) waits for the child
                // and propagates the exit status.  PR_SET_PDEATHSIG on the child ensures
                // it dies if the intermediate is killed.
                if namespaces.contains(Namespace::PID) {
                    let inner_pid = libc::fork();
                    if inner_pid < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    if inner_pid > 0 {
                        // Intermediate (P): wait for the real container (PID 1) and
                        // exit with its status.  Never returns from pre_exec.
                        //
                        // Die if our parent (the watcher) is killed unexpectedly.
                        // Without this, killing the watcher would orphan P → C would
                        // survive indefinitely.  The watcher sets PR_SET_CHILD_SUBREAPER
                        // so P is re-parented to the watcher (not init) if watcher dies,
                        // ensuring this pdeathsig fires in one hop.
                        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                        // NOTE: cgroup.procs is written by the host-side parent after spawn(),
                        // not here.  After unshare(CLONE_NEWCGROUP) at step 1, P's cgroup
                        // namespace root is set to its current cgroup, so P can no longer see
                        // the host-root-anchored cgroup path.  See parent_cgroup_procs_path.
                        //
                        // Close all fds > 2 first.  std::process::Command uses an
                        // internal CLOEXEC pipe to report pre_exec/exec errors back
                        // to the parent.  Both we and the child hold the write end
                        // after fork.  If we keep ours open, the parent's read()
                        // blocks forever because the pipe never reaches EOF.
                        // The intermediate only needs waitpid — no fds required.
                        for fd in 3..1024 {
                            libc::close(fd);
                        }
                        let mut status: libc::c_int = 0;
                        loop {
                            let r = libc::waitpid(inner_pid, &mut status, 0);
                            if r == inner_pid {
                                break;
                            }
                            if r < 0 {
                                // std::io::Error::last_os_error() reads errno
                                // without allocating — portable across glibc and musl.
                                let e =
                                    std::io::Error::last_os_error().raw_os_error().unwrap_or(-1);
                                if e != libc::EINTR {
                                    libc::_exit(1);
                                }
                            }
                        }
                        if libc::WIFEXITED(status) {
                            libc::_exit(libc::WEXITSTATUS(status));
                        } else {
                            libc::_exit(128 + libc::WTERMSIG(status));
                        }
                    }
                    // Grandchild (G): we are now PID 1 in the new PID namespace.
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                    // For generated cgroup names (memory/PID/CPU limits), write our
                    // namespace PID (1) to cgroup.procs immediately — "1" resolves to
                    // us in the kernel's PID-namespace table, and the generated path is
                    // at the host cgroup root visible from the new CGROUP namespace.
                    // For explicit kubepods-style paths, the parent writes after spawn()
                    // (see parent_cgroup_procs_path) because the kubepods path is outside
                    // the pelagos-cri cgroup namespace subtree.
                    if !has_explicit_cgroup_path {
                        if let Some(ref procs_path) = pre_cgroup_procs_path {
                            let pid = libc::getpid();
                            let pid_str = format!("{}\n", pid);
                            std::fs::write(procs_path, pid_str.as_bytes())
                                .map_err(|e| pre_exec_err("cgroup self-assign", e))?;
                        }
                    }
                } else if let Some(&(pid_join_fd, _)) =
                    join_ns_fds.iter().find(|(_, ns)| *ns == Namespace::PID)
                {
                    // Case B: joining an existing PID namespace via setns.
                    // setns changes pid_for_children; the grandchild (born after the fork
                    // below) is the first process created under the new pid_for_children
                    // and therefore enters the target PID namespace.
                    let r = libc::setns(pid_join_fd, 0);
                    if r != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    let inner_pid = libc::fork();
                    if inner_pid < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    if inner_pid > 0 {
                        // Intermediate (P): die if watcher is killed.
                        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                        for fd in 3..1024 {
                            libc::close(fd);
                        }
                        let mut status: libc::c_int = 0;
                        loop {
                            let r = libc::waitpid(inner_pid, &mut status, 0);
                            if r == inner_pid {
                                break;
                            }
                            let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(-1);
                            if e != libc::EINTR {
                                libc::_exit(1);
                            }
                        }
                        if libc::WIFEXITED(status) {
                            libc::_exit(libc::WEXITSTATUS(status));
                        } else {
                            libc::_exit(128 + libc::WTERMSIG(status));
                        }
                    }
                    // Grandchild: now in the target PID namespace.
                    // Die if our parent (the intermediate) dies unexpectedly.
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                }

                // Step 1.7: Bridge mode — join the pre-configured named netns via setns.
                // The named netns was fully set up before fork; no race is possible.
                if let Some(ref ns_path) = bridge_ns_path {
                    let fd = libc::open(ns_path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
                    if fd < 0 {
                        return Err(pre_exec_err(
                            &format!("open netns '{}'", ns_path.to_string_lossy()),
                            io::Error::last_os_error(),
                        ));
                    }
                    let ret = libc::setns(fd, libc::CLONE_NEWNET);
                    libc::close(fd);
                    if ret != 0 {
                        return Err(pre_exec_err(
                            &format!("setns netns '{}'", ns_path.to_string_lossy()),
                            io::Error::last_os_error(),
                        ));
                    }
                }

                // Step 3.9: Open MAC (AppArmor / SELinux) exec attr fds NOW — before
                // chroot/pivot_root — so that /proc/self/attr/* is accessible via the
                // host's procfs.  The fds remain valid after chroot (open file
                // descriptors are not affected by chroot).  They are written late, at
                // step 6.56, after all security setup but before seccomp.
                // Returns -1 when the respective LSM is not running (silently skipped).
                let apparmor_attr_fd: libc::c_int = if apparmor_profile.is_some() {
                    crate::mac::open_apparmor_exec_attr()
                } else {
                    -1
                };
                let selinux_attr_fd: libc::c_int = if selinux_label.is_some() {
                    crate::mac::open_selinux_exec_attr()
                } else {
                    -1
                };

                // Step 2: UID/GID mapping for root-created user namespaces.
                // Maps are written by the parent process (via needs_parent_idmap pipe),
                // not by the child — the child loses CAP_SETUID in the parent user
                // namespace after unshare(CLONE_NEWUSER) and cannot write its own uid_map.
                // (Rootless maps were written early in Step 1 by the child itself, which
                // is allowed because the child's own UID is in the mapped range.)

                // Step 3.5: Mount overlayfs (if configured).
                // The merged dir becomes the effective root for chroot and bind mounts.
                let overlay_merged: Option<&std::ffi::CString> =
                    if let Some((lower, upper, work, merged)) = &overlay_cstrings {
                        if use_fuse_overlay {
                            if is_rootless {
                                // Rootless: launch fuse-overlayfs inline in our user+mount namespace.
                                // fuse-overlayfs inherits our user namespace — kernel's
                                // current_in_userns(fc->user_ns) passes for same-ns access.
                                //
                                // Deadlock prevention: after pivot_root(merged), absolute paths
                                // inside the container's namespace resolve through the FUSE mount
                                // that fuse-overlayfs serves.  If fuse-overlayfs is in the same
                                // mount namespace, any path lookup it performs (for the lower/upper/
                                // work dirs) goes back through its own FUSE mount → deadlock.
                                //
                                // Fix: make `merged` a shared mountpoint BEFORE fork.  In the
                                // grandchild we call unshare(CLONE_NEWNS) to get a separate mount
                                // namespace; the FUSE mount the grandchild creates at `merged`
                                // propagates to our namespace via the shared peer group.  Our
                                // subsequent pivot_root(merged) only changes our namespace root —
                                // the grandchild's root is unaffected, so its lowerdir/upperdir/
                                // workdir paths continue to resolve correctly.
                                if let Some(ref opts) = fuse_overlay_opts_c {
                                    // Bind-mount merged to itself (makes it a proper mountpoint).
                                    libc::mount(
                                        merged.as_ptr(),
                                        merged.as_ptr(),
                                        std::ptr::null(),
                                        libc::MS_BIND,
                                        std::ptr::null(),
                                    );
                                    // Mark it shared so the grandchild's FUSE mount propagates here.
                                    libc::mount(
                                        std::ptr::null(),
                                        merged.as_ptr(),
                                        std::ptr::null(),
                                        libc::MS_SHARED,
                                        std::ptr::null(),
                                    );

                                    let fuse_pid = libc::fork();
                                    if fuse_pid < 0 {
                                        return Err(io::Error::last_os_error());
                                    }
                                    if fuse_pid == 0 {
                                        // Grandchild: get a separate mount namespace so that
                                        // pivot_root in the parent does not change our root and
                                        // break our path resolution for lowerdir/upperdir/workdir.
                                        // Our `merged` is in the same shared peer group as the
                                        // parent's, so the FUSE mount we create here propagates back.
                                        libc::unshare(libc::CLONE_NEWNS);

                                        // Close all fds except 0-2 (redirected to /dev/null) to avoid
                                        // leaking notif sockets, PTY fds, etc. into the FUSE server.
                                        let dn = libc::open(
                                            b"/dev/null\0".as_ptr() as *const libc::c_char,
                                            libc::O_RDWR,
                                            0,
                                        );
                                        if dn >= 0 {
                                            libc::dup2(dn, 0);
                                            libc::dup2(dn, 1);
                                            libc::dup2(dn, 2);
                                            libc::close(dn);
                                        }
                                        // Close fds 3..1024 to avoid leaking inherited descriptors.
                                        let mut fd = 3i32;
                                        while fd < 1024 {
                                            libc::close(fd);
                                            fd += 1;
                                        }
                                        let argv: [*const libc::c_char; 6] = [
                                            b"fuse-overlayfs\0".as_ptr() as *const libc::c_char,
                                            b"-f\0".as_ptr() as *const libc::c_char,
                                            b"-o\0".as_ptr() as *const libc::c_char,
                                            opts.as_ptr(),
                                            merged.as_ptr(),
                                            std::ptr::null(),
                                        ];
                                        libc::execvp(
                                            b"fuse-overlayfs\0".as_ptr() as *const libc::c_char,
                                            argv.as_ptr(),
                                        );
                                        libc::_exit(4);
                                    }
                                    // Poll until FUSE_SUPER_MAGIC (0x6573_5546) or timeout.
                                    const FUSE_SUPER_MAGIC: u64 = 0x6573_5546;
                                    let deadline_ns: u64 = {
                                        let mut ts: libc::timespec = std::mem::zeroed();
                                        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
                                        ts.tv_sec as u64 * 1_000_000_000
                                            + ts.tv_nsec as u64
                                            + 5_000_000_000
                                    };
                                    loop {
                                        let mut st: libc::statfs = std::mem::zeroed();
                                        if libc::statfs(merged.as_ptr(), &mut st) == 0
                                            && st.f_type as u64 == FUSE_SUPER_MAGIC
                                        {
                                            break;
                                        }
                                        let now_ns: u64 = {
                                            let mut ts: libc::timespec = std::mem::zeroed();
                                            libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
                                            ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
                                        };
                                        if now_ns >= deadline_ns {
                                            libc::kill(fuse_pid, libc::SIGKILL);
                                            return Err(io::Error::other(
                                                "fuse-overlayfs: mount timeout (5s)",
                                            ));
                                        }
                                        let ts = libc::timespec {
                                            tv_sec: 0,
                                            tv_nsec: 50_000_000,
                                        };
                                        libc::nanosleep(&ts, std::ptr::null_mut());
                                    }
                                    // Demote the propagated FUSE mount from shared to slave.
                                    // pivot_root prohibits shared mounts as new_root
                                    // (IS_MNT_SHARED check → EINVAL); slave mounts are
                                    // allowed.  The slave still receives unmounts from the
                                    // master peer when fuse-overlayfs exits.
                                    libc::mount(
                                        std::ptr::null(),
                                        merged.as_ptr(),
                                        std::ptr::null(),
                                        libc::MS_SLAVE,
                                        std::ptr::null(),
                                    );
                                }
                                Some(merged)
                            } else {
                                // Root: fuse-overlayfs mounted by parent process pre-fork,
                                // visible in this mount namespace (inherited before CLONE_NEWNS).
                                Some(merged)
                            }
                        } else if native_overlay_host_mounted {
                            // Native overlay was already mounted in the host namespace
                            // before fork (#451).  This child inherited it after
                            // unshare(CLONE_NEWNS); skip the redundant mount here.
                            Some(merged)
                        } else {
                            let mut opts_str = format!(
                                "lowerdir={},upperdir={},workdir={},metacopy=off",
                                lower.to_string_lossy(),
                                upper.to_string_lossy(),
                                work.to_string_lossy()
                            );
                            if is_rootless {
                                opts_str.push_str(",userxattr");
                            }
                            let opts = std::ffi::CString::new(opts_str).unwrap();
                            let ov_type = c"overlay";
                            let ret = libc::mount(
                                ov_type.as_ptr(),
                                merged.as_ptr(),
                                ov_type.as_ptr(),
                                0,
                                opts.as_ptr() as *const libc::c_void,
                            );
                            if ret != 0 {
                                return Err(io::Error::last_os_error());
                            }
                            Some(merged)
                        }
                    } else {
                        None
                    };

                // #426: set when we stash a recursive bind of the parent's /proc
                // inside the new root before pivot_root, for use as a fallback if
                // a fresh procfs mount is refused after the pivot (see the
                // proc-mount fallback below).
                let mut proc_stashed = false;
                // #455: true when we successfully bind-mounted the host cgroupfs to
                // <effective_root>/.cg_tmp before pivot_root.  After pivot_root the
                // bind survives as /.cg_tmp; after sysfs it is MS_MOVE'd onto
                // /sys/fs/cgroup so path traversal through sysfs finds it correctly.
                let mut cgroup_staged = false;

                // #492b: stash paths for deferred /sys bind mounts (see below).
                // Declared here (outer scope) so they survive pivot_root and are
                // visible to the post-sysfs re-bind pass which runs at this level.
                let mut deferred_sys_mounts: Vec<(PathBuf, BindMount)> = Vec::new();
                let mut sys_stash_idx: usize = 0;

                // Step 4: Change root if specified
                if let Some(ref dir) = chroot_dir {
                    use std::os::unix::ffi::OsStrExt;

                    // effective_root drives pre-chroot target path computation:
                    //   fuse overlay  → the merged dir (fuse mount point in our namespace)
                    //   kernel overlay → the merged dir path
                    //   plain chroot   → the chroot dir path
                    let effective_root: &std::path::Path = overlay_merged
                        .as_ref()
                        .map(|m| std::path::Path::new(m.to_str().unwrap()))
                        .unwrap_or(dir.as_path());

                    // DNS: bind-mount the per-container resolv.conf over /etc/resolv.conf.
                    // Done here (before chroot) using the host-side effective_root path.
                    // Because Namespace::MOUNT is required, the bind mount is scoped to this
                    // container's private mount namespace — the host's rootfs is never touched.
                    if let Some(ref dns_src) = dns_temp_file_cstring {
                        let etc_host = resolve_mount_target_in_root(
                            effective_root,
                            std::path::Path::new("/etc"),
                        );
                        std::fs::create_dir_all(&etc_host)
                            .map_err(|e| pre_exec_err("dns mkdir /etc", e))?;
                        let resolv_host = etc_host.join("resolv.conf");
                        let tgt_c =
                            std::ffi::CString::new(resolv_host.as_os_str().as_bytes()).unwrap();
                        // Ensure target file exists — bind mount requires the target to exist.
                        let fd = libc::open(
                            tgt_c.as_ptr(),
                            libc::O_CREAT | libc::O_WRONLY | libc::O_CLOEXEC,
                            0o644u32,
                        );
                        if fd >= 0 {
                            libc::close(fd);
                        }
                        let r = libc::mount(
                            dns_src.as_ptr(),
                            tgt_c.as_ptr(),
                            ptr::null(),
                            libc::MS_BIND,
                            ptr::null(),
                        );
                        if r != 0 {
                            // Preserve the real errno (e.g. ENOENT when a leaked
                            // bind mount left a ghost mountpoint on the shared
                            // rootfs) instead of letting std mask it to EINVAL(22).
                            return Err(pre_exec_err("dns bind mount", io::Error::last_os_error()));
                        }
                    }

                    // CA certs: bind-mount host trust store read-only for pasta containers.
                    // Alpine/scratch images lack ca-certificates; this lets wget/curl verify TLS.
                    //
                    // Overlay case: the cert was pre-seeded in the upper dir as a plain file
                    // by the parent before fork — skip the bind-mount.  A bind-mount target
                    // causes EBUSY when `update-ca-certificates` renames .crt.new over it,
                    // breaking `apt-get install ca-certificates`.
                    //
                    // Non-overlay case (static rootfs): bind-mount as before.
                    if let Some(ref ca_src) = pasta_ca_cert_cstring {
                        if overlay_merged.is_none() {
                            let ssl_dir = resolve_mount_target_in_root(
                                effective_root,
                                std::path::Path::new("/etc/ssl/certs"),
                            );
                            let ca_tgt = resolve_mount_target_in_root(
                                effective_root,
                                std::path::Path::new("/etc/ssl/certs/ca-certificates.crt"),
                            );
                            std::fs::create_dir_all(&ssl_dir)
                                .map_err(|e| pre_exec_err("ca mkdir", e))?;
                            let tgt_c =
                                std::ffi::CString::new(ca_tgt.as_os_str().as_bytes()).unwrap();
                            let fd = libc::open(
                                tgt_c.as_ptr(),
                                libc::O_CREAT | libc::O_WRONLY | libc::O_CLOEXEC,
                                0o644u32,
                            );
                            if fd >= 0 {
                                libc::close(fd);
                            }
                            let r = libc::mount(
                                ca_src.as_ptr(),
                                tgt_c.as_ptr(),
                                ptr::null(),
                                libc::MS_BIND | libc::MS_RDONLY,
                                ptr::null(),
                            );
                            if r != 0 {
                                return Err(pre_exec_err(
                                    "ca cert bind mount",
                                    io::Error::last_os_error(),
                                ));
                            }
                        }
                    }

                    // Hosts: bind-mount the per-container hosts file over /etc/hosts.
                    // Same mechanism as DNS — scoped to this container's mount namespace.
                    if let Some(ref hosts_src) = hosts_temp_file_cstring {
                        let etc_host = resolve_mount_target_in_root(
                            effective_root,
                            std::path::Path::new("/etc"),
                        );
                        std::fs::create_dir_all(&etc_host)
                            .map_err(|e| pre_exec_err("hosts mkdir /etc", e))?;
                        let hosts_host = etc_host.join("hosts");
                        let tgt_c =
                            std::ffi::CString::new(hosts_host.as_os_str().as_bytes()).unwrap();
                        let fd = libc::open(
                            tgt_c.as_ptr(),
                            libc::O_CREAT | libc::O_WRONLY | libc::O_CLOEXEC,
                            0o644u32,
                        );
                        if fd >= 0 {
                            libc::close(fd);
                        }
                        let r = libc::mount(
                            hosts_src.as_ptr(),
                            tgt_c.as_ptr(),
                            ptr::null(),
                            libc::MS_BIND,
                            ptr::null(),
                        );
                        if r != 0 {
                            return Err(pre_exec_err(
                                "hosts bind mount",
                                io::Error::last_os_error(),
                            ));
                        }
                    }

                    // If readonly rootfs is requested, bind-mount the root dir to itself
                    // BEFORE pivot_root — this makes it a mount point so we can remount it
                    // readonly after pivot_root (Step 4.85).  do_pivot_root() also does a
                    // self-bind but only when the dir is not yet a mountpoint; doing it here
                    // explicitly ensures the MS_REMOUNT|MS_RDONLY step always works.
                    // When overlay is active, the overlay merged dir IS already a mount point.
                    if readonly_rootfs && overlay_merged.is_none() {
                        let dir_c = CString::new(dir.as_os_str().as_bytes()).unwrap();
                        let result = libc::mount(
                            dir_c.as_ptr(),               // source: chroot dir
                            dir_c.as_ptr(),               // target: same dir
                            ptr::null(),                  // fstype: NULL
                            libc::MS_BIND | libc::MS_REC, // recursive bind mount
                            ptr::null(),                  // data: NULL
                        );
                        if result != 0 {
                            return Err(io::Error::last_os_error());
                        }
                    }

                    // Mount kernel filesystems (proc, sysfs, devpts, cgroup2, …) BEFORE
                    // chroot so they appear in /proc/mountinfo before bind mounts —
                    // runtimetest's validatePosixMounts checks OCI-config order.
                    for km in &kernel_mounts {
                        use std::os::unix::ffi::OsStrExt as _;
                        let host_target = resolve_mount_target_in_root(effective_root, &km.target);
                        std::fs::create_dir_all(&host_target).map_err(|e| {
                            pre_exec_err(
                                &format!("kernel mount mkdir {}", host_target.display()),
                                e,
                            )
                        })?;
                        let tgt_c = CString::new(host_target.as_os_str().as_bytes()).unwrap();
                        let src_c = CString::new(km.source.as_bytes()).unwrap();
                        let fst_c = CString::new(km.fs_type.as_bytes()).unwrap();
                        let dat_c = CString::new(km.data.as_bytes()).unwrap();
                        let dat_ptr: *const libc::c_void = if km.data.is_empty() {
                            ptr::null()
                        } else {
                            dat_c.as_ptr() as *const libc::c_void
                        };
                        let result = libc::mount(
                            src_c.as_ptr(),
                            tgt_c.as_ptr(),
                            fst_c.as_ptr(),
                            km.flags,
                            dat_ptr,
                        );
                        if result != 0 {
                            return Err(pre_exec_err(
                                &format!(
                                    "mount {} ({}) at {}",
                                    km.fs_type,
                                    km.source,
                                    host_target.display()
                                ),
                                io::Error::last_os_error(),
                            ));
                        }
                    }

                    // Minimal /dev setup BEFORE chroot — host /dev paths still accessible.
                    if mount_dev {
                        use std::os::unix::ffi::OsStrExt as _;
                        let dev_host = resolve_mount_target_in_root(
                            effective_root,
                            std::path::Path::new("/dev"),
                        );
                        std::fs::create_dir_all(&dev_host)
                            .map_err(|e| pre_exec_err("mkdir /dev", e))?;
                        let dev_host_c = CString::new(dev_host.as_os_str().as_bytes()).unwrap();
                        let tmpfs_type = CString::new("tmpfs").unwrap();
                        let dev_opts = CString::new("mode=755,size=65536k").unwrap();
                        let r = libc::mount(
                            tmpfs_type.as_ptr(),
                            dev_host_c.as_ptr(),
                            tmpfs_type.as_ptr(),
                            libc::MS_NOSUID | libc::MS_STRICTATIME,
                            dev_opts.as_ptr() as *const libc::c_void,
                        );
                        if r != 0 {
                            let e = io::Error::last_os_error();
                            if !is_rootless {
                                return Err(pre_exec_err("mount tmpfs /dev", e));
                            }
                        } else {
                            // Create subdirectories.
                            let _ = std::fs::create_dir_all(dev_host.join("pts"));
                            let _ = std::fs::create_dir_all(dev_host.join("shm"));
                            let _ = std::fs::create_dir_all(dev_host.join("mqueue"));

                            // Mount devpts at /dev/pts (tolerate failure).
                            let devpts_path =
                                CString::new(dev_host.join("pts").as_os_str().as_bytes()).unwrap();
                            let devpts_type = CString::new("devpts").unwrap();
                            let devpts_opts =
                                CString::new("newinstance,ptmxmode=0666,mode=0620,gid=5").unwrap();
                            let _ = libc::mount(
                                devpts_type.as_ptr(),
                                devpts_path.as_ptr(),
                                devpts_type.as_ptr(),
                                libc::MS_NOSUID | libc::MS_NOEXEC,
                                devpts_opts.as_ptr() as *const libc::c_void,
                            );

                            // Mount tmpfs at /dev/shm.
                            let shm_path =
                                CString::new(dev_host.join("shm").as_os_str().as_bytes()).unwrap();
                            let shm_opts = CString::new("mode=1777,size=65536k").unwrap();
                            let _ = libc::mount(
                                tmpfs_type.as_ptr(),
                                shm_path.as_ptr(),
                                tmpfs_type.as_ptr(),
                                libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
                                shm_opts.as_ptr() as *const libc::c_void,
                            );

                            // Mount mqueue at /dev/mqueue (tolerate failure).
                            let mqueue_path =
                                CString::new(dev_host.join("mqueue").as_os_str().as_bytes())
                                    .unwrap();
                            let mqueue_type = CString::new("mqueue").unwrap();
                            let _ = libc::mount(
                                mqueue_type.as_ptr(),
                                mqueue_path.as_ptr(),
                                mqueue_type.as_ptr(),
                                libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
                                ptr::null(),
                            );

                            // Bind-mount safe devices from host /dev/<name>.
                            for dev_name in &["null", "zero", "full", "random", "urandom", "tty"] {
                                let host_dev = CString::new(format!("/dev/{}", dev_name)).unwrap();
                                let target = dev_host.join(dev_name);
                                let target_c = CString::new(target.as_os_str().as_bytes()).unwrap();
                                // Create empty target file for bind mount.
                                let tfd = libc::open(
                                    target_c.as_ptr(),
                                    libc::O_CREAT | libc::O_WRONLY | libc::O_CLOEXEC,
                                    0o666u32,
                                );
                                if tfd >= 0 {
                                    libc::close(tfd);
                                }
                                let r = libc::mount(
                                    host_dev.as_ptr(),
                                    target_c.as_ptr(),
                                    ptr::null(),
                                    libc::MS_BIND,
                                    ptr::null(),
                                );
                                if r != 0 {
                                    log::debug!(
                                        "bind-mount /dev/{} failed: {}",
                                        dev_name,
                                        io::Error::last_os_error()
                                    );
                                }
                            }

                            // Symlinks (using host-side paths).
                            let _ =
                                std::os::unix::fs::symlink("/proc/self/fd", dev_host.join("fd"));
                            let _ = std::os::unix::fs::symlink(
                                "/proc/self/fd/0",
                                dev_host.join("stdin"),
                            );
                            let _ = std::os::unix::fs::symlink(
                                "/proc/self/fd/1",
                                dev_host.join("stdout"),
                            );
                            let _ = std::os::unix::fs::symlink(
                                "/proc/self/fd/2",
                                dev_host.join("stderr"),
                            );
                            let _ = std::os::unix::fs::symlink("pts/ptmx", dev_host.join("ptmx"));

                            // Privileged containers get the full host device tree (#452).
                            // Walk host /dev and bind-mount every character/block device so
                            // tools running inside the container (e.g. virt-chroot from the
                            // virt-handler DaemonSet) can access host devices like
                            // /dev/net/tun, /dev/kvm, /dev/vhost-net, etc.
                            if privileged {
                                fn bind_host_devs(
                                    host_dir: &std::path::Path,
                                    container_dir: &std::path::Path,
                                ) {
                                    let rd = match std::fs::read_dir(host_dir) {
                                        Ok(d) => d,
                                        Err(_) => return,
                                    };
                                    for entry in rd.flatten() {
                                        use std::os::unix::fs::MetadataExt as _;
                                        let epath = entry.path();
                                        let meta = match entry.metadata() {
                                            Ok(m) => m,
                                            Err(_) => continue,
                                        };
                                        let ftype = meta.file_type();
                                        let name = entry.file_name();
                                        let target = container_dir.join(&name);
                                        if ftype.is_dir() {
                                            let _ = std::fs::create_dir_all(&target);
                                            bind_host_devs(&epath, &target);
                                        } else if ftype.is_symlink() {
                                            if let Ok(link_target) = std::fs::read_link(&epath) {
                                                let _ = std::os::unix::fs::symlink(
                                                    &link_target,
                                                    &target,
                                                );
                                            }
                                        } else {
                                            let mode = meta.mode() & 0o170000;
                                            if mode == 0o020000 || mode == 0o060000 {
                                                // Character or block device — bind-mount.
                                                if let (Ok(src_c), Ok(tgt_c)) = (
                                                    std::ffi::CString::new(
                                                        epath.as_os_str().as_encoded_bytes(),
                                                    ),
                                                    std::ffi::CString::new(
                                                        target.as_os_str().as_encoded_bytes(),
                                                    ),
                                                ) {
                                                    let tfd = unsafe {
                                                        libc::open(
                                                            tgt_c.as_ptr(),
                                                            libc::O_CREAT
                                                                | libc::O_WRONLY
                                                                | libc::O_CLOEXEC,
                                                            0o666u32,
                                                        )
                                                    };
                                                    if tfd >= 0 {
                                                        unsafe { libc::close(tfd) };
                                                    }
                                                    unsafe {
                                                        libc::mount(
                                                            src_c.as_ptr(),
                                                            tgt_c.as_ptr(),
                                                            ptr::null(),
                                                            libc::MS_BIND,
                                                            ptr::null(),
                                                        )
                                                    };
                                                }
                                            }
                                        }
                                    }
                                }
                                bind_host_devs(std::path::Path::new("/dev"), &dev_host);
                            }
                        }
                    }

                    // Fresh tmpfs over /run BEFORE chroot — must happen before the
                    // later bind-mount loop that creates directories under /run/**
                    // (e.g. the Kubernetes service-account-token mount under
                    // /run/secrets/kubernetes.io/serviceaccount) so those bind
                    // targets land inside this tmpfs instead of being masked by a
                    // tmpfs mounted afterward. Without this, /run shows the image's
                    // own build-time layer content un-shadowed, which can carry
                    // stale files and leaked host GIDs from the layer store (#559).
                    if mount_run {
                        use std::os::unix::ffi::OsStrExt as _;
                        let run_host = resolve_mount_target_in_root(
                            effective_root,
                            std::path::Path::new("/run"),
                        );
                        std::fs::create_dir_all(&run_host)
                            .map_err(|e| pre_exec_err("mkdir /run", e))?;
                        let run_host_c = CString::new(run_host.as_os_str().as_bytes()).unwrap();
                        let tmpfs_type = CString::new("tmpfs").unwrap();
                        let run_opts = CString::new("mode=755,size=65536k").unwrap();
                        let r = libc::mount(
                            tmpfs_type.as_ptr(),
                            run_host_c.as_ptr(),
                            tmpfs_type.as_ptr(),
                            libc::MS_NOSUID | libc::MS_NODEV | libc::MS_STRICTATIME,
                            run_opts.as_ptr() as *const libc::c_void,
                        );
                        if r != 0 {
                            let e = io::Error::last_os_error();
                            if !is_rootless {
                                return Err(pre_exec_err("mount tmpfs /run", e));
                            }
                        }
                    }

                    // Pre-chroot device bind-mounts for USER namespace containers.
                    // mknod(2) for character/block devices requires CAP_MKNOD in the
                    // initial user namespace — it always fails with EPERM inside a user
                    // namespace even when the process appears as root.  Bind-mount the
                    // corresponding host devices before chroot so they exist at step 4.72
                    // without needing mknod.  (The mknod fallback in step 4.72 will then
                    // see EEXIST and chmod the bind-mounted path instead.)
                    if (is_rootless || namespaces.contains(Namespace::USER)) && !devices.is_empty()
                    {
                        use std::os::unix::ffi::OsStrExt as _;
                        for dev in &devices {
                            if dev.kind != 'c' && dev.kind != 'b' {
                                continue; // FIFOs don't need special handling
                            }
                            let dev_name = match dev.path.file_name() {
                                Some(n) => n,
                                None => continue,
                            };
                            let host_src = std::path::PathBuf::from("/dev").join(dev_name);
                            if !host_src.exists() {
                                continue; // no matching host device — skip
                            }
                            let target = resolve_mount_target_in_root(effective_root, &dev.path);
                            if let Some(parent) = target.parent() {
                                let _ = std::fs::create_dir_all(parent);
                            }
                            // file→file bind mount requires the target file to exist.
                            let tgt_c = CString::new(target.as_os_str().as_bytes()).unwrap();
                            let tfd = libc::open(
                                tgt_c.as_ptr(),
                                libc::O_CREAT | libc::O_WRONLY | libc::O_CLOEXEC,
                                0o666u32,
                            );
                            if tfd >= 0 {
                                libc::close(tfd);
                            }
                            let src_c = CString::new(host_src.as_os_str().as_bytes()).unwrap();
                            let r = libc::mount(
                                src_c.as_ptr(),
                                tgt_c.as_ptr(),
                                ptr::null(),
                                libc::MS_BIND,
                                ptr::null(),
                            );
                            if r != 0 {
                                log::debug!(
                                    "user-ns device bind-mount {} failed: {}",
                                    dev.path.display(),
                                    io::Error::last_os_error()
                                );
                            }
                        }
                    }

                    // Bind mounts run after /dev/ tmpfs setup so that mounts targeting
                    // /dev/** (e.g. /dev/termination-log) land in the tmpfs rather than
                    // being covered by it.  Source paths are still host paths here
                    // (chroot has not happened yet).
                    for bm in &bind_mounts {
                        use std::os::unix::ffi::OsStrExt as _;
                        // Target inside the effective root on the host side, with any
                        // symlinked parent dirs in the image rootfs resolved (e.g.
                        // /var/run -> /run) so the bind lands where the container
                        // process resolves the path. See issue #334.
                        let host_target = resolve_mount_target_in_root(effective_root, &bm.target);
                        // Linux requires the mount target to exist and be the same type
                        // (file or directory) as the source.
                        // #445: if the source doesn't exist, create it as a directory.
                        // containerd does the same for HostPath volumes with type="" so
                        // workloads that rely on the runtime creating missing host dirs
                        // (e.g. KubeVirt's virt-handler) work without manual pre-creation.
                        if !bm.source.exists() {
                            std::fs::create_dir_all(&bm.source)
                                .map_err(|e| pre_exec_err("bind mount mkdir source", e))?;
                        }
                        if bm.source.is_dir() {
                            std::fs::create_dir_all(&host_target)
                                .map_err(|e| pre_exec_err("bind mount mkdir", e))?;
                        } else {
                            if let Some(parent) = host_target.parent() {
                                std::fs::create_dir_all(parent)
                                    .map_err(|e| pre_exec_err("bind mount mkdir", e))?;
                            }
                            if !host_target.exists() {
                                std::fs::File::create(&host_target)
                                    .map_err(|e| pre_exec_err("bind mount mkfile", e))?;
                            }
                        }
                        // #478: canonicalize the source path so that symlinks in the
                        // host mount path (e.g. /var/run -> /run) are resolved to the
                        // actual filesystem path before passing to mount(2). This ensures
                        // the is_dir() check above and the bind syscall operate on the
                        // same inode. Falls back to the original path if the source
                        // does not yet exist (will have been created above).
                        let canonical_source =
                            std::fs::canonicalize(&bm.source).unwrap_or_else(|_| bm.source.clone());
                        let src_c = CString::new(canonical_source.as_os_str().as_bytes()).unwrap();
                        let tgt_c = CString::new(host_target.as_os_str().as_bytes()).unwrap();

                        // #492b: defer /sys-targeted non-private binds to after sysfs.
                        // Bind them now into a stash dir inside the overlay so the bpffs
                        // (or other /sys source) survives pivot_root, then re-bind after
                        // sysfs is mounted so the bind lands at the sysfs dentry rather
                        // than the hidden overlay dentry.
                        if mount_sys
                            && bm.propagation != MountPropagation::Private
                            && bm.target.starts_with("/sys")
                        {
                            let stash_name = format!(".pelagos_sys_stash_{sys_stash_idx}");
                            sys_stash_idx += 1;
                            let stash_host = effective_root.join(&stash_name);
                            let _ = std::fs::create_dir_all(&stash_host);
                            let stash_c = CString::new(stash_host.as_os_str().as_bytes()).unwrap();
                            // For Bidirectional: join the host peer group before stashing
                            // so the stash is already a peer (the re-bind inherits it).
                            if bm.propagation == MountPropagation::Bidirectional {
                                let _ = libc::mount(
                                    ptr::null(),
                                    src_c.as_ptr(),
                                    ptr::null(),
                                    libc::MS_SHARED | libc::MS_REC,
                                    ptr::null(),
                                );
                            }
                            let r = libc::mount(
                                src_c.as_ptr(),
                                stash_c.as_ptr(),
                                ptr::null(),
                                libc::MS_BIND | libc::MS_REC,
                                ptr::null(),
                            );
                            if r != 0 {
                                return Err(pre_exec_err(
                                    &format!(
                                        "sys stash bind {} -> {}",
                                        canonical_source.display(),
                                        stash_host.display()
                                    ),
                                    io::Error::last_os_error(),
                                ));
                            }
                            // Detach the inherited host-side mount so it does not
                            // linger in the child namespace during pivot_root.
                            let _ = libc::umount2(src_c.as_ptr(), libc::MNT_DETACH);
                            // Post-pivot path: effective_root prefix disappears.
                            let stash_post_pivot = PathBuf::from(format!("/{stash_name}"));
                            deferred_sys_mounts.push((stash_post_pivot, bm.clone()));
                            continue;
                        }

                        // #341: for bidirectional propagation the SOURCE must be a shared
                        // mount (member of a peer group) so the bind joins that group and
                        // mounts the container creates propagate back to the host. The
                        // kubelet marks the host path shared for bidirectional mounts;
                        // re-assert it here (best-effort) before binding.
                        if bm.propagation == MountPropagation::Bidirectional {
                            let _ = libc::mount(
                                ptr::null(),
                                src_c.as_ptr(),
                                ptr::null(),
                                libc::MS_SHARED | libc::MS_REC,
                                ptr::null(),
                            );
                        }
                        // #477: The new mount namespace inherits the host's mounts.
                        // If the target path is already a mountpoint (e.g. /sys/fs/bpf
                        // from the host's inherited sysfs/bpffs), a plain bind would
                        // stack a second entry on top. Cilium reads /proc/self/mountinfo
                        // and aborts when it finds two entries at /sys/fs/bpf. Detach
                        // ALL stacked mounts at the target first (loop: EINVAL = no more
                        // mountpoints to detach).
                        while libc::umount2(tgt_c.as_ptr(), libc::MNT_DETACH) == 0 {}

                        // Step 1: establish the bind. Use a RECURSIVE bind so any
                        // submounts under the source (e.g. a tmpfs the caller mounted
                        // inside the volume) are carried into the container. The
                        // readonly remount below is non-recursive (top mount only), so
                        // those submounts stay writable — the CRI non-recursive
                        // readonly-mount semantics (#356). For a plain directory or file
                        // with no submounts, MS_REC is a harmless no-op.
                        let r = libc::mount(
                            src_c.as_ptr(),
                            tgt_c.as_ptr(),
                            ptr::null(),
                            libc::MS_BIND | libc::MS_REC,
                            ptr::null(),
                        );
                        if r != 0 {
                            return Err(pre_exec_err(
                                &format!(
                                    "bind mount {} -> {}",
                                    bm.source.display(),
                                    host_target.display()
                                ),
                                io::Error::last_os_error(),
                            ));
                        }
                        log::trace!("bind mount {}: mountinfo after bind:", bm.target.display());
                        log_mountinfo_for_target(&bm.target);
                        // Step 2 (if writable): clear any inherited MS_RDONLY flag.
                        // A bind mount inherits the per-mount flags of the *source* mount,
                        // including MS_RDONLY when the source was mounted read-only.  Use
                        // mount_setattr (Linux ≥5.12) or a mountinfo-preserving remount
                        // (#484) to remove only MS_RDONLY without disturbing other flags.
                        if !bm.readonly {
                            clear_mount_rdonly(&tgt_c, &host_target);
                            // Log any nested mounts that are still RO after clearing (#484).
                            log_nested_ro_mounts(&host_target);
                        }
                        // Step 3 (if readonly): make the mount read-only.
                        if bm.readonly {
                            // Recursive RO (#356 recursive_read_only): mount_setattr
                            // with AT_RECURSIVE marks the top mount AND every submount
                            // read-only. Falls through to the non-recursive remount on
                            // older kernels (mount_setattr needs ≥5.12).
                            let did_recursive =
                                bm.recursive_readonly && mount_setattr_rdonly_recursive(&tgt_c);
                            if !did_recursive {
                                // Non-recursive: remount the top mount RO (submounts stay
                                // writable — #356). Linux requires the two-call remount.
                                let r2 = libc::mount(
                                    ptr::null(),
                                    tgt_c.as_ptr(),
                                    ptr::null(),
                                    libc::MS_REMOUNT | libc::MS_BIND | libc::MS_RDONLY,
                                    ptr::null(),
                                );
                                if r2 != 0 {
                                    return Err(pre_exec_err(
                                        &format!("bind mount remount ro {}", host_target.display()),
                                        io::Error::last_os_error(),
                                    ));
                                }
                            }
                        }
                        // Step 3 (#341): apply the requested mount propagation on the
                        // target. Best-effort — under a user namespace the kernel locks
                        // inherited mounts (EINVAL on propagation changes); the new mount
                        // namespace already isolates by default, so don't fail startup.
                        let prop_flags = match bm.propagation {
                            MountPropagation::Private => libc::MS_PRIVATE | libc::MS_REC,
                            MountPropagation::HostToContainer => libc::MS_SLAVE | libc::MS_REC,
                            MountPropagation::Bidirectional => libc::MS_SHARED | libc::MS_REC,
                        };
                        let _ = libc::mount(
                            ptr::null(),
                            tgt_c.as_ptr(),
                            ptr::null(),
                            prop_flags,
                            ptr::null(),
                        );
                    }

                    // #426: recursively bind the parent's /proc to a fixed path
                    // inside the new root BEFORE pivot_root detaches the old root.
                    // This serves TWO purposes — do not remove it thinking it is
                    // only a fallback:
                    //   1. Its mere presence makes the fresh `mount -t proc` below
                    //      SUCCEED in a nested user namespace.  The kernel's
                    //      mount_too_revealing check only permits a fresh procfs
                    //      from a non-initial userns when a fully-visible procfs is
                    //      already mounted in the mount namespace; the stash is
                    //      exactly that.  Without it the fresh mount is rejected
                    //      with EPERM in a pod / nested container.  With it, the
                    //      container gets a proper private /proc (its own PID
                    //      namespace).
                    //   2. If the fresh mount still fails, we bind this stash onto
                    //      /proc as a fallback so there is at least a working (if
                    //      less isolated) /proc.
                    // The stash is always detached and removed before exec, so a
                    // normal (non-nested) container is unaffected apart from one
                    // extra bind + unmount.
                    if mount_proc {
                        let stash = effective_root.join(PROC_STASH_NAME);
                        let _ = std::fs::create_dir_all(&stash);
                        let src_c = CString::new("/proc").unwrap();
                        let tgt_c = CString::new(stash.as_os_str().as_bytes()).unwrap();
                        let r = libc::mount(
                            src_c.as_ptr(),
                            tgt_c.as_ptr(),
                            ptr::null(),
                            libc::MS_BIND | libc::MS_REC,
                            ptr::null(),
                        );
                        if r == 0 {
                            proc_stashed = true;
                        } else {
                            log::debug!(
                                "/proc stash bind failed (a fresh mount will still \
                                 be attempted after pivot): {}",
                                io::Error::last_os_error()
                            );
                        }
                    }

                    // Normal path: pivot_root atomically makes new_root the
                    // mount namespace root and detaches the old root.
                    // Fuse overlay (rootless) uses the same path — effective_root
                    // is the merged dir, which is in our private mount namespace.

                    // #455: stage cgroupfs at <effective_root>/.cg_tmp before
                    // pivot_root.  After pivot_root this appears as /.cg_tmp and
                    // can be MS_MOVE'd to /sys/fs/cgroup after sysfs is mounted.
                    // (O_PATH fd approach fails: after MNT_DETACH the host cgroupfs
                    // is no longer in the namespace mount table so bind-from-fd
                    // returns EINVAL.)
                    if inject_cgroup_after_sysfs && std::path::Path::new("/sys/fs/cgroup").exists()
                    {
                        let tmp = effective_root.join(".cg_tmp");
                        let _ = std::fs::create_dir_all(&tmp);
                        let src_c = CString::new("/sys/fs/cgroup").unwrap();
                        let tgt_c = CString::new(tmp.as_os_str().as_bytes()).unwrap();
                        let r = libc::mount(
                            src_c.as_ptr(),
                            tgt_c.as_ptr(),
                            ptr::null(),
                            libc::MS_BIND,
                            ptr::null(),
                        );
                        cgroup_staged = r == 0;
                        if cgroup_staged {
                            // Make the staged bind private so MS_MOVE succeeds after
                            // pivot_root (#461).  MS_PRIVATE|MS_REC on "/" silently skips
                            // MNT_LOCKED mounts (kernel returns 0 but leaves them shared),
                            // so the new bind can inherit shared propagation from a host
                            // mount that survived the MS_PRIVATE sweep.  Explicitly
                            // privatising our own new bind is always allowed because we
                            // just created it in this namespace — it cannot be MNT_LOCKED.
                            libc::mount(
                                ptr::null(),
                                tgt_c.as_ptr(),
                                ptr::null(),
                                libc::MS_PRIVATE,
                                ptr::null(),
                            );
                        } else {
                            log::debug!(
                                "cgroupfs staging bind failed: {}",
                                io::Error::last_os_error()
                            );
                        }
                    }

                    let put_old_name = pivot_put_old_name.as_deref().unwrap_or(".pivot_root_old");
                    do_pivot_root(effective_root, put_old_name)?;

                    // Apply container working directory (defaults to /).
                    let cwd = container_cwd
                        .as_deref()
                        .unwrap_or(std::path::Path::new("/"));
                    if cwd != std::path::Path::new("/") {
                        std::env::set_current_dir(cwd)
                            .map_err(|e| pre_exec_err("set_current_dir", e))?;
                    }
                }

                // Step 4.5: Perform automatic mounts if requested.
                // IMPORTANT: Use absolute paths for mount targets — cwd may not
                // be "/" if the caller used with_cwd().
                if mount_proc {
                    // Ensure /proc exists — some minimal images omit it.
                    let _ = std::fs::create_dir_all("/proc");
                    let proc_src = CString::new("proc").unwrap();
                    let proc_tgt = CString::new("/proc").unwrap();
                    // Prefer a fresh, private procfs (nosuid,nodev,noexec — matches
                    // runc/Docker and carries the flags the kernel requires of a
                    // procfs mounted from a nested user namespace). It reflects the
                    // container's own PID namespace.
                    let result = libc::mount(
                        proc_src.as_ptr(),
                        proc_tgt.as_ptr(),
                        proc_src.as_ptr(),
                        libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
                        ptr::null(),
                    );
                    let mut fatal: Option<io::Error> = None;
                    if result != 0 {
                        // #426: the kernel refused a fresh procfs (mount_too_revealing
                        // / EPERM) — pelagos is nested in a restricted user namespace
                        // whose parent /proc is more locked-down (e.g. an in-pod
                        // build). Fall back to the parent's /proc stashed before the
                        // pivot; if there is no stash, tolerate in rootless mode
                        // (the inherited /proc is still usable) and fail otherwise.
                        let fresh_err = io::Error::last_os_error();
                        let bound = proc_stashed && {
                            let stash_c = CString::new(format!("/{PROC_STASH_NAME}")).unwrap();
                            libc::mount(
                                stash_c.as_ptr(),
                                proc_tgt.as_ptr(),
                                ptr::null(),
                                libc::MS_BIND | libc::MS_REC,
                                ptr::null(),
                            ) == 0
                        };
                        if bound {
                            log::warn!(
                                "mounting a fresh /proc was rejected ({}); bound the \
                                 parent's /proc instead. pelagos is running nested in a \
                                 restricted user namespace (e.g. an in-pod build), so \
                                 /proc reflects the parent PID namespace, not the \
                                 container's. See #426.",
                                fresh_err
                            );
                        } else if !is_rootless {
                            fatal = Some(fresh_err);
                        } else {
                            log::warn!(
                                "proc mount unavailable ({}) with no usable fallback; \
                                 continuing without a private /proc",
                                fresh_err
                            );
                        }
                    }
                    // Remove the stash mountpoint if we made one. After a successful
                    // fresh mount it is redundant; after a fallback bind the /proc
                    // mount is an independent clone, so detaching the stash here does
                    // not affect it.
                    if proc_stashed {
                        let stash_c = CString::new(format!("/{PROC_STASH_NAME}")).unwrap();
                        libc::umount2(stash_c.as_ptr(), libc::MNT_DETACH);
                        libc::rmdir(stash_c.as_ptr());
                    }
                    if let Some(e) = fatal {
                        return Err(pre_exec_err("mount proc", e));
                    }
                }

                if mount_sys {
                    // Mount a fresh sysfs at /sys (#452).  A fresh virtual sysfs
                    // (not a host bind) matches the OCI runtime spec default and
                    // lets tools like libvirt read /sys/devices/system/cpu/online.
                    // Non-privileged containers get it read-only; privileged get rw.
                    let _ = std::fs::create_dir_all("/sys");
                    let sysfs_src = CString::new("sysfs").unwrap();
                    let sys_tgt = CString::new("/sys").unwrap();
                    let ro_flags = libc::MS_NOSUID | libc::MS_NOEXEC | libc::MS_NODEV;
                    let flags = if privileged {
                        ro_flags
                    } else {
                        ro_flags | libc::MS_RDONLY
                    };
                    let result = libc::mount(
                        sysfs_src.as_ptr(),
                        sys_tgt.as_ptr(),
                        sysfs_src.as_ptr(),
                        flags,
                        ptr::null(),
                    );
                    if result != 0 && !is_rootless && !lacks_sys_admin {
                        return Err(pre_exec_err("mount sysfs", io::Error::last_os_error()));
                    }

                    // #455: MS_MOVE the staged cgroupfs from /.cg_tmp onto
                    // /sys/fs/cgroup inside the freshly-mounted sysfs so path
                    // traversal through sysfs reaches the real cgroupfs, not sysfs's
                    // own virtual fs/cgroup/ directory.
                    if cgroup_staged {
                        let _ = std::fs::create_dir_all("/sys/fs/cgroup");
                        let cg_src = CString::new("/.cg_tmp").unwrap();
                        let cg_tgt = CString::new("/sys/fs/cgroup").unwrap();
                        let r = libc::mount(
                            cg_src.as_ptr(),
                            cg_tgt.as_ptr(),
                            ptr::null(),
                            libc::MS_MOVE,
                            ptr::null(),
                        );
                        // Capture errno immediately after MS_MOVE, before any other
                        // syscall (remount, rmdir) can clobber it (#520: rmdir() below
                        // was overwriting the real MS_MOVE failure's errno).
                        let move_err = io::Error::last_os_error();
                        if r == 0 && !privileged {
                            libc::mount(
                                ptr::null(),
                                cg_tgt.as_ptr(),
                                ptr::null(),
                                libc::MS_REMOUNT | libc::MS_BIND | libc::MS_RDONLY,
                                ptr::null(),
                            );
                        }
                        libc::rmdir(cg_src.as_ptr());
                        if r != 0 && !is_rootless && !lacks_sys_admin {
                            return Err(pre_exec_err("move cgroupfs", move_err));
                        }
                    }
                }

                // #492b: re-bind any /sys-targeted mounts that were deferred above.
                // Sysfs is now at /sys, so a bind at /sys/fs/bpf lands at the correct
                // sysfs dentry instead of the (now-shadowed) overlay dentry.
                for (stash_path, bm) in &deferred_sys_mounts {
                    use std::os::unix::ffi::OsStrExt as _;
                    let stash_c = CString::new(stash_path.as_os_str().as_bytes()).unwrap();
                    let tgt_c = CString::new(bm.target.as_os_str().as_bytes()).unwrap();

                    // Target dir must exist within sysfs (it normally does for /sys/fs/bpf).
                    let _ = std::fs::create_dir_all(&bm.target);

                    // Detach any pre-existing mount at the target (no-op if none).
                    while libc::umount2(tgt_c.as_ptr(), libc::MNT_DETACH) == 0 {}

                    // Bind from stash — now goes to (sysfs, /fs/bpf dentry).
                    let r = libc::mount(
                        stash_c.as_ptr(),
                        tgt_c.as_ptr(),
                        ptr::null(),
                        libc::MS_BIND | libc::MS_REC,
                        ptr::null(),
                    );
                    if r != 0 {
                        return Err(pre_exec_err(
                            &format!("deferred sys bind {}", bm.target.display()),
                            io::Error::last_os_error(),
                        ));
                    }

                    // Clear any inherited MS_RDONLY from the source.
                    if !bm.readonly {
                        clear_mount_rdonly(&tgt_c, &bm.target);
                    }

                    // Apply requested propagation.
                    let prop_flags = match bm.propagation {
                        MountPropagation::Private => libc::MS_PRIVATE | libc::MS_REC,
                        MountPropagation::HostToContainer => libc::MS_SLAVE | libc::MS_REC,
                        MountPropagation::Bidirectional => libc::MS_SHARED | libc::MS_REC,
                    };
                    let _ = libc::mount(
                        ptr::null(),
                        tgt_c.as_ptr(),
                        ptr::null(),
                        prop_flags,
                        ptr::null(),
                    );

                    // Detach and remove the stash.
                    let _ = libc::umount2(stash_c.as_ptr(), libc::MNT_DETACH);
                    let _ = std::fs::remove_dir(stash_path);

                    log::trace!(
                        "deferred /sys bind {}: mountinfo after re-bind:",
                        bm.target.display()
                    );
                    log_mountinfo_for_target(&bm.target);
                }

                // Mount tmpfs filesystems AFTER chroot — tmpfs has no host-side source
                for tm in &tmpfs_mounts {
                    std::fs::create_dir_all(&tm.target)
                        .map_err(|e| pre_exec_err("tmpfs mkdir", e))?;
                    let tgt_c = CString::new(tm.target.as_os_str().as_encoded_bytes()).unwrap();
                    let tmpfs_c = CString::new("tmpfs").unwrap();
                    let opts_c = CString::new(tm.options.as_bytes()).unwrap();
                    let opts_ptr = if tm.options.is_empty() {
                        ptr::null()
                    } else {
                        opts_c.as_ptr() as *const libc::c_void
                    };
                    let result = libc::mount(
                        tmpfs_c.as_ptr(),                 // source: "tmpfs"
                        tgt_c.as_ptr(),                   // target
                        tmpfs_c.as_ptr(),                 // fstype: "tmpfs"
                        libc::MS_NOSUID | libc::MS_NODEV, // flags
                        opts_ptr,                         // data: mount options
                    );
                    if result != 0 {
                        return Err(pre_exec_err(
                            &format!("tmpfs mount {}", tm.target.display()),
                            io::Error::last_os_error(),
                        ));
                    }
                }

                // Step 4.65: Propagation-only remounts (MS_SHARED, MS_SLAVE, etc.)
                // These must come after the initial mount; passing propagation flags
                // in the initial mount(2) call returns EINVAL on Linux.
                for (target, flags) in &propagation_mounts {
                    let tgt_c = CString::new(target.as_os_str().as_encoded_bytes()).unwrap();
                    let result = libc::mount(
                        ptr::null(),
                        tgt_c.as_ptr(),
                        ptr::null(),
                        *flags,
                        ptr::null(),
                    );
                    if result != 0 {
                        return Err(pre_exec_err(
                            &format!("propagation remount at {}", target.display()),
                            io::Error::last_os_error(),
                        ));
                    }
                }

                // Step 4.7: Apply sysctl settings (write to /proc/sys/)
                for (key, value) in &sysctl {
                    // Convert "net.ipv4.ip_forward" -> "/proc/sys/net/ipv4/ip_forward"
                    let proc_path = format!("/proc/sys/{}", key.replace('.', "/"));
                    let path_c = match std::ffi::CString::new(proc_path.as_bytes()) {
                        Ok(p) => p,
                        Err(_) => continue,
                    };
                    let flags = libc::O_WRONLY | libc::O_TRUNC;
                    let fd = libc::open(path_c.as_ptr(), flags, 0);
                    if fd >= 0 {
                        let bytes = value.as_bytes();
                        libc::write(fd, bytes.as_ptr() as *const libc::c_void, bytes.len());
                        libc::close(fd);
                    }
                    // Ignore errors — sysctl may not exist in this namespace
                }

                // Step 4.72: Create device nodes
                if !devices.is_empty() {
                    // Clear umask so mknod creates devices with the exact mode
                    // specified in the OCI config (not masked by the process umask).
                    let old_umask = libc::umask(0);
                    for dev in &devices {
                        let path_c =
                            match std::ffi::CString::new(dev.path.as_os_str().as_encoded_bytes()) {
                                Ok(p) => p,
                                Err(_) => continue,
                            };
                        // Create parent directory if needed (e.g. /dev/net/ for /dev/net/tun).
                        if let Some(parent) = dev.path.parent() {
                            if parent != std::path::Path::new("")
                                && parent != std::path::Path::new("/")
                            {
                                let _ = std::fs::create_dir_all(parent);
                            }
                        }
                        let type_bits: libc::mode_t = match dev.kind {
                            'b' => libc::S_IFBLK,
                            'p' => libc::S_IFIFO,
                            _ => libc::S_IFCHR, // 'c' and default
                        };
                        let devnum =
                            libc::makedev(dev.major as libc::c_uint, dev.minor as libc::c_uint);
                        let r = libc::mknod(
                            path_c.as_ptr(),
                            type_bits | (dev.mode as libc::mode_t),
                            devnum,
                        );
                        if r == 0 {
                            if dev.uid != 0 || dev.gid != 0 {
                                libc::chown(path_c.as_ptr(), dev.uid, dev.gid);
                            }
                        } else {
                            // Device may already exist — ensure correct permissions.
                            libc::chmod(path_c.as_ptr(), dev.mode as libc::mode_t);
                        }
                    }
                    libc::umask(old_umask);
                }

                // Step 4.73: Create /dev symlinks (OCI default symlinks for fresh /dev tmpfs).
                // symlink(target, linkpath) — ignore errors (may already exist).
                for (link, target) in &dev_symlinks {
                    if let (Ok(link_c), Ok(tgt_c)) = (
                        CString::new(link.as_os_str().as_encoded_bytes()),
                        CString::new(target.as_os_str().as_encoded_bytes()),
                    ) {
                        libc::symlink(tgt_c.as_ptr(), link_c.as_ptr());
                    }
                }

                // Step 4.74: Refresh the dynamic linker cache for directories named by
                // the CDI update-ldcache hook (see CdiHook::update_ldcache_folder()).
                // Libraries dropped in by create-symlinks above are otherwise invisible
                // to dlopen-based resolution (Triton, PyTorch's inductor backend, etc.)
                // until /etc/ld.so.cache is regenerated — see #529. Runs the container's
                // own ldconfig (tried at its common install paths), not the host's.
                // Best-effort: a missing ldconfig binary is not fatal.
                for folder in &ldconfig_folders {
                    if let Ok(folder_c) = CString::new(folder.as_os_str().as_encoded_bytes()) {
                        for candidate in [
                            "/sbin/ldconfig",
                            "/usr/sbin/ldconfig",
                            "/bin/ldconfig",
                            "/usr/bin/ldconfig",
                        ] {
                            let prog_c = CString::new(candidate).unwrap();
                            let argv = [prog_c.as_ptr(), folder_c.as_ptr(), ptr::null()];
                            let pid = libc::fork();
                            if pid == 0 {
                                libc::execv(prog_c.as_ptr(), argv.as_ptr());
                                libc::_exit(127);
                            } else if pid > 0 {
                                let mut status: libc::c_int = 0;
                                libc::waitpid(pid, &mut status, 0);
                                if libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0 {
                                    break;
                                }
                            }
                        }
                    }
                }

                // Step 4.8: Mask sensitive paths
                if !masked_paths.is_empty() {
                    let dev_null = CString::new("/dev/null").unwrap();
                    let tmpfs = CString::new("tmpfs").unwrap();
                    for path in &masked_paths {
                        let path_c = match CString::new(path.as_os_str().as_encoded_bytes()) {
                            Ok(p) => p,
                            Err(_) => continue, // Skip paths with null bytes
                        };

                        // Try binding /dev/null over the path (works for files).
                        // If ENOTDIR, the target is a directory — mount a read-only tmpfs
                        // instead so its contents are hidden. If ENOENT, path doesn't
                        // exist, skip silently.
                        let result = libc::mount(
                            dev_null.as_ptr(),
                            path_c.as_ptr(),
                            ptr::null(),
                            libc::MS_BIND,
                            ptr::null(),
                        );
                        if result != 0 && *libc::__errno_location() == libc::ENOTDIR {
                            libc::mount(
                                tmpfs.as_ptr(),
                                path_c.as_ptr(),
                                tmpfs.as_ptr(),
                                libc::MS_RDONLY,
                                ptr::null(),
                            );
                        }
                    }
                }

                // Step 4.82: Make specific paths read-only (linux.readonlyPaths)
                if !readonly_paths.is_empty() {
                    for path in &readonly_paths {
                        let path_c = match CString::new(path.as_os_str().as_encoded_bytes()) {
                            Ok(p) => p,
                            Err(_) => continue,
                        };
                        // First bind-mount the path to itself to create a separate mount point,
                        // then remount it read-only.
                        let r = libc::mount(
                            path_c.as_ptr(),
                            path_c.as_ptr(),
                            ptr::null(),
                            libc::MS_BIND,
                            ptr::null(),
                        );
                        if r != 0 {
                            continue;
                        } // path may not exist; skip
                        libc::mount(
                            ptr::null(),
                            path_c.as_ptr(),
                            ptr::null(),
                            libc::MS_REMOUNT | libc::MS_BIND | libc::MS_RDONLY,
                            ptr::null(),
                        );
                        // Ignore remount errors (e.g. already read-only)
                    }
                }

                // Step 4.85: Make rootfs read-only if requested.
                // MUST come after all mounts (/proc, /sys, /dev, masked paths).
                // The self-bind done before pivot_root made "/" a bind-mount,
                // so MS_REMOUNT|MS_RDONLY succeeds here.
                if readonly_rootfs {
                    let root = CString::new("/").unwrap();
                    let result = libc::mount(
                        ptr::null(),                                        // source: NULL (remount)
                        root.as_ptr(),                                      // target: /
                        ptr::null(), // fstype: NULL (remount)
                        libc::MS_REMOUNT | libc::MS_RDONLY | libc::MS_BIND, // remount readonly
                        ptr::null(), // data: NULL
                    );
                    if result != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }

                // Step 4.855: Join path-specified namespaces.
                //
                // MUST come before capability drop (step 4.86) because setns(2)
                // requires CAP_SYS_ADMIN, which we still have at this point.
                // MUST come after all mount operations so that the filesystem
                // has been configured before we switch namespaces.
                // PID namespace joins are handled earlier (step 1.65 double-fork).
                for (fd, ns) in &join_ns_fds {
                    if *ns == Namespace::PID {
                        // Handled at step 1.65 via double-fork.
                        continue;
                    }
                    let result = libc::setns(*fd, 0);
                    if result != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }

                // Step 4.9: Set resource limits BEFORE capability drops.
                //
                // MUST come before step 4.86 (capability drops) because raising a
                // rlimit hard limit requires CAP_SYS_RESOURCE, which is dropped at
                // step 4.86.  On many systems the inherited hard limit for RLIMIT_CORE
                // is 0 (systemd default), so OCI configs requesting a higher hard limit
                // would fail with EPERM if setrlimit ran after capset.
                for limit in &rlimits {
                    let rlimit = libc::rlimit {
                        rlim_cur: limit.soft,
                        rlim_max: limit.hard,
                    };
                    let result = libc::setrlimit(limit.resource, &rlimit);
                    if result != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }

                // Step 4.848: Apply Landlock (NNP=false path, CAP_SYS_ADMIN still held).
                //
                // landlock_restrict_self(2) requires either CAP_SYS_ADMIN or NNP.
                // On this path we still hold CAP_SYS_ADMIN (caps dropped at 4.86).
                // Must run before seccomp at step 4.849 (Landlock syscalls 444-446
                // are not in the Docker default seccomp allowlist).
                if !no_new_privileges && !landlock_rules.is_empty() {
                    crate::landlock::apply_landlock(&landlock_rules)?;
                }

                // Step 4.849: Apply seccomp early when no_new_privileges=false.
                //
                // When no_new_privileges=false we still hold CAP_SYS_ADMIN here
                // (capabilities have not yet been dropped), so seccomp can be
                // applied via apply_filter_no_nnp() — which does NOT set
                // PR_SET_NO_NEW_PRIVS — preserving the NNP=0 state as required
                // by the OCI spec when noNewPrivileges=false.
                // When no_new_privileges=true, NNP is set at step 6.5 and seccomp
                // is applied at step 7 after the capability drop.
                if !no_new_privileges {
                    if let Some(ref filter) = seccomp_filter {
                        crate::seccomp::apply_filter_no_nnp(filter)?;
                    }
                }

                // Step 4.850: Install user_notif filter (NNP=false path).
                //
                // Installed AFTER the regular filter so the kernel evaluates it FIRST
                // (LIFO filter chain).  Returns a notification fd which is sent to the
                // parent supervisor thread via SCM_RIGHTS.  Requires CAP_SYS_ADMIN
                // (still held here since caps are dropped at step 4.86).
                if !no_new_privileges && !user_notif_bpf.is_empty() {
                    let notif_fd = crate::notif::install_user_notif_filter(&user_notif_bpf)?;
                    crate::notif::send_notif_fd(notif_child_sock, notif_fd)?;
                    libc::close(notif_fd);
                    libc::close(notif_child_sock);
                }

                // Step 4.86: Drop bounding capability set.
                //
                // MUST come after all mount operations (masked paths, readonly
                // paths, readonly rootfs) AND namespace joins because those
                // require CAP_SYS_ADMIN.
                //
                // Only PR_CAPBSET_DROP is done here; capset() (which sets
                // effective/permitted/inheritable) is deferred to step 8.6,
                // AFTER setuid().  Reason: capset() before setuid() zeros the
                // effective set (including CAP_SETUID), causing the subsequent
                // setuid(non-root) to fail with EPERM.  PR_CAPBSET_DROP does
                // not require any capability and is safe to call here.
                if let Some(keep_caps) = capabilities {
                    const PR_CAPBSET_DROP: i32 = 24;
                    for cap in 0..41u64 {
                        let cap_bit = 1u64 << cap;
                        if !keep_caps.contains(Capability::from_bits_truncate(cap_bit)) {
                            let result = libc::prctl(PR_CAPBSET_DROP, cap, 0, 0, 0);
                            if result != 0 {
                                let err = io::Error::last_os_error();
                                if err.raw_os_error() != Some(libc::EINVAL) {
                                    return Err(err);
                                }
                            }
                        }
                    }
                }

                // Step 4.87: Raise ambient capabilities.
                // Must come after capset() — the cap must already be in inheritable+permitted.
                if !ambient_cap_numbers.is_empty() {
                    const PR_CAP_AMBIENT: i32 = 47;
                    const PR_CAP_AMBIENT_RAISE: libc::c_ulong = 2;
                    for &cap_num in &ambient_cap_numbers {
                        libc::prctl(
                            PR_CAP_AMBIENT,
                            PR_CAP_AMBIENT_RAISE,
                            cap_num as libc::c_ulong,
                            0,
                            0,
                        );
                    }
                }

                // Step 4.88: OOM score adjustment.
                if let Some(score) = oom_score_adj {
                    let score_str = format!("{}", score);
                    let fd = libc::open(
                        c"/proc/self/oom_score_adj".as_ptr(),
                        libc::O_WRONLY | libc::O_CLOEXEC,
                        0,
                    );
                    if fd >= 0 {
                        libc::write(
                            fd,
                            score_str.as_ptr() as *const libc::c_void,
                            score_str.len(),
                        );
                        libc::close(fd);
                    }
                }

                // Step 5: Run user-provided pre_exec callback
                // MUST run before setuid — exec's callback does setns(CLONE_NEWNS)
                // which requires CAP_SYS_ADMIN.
                if let Some(ref callback) = user_pre_exec {
                    callback()?;
                }

                // Step 6.5: (previously set PR_SET_NO_NEW_PRIVS here — deferred to 8.7)
                //
                // NNP used to be set at this point so that the seccomp install at
                // step 7 could proceed without CAP_SYS_ADMIN.  However, NNP before
                // setuid blocks PR_CAP_AMBIENT_RAISE at step 8.6 unconditionally —
                // even when the cap is already in the ambient set — breaking any
                // container process that uses Go's SysProcAttr.AmbientCaps (#447).
                //
                // Fix: seccomp (step 7) now uses apply_filter_no_nnp() (CAP_SYS_ADMIN
                // path, still available here before setuid).  NNP is deferred to
                // step 8.7, after setuid + capset + ambient re-raise.

                // Step 6.6: PTY slave setup for OCI terminal mode.
                // When the caller allocated a PTY (process.terminal = true), wire the
                // slave fd as stdin/stdout/stderr and make it the controlling terminal.
                if let Some(slave_fd) = pty_slave {
                    libc::setsid();
                    libc::dup2(slave_fd, 0);
                    libc::dup2(slave_fd, 1);
                    libc::dup2(slave_fd, 2);
                    libc::ioctl(slave_fd, libc::TIOCSCTTY, 0);
                    if slave_fd > 2 {
                        libc::close(slave_fd);
                    }
                }

                // Step 6.55: Apply Landlock (NNP=true path; NNP set at 6.5 satisfies
                // the restriction requirement for landlock_restrict_self).
                // Must run before seccomp at step 7.
                if no_new_privileges && !landlock_rules.is_empty() {
                    crate::landlock::apply_landlock(&landlock_rules)?;
                }

                // Step 6.56: Write MAC (AppArmor / SELinux) exec labels via the
                // pre-opened attr fds (opened at step 3.9, before chroot).
                // Must run after all privilege drops + NNP but BEFORE seccomp, so
                // no seccomp filter can block the write(2) call.
                // fd == -1 means the LSM is not running; write_mac_attr is a no-op.
                if let Some(ref profile) = apparmor_profile {
                    // AppArmor exec attr requires "exec <profile>" format (same as runc).
                    let aa_label = format!("exec {}", profile);
                    crate::mac::write_mac_attr(apparmor_attr_fd, &aa_label)?;
                }
                if let Some(ref label) = selinux_label {
                    crate::mac::write_mac_attr(selinux_attr_fd, label)?;
                }

                // Step 7: Apply seccomp filter (no_new_privileges=true path only).
                // When no_new_privileges=false, seccomp was applied at step 4.849 using
                // CAP_SYS_ADMIN (before capability drops), so no action needed here.
                //
                // Two sub-paths based on whether ambient caps need re-raising after setuid:
                //
                // A) No ambient caps (common case): set NNP now, then apply the filter.
                //    This is the standard approach (runc, containerd) — NNP satisfies the
                //    kernel's privilege check without needing CAP_SYS_ADMIN (#461).
                //    Step 8.7 repeats the NNP prctl (idempotent, harmless).
                //
                // B) Ambient caps present: NNP must stay deferred until step 8.7 so that
                //    PR_CAP_AMBIENT_RAISE at step 8.5 (post-setuid) still works (#447).
                //    Use CAP_SYS_ADMIN (still held here) via apply_filter_no_nnp().
                if no_new_privileges {
                    if let Some(ref filter) = seccomp_filter {
                        if ambient_cap_numbers.is_empty() {
                            // Path A: set NNP first — always reliable (#461).
                            const PR_SET_NO_NEW_PRIVS: i32 = 38;
                            let r = libc::prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
                            if r != 0 {
                                return Err(pre_exec_err(
                                    "PR_SET_NO_NEW_PRIVS",
                                    io::Error::last_os_error(),
                                ));
                            }
                        }
                        // NNP now set (path A) or CAP_SYS_ADMIN still held (path B):
                        // either satisfies the kernel's seccomp privilege check.
                        crate::seccomp::apply_filter_no_nnp(filter)?;
                    }
                }

                // Step 7.1: Install user_notif filter (NNP=true path).
                //
                // Uses CAP_SYS_ADMIN (still held here; NNP is deferred to step 8.7).
                // Installed after regular seccomp (LIFO → evaluated first by kernel).
                if no_new_privileges && !user_notif_bpf.is_empty() {
                    let notif_fd = crate::notif::install_user_notif_filter(&user_notif_bpf)?;
                    crate::notif::send_notif_fd(notif_child_sock, notif_fd)?;
                    libc::close(notif_fd);
                    libc::close(notif_child_sock);
                }

                // Step 8: OCI create/start synchronization.
                // Signals the parent that setup is complete (writes PID to ready_write_fd),
                // then blocks on accept(listen_fd) until "pelagos start" connects.
                // After receiving the start byte, pre_exec returns → exec happens.
                if let Some((ready_w, listen_fd)) = oci_sync {
                    // Write our PID (4 bytes, native-endian) to signal "created".
                    let pid: i32 = libc::getpid();
                    let pid_bytes = pid.to_ne_bytes();
                    libc::write(ready_w, pid_bytes.as_ptr() as *const libc::c_void, 4);
                    libc::close(ready_w);

                    // Block until "pelagos start" connects and sends one byte.
                    let conn = libc::accept4(listen_fd, ptr::null_mut(), ptr::null_mut(), 0);
                    if conn >= 0 {
                        let mut buf = [0u8; 1];
                        libc::read(conn, buf.as_mut_ptr() as *mut libc::c_void, 1);
                        libc::close(conn);
                    }
                    libc::close(listen_fd);
                }

                // Step 8.5: Set UID/GID after OCI sync.
                // Placed AFTER the OCI sync so that "pelagos create" succeeds (container
                // reaches "created" state) even when the target UID is not yet mapped in
                // the user namespace at setup time.  All privileged operations (mounts,
                // chroot, /proc, capabilities, ns joins) have already completed above.

                // Set supplementary groups before setgid/setuid (requires root).
                if !additional_gids.is_empty() {
                    let result = libc::setgroups(additional_gids.len(), additional_gids.as_ptr());
                    if result != 0 {
                        return Err(pre_exec_err("setgroups", io::Error::last_os_error()));
                    }
                }

                // Apply umask if specified.
                if let Some(mask) = umask_val {
                    libc::umask(mask);
                }

                // When switching to a non-root UID, setuid(2) clears both the
                // effective and ambient capability sets.  It also clears the
                // permitted set UNLESS PR_SET_KEEPCAPS is set beforehand.
                // Set it whenever a capability mask is in play (either ambient
                // caps to re-raise or an explicit cap set to apply at step 8.6).
                // (PR_SET_KEEPCAPS is cleared automatically on exec(2).)
                if uid.is_some_and(|u| u != 0)
                    && (!ambient_cap_numbers.is_empty() || capabilities.is_some())
                {
                    const PR_SET_KEEPCAPS: i32 = 8;
                    libc::prctl(PR_SET_KEEPCAPS, 1, 0, 0, 0);
                }

                if let Some(gid_val) = gid {
                    let result = libc::setgid(gid_val);
                    if result != 0 {
                        return Err(pre_exec_err("setgid", io::Error::last_os_error()));
                    }
                }
                if let Some(uid_val) = uid {
                    let result = libc::setuid(uid_val);
                    if result != 0 {
                        return Err(pre_exec_err("setuid", io::Error::last_os_error()));
                    }
                }

                // Step 8.6: Apply capability set after setuid.
                //
                // capset() is placed here (not at step 4.86) so that setuid()
                // still has CAP_SETUID when it runs.  PR_SET_KEEPCAPS (step 8.5)
                // keeps the permitted set intact through the UID switch so that
                // we can still capset to the desired mask.  When running as root
                // (uid == None or uid == 0), setuid is skipped and capabilities
                // are not needed for capset, so calling it here is also correct.
                if let Some(keep_caps) = capabilities {
                    let bits = keep_caps.bits();
                    let lo = bits as u32;
                    let hi = (bits >> 32) as u32;

                    #[repr(C)]
                    struct CapHeader {
                        version: u32,
                        pid: i32,
                    }
                    #[repr(C)]
                    struct CapData {
                        effective: u32,
                        permitted: u32,
                        inheritable: u32,
                    }

                    let header = CapHeader {
                        version: 0x2008_0522,
                        pid: 0,
                    };
                    let data = [
                        CapData {
                            effective: lo,
                            permitted: lo,
                            inheritable: lo,
                        },
                        CapData {
                            effective: hi,
                            permitted: hi,
                            inheritable: hi,
                        },
                    ];

                    let ret =
                        libc::syscall(libc::SYS_capset, &header as *const CapHeader, data.as_ptr());
                    if ret != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }

                // Re-raise ambient capabilities after setuid.
                // setuid() to a non-root UID clears the ambient capability set.
                // With PR_SET_KEEPCAPS set above, the permitted set is preserved,
                // so raising ambient (requires cap in both permitted+inheritable) works.
                for &cap_num in &ambient_cap_numbers {
                    libc::prctl(
                        libc::PR_CAP_AMBIENT,
                        libc::PR_CAP_AMBIENT_RAISE as libc::c_ulong,
                        cap_num as libc::c_ulong,
                        0,
                        0,
                    );
                }

                // Step 8.7: Set no-new-privileges after all capability setup.
                //
                // Deferred from step 6.5 so that PR_CAP_AMBIENT_RAISE above
                // succeeds: the kernel unconditionally blocks ambient cap raising
                // when no_new_privs=1, regardless of whether the cap is already
                // in the ambient set (see #447).  NNP is always cleared on execve,
                // so deferring it here does not change the container's observable
                // security posture — the cap set was established above.
                if no_new_privileges {
                    const PR_SET_NO_NEW_PRIVS: i32 = 38;
                    let result = libc::prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
                    if result != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }

                Ok(())
            });
        }

        // Spawn the idmap helper thread when uid/gid maps must be written by the parent.
        // Two cases share the same pipe mechanism:
        //   use_id_helpers: rootless containers — parent runs newuidmap/newgidmap.
        //   needs_parent_idmap: root-created user namespace — parent writes maps directly
        //     because the child loses CAP_SETUID in the parent namespace after unshare.
        if use_id_helpers || needs_parent_idmap {
            let uid_maps_h = self.uid_maps.clone();
            let gid_maps_h = self.gid_maps.clone();
            let ready_r = idmap_ready_r;
            let done_w = idmap_done_w;
            let via_helpers = use_id_helpers;

            std::thread::spawn(move || {
                let mut pid_bytes = [0u8; 4];
                let n =
                    unsafe { libc::read(ready_r, pid_bytes.as_mut_ptr() as *mut libc::c_void, 4) };
                unsafe { libc::close(ready_r) };
                if n != 4 {
                    unsafe { libc::close(done_w) };
                    return;
                }
                let child_pid = u32::from_ne_bytes(pid_bytes);

                // 0x01 = maps written successfully; 0x00 = failure (child must abort).
                let status: u8 = if via_helpers {
                    let mut ok = true;
                    if let Err(e) = crate::idmap::apply_uid_map(child_pid, &uid_maps_h) {
                        log::warn!("newuidmap failed: {}", e);
                        ok = false;
                    }
                    if let Err(e) = crate::idmap::apply_gid_map(child_pid, &gid_maps_h) {
                        log::warn!("newgidmap failed: {}", e);
                        ok = false;
                    }
                    u8::from(ok)
                } else {
                    // Write uid_map/gid_map directly from the parent (root has CAP_SETUID).
                    if !uid_maps_h.is_empty() {
                        let path = format!("/proc/{}/uid_map", child_pid);
                        let content: String = uid_maps_h
                            .iter()
                            .map(|m| format!("{} {} {}\n", m.inside, m.outside, m.count))
                            .collect();
                        if let Err(e) = std::fs::write(&path, content.as_bytes()) {
                            log::warn!("write uid_map for pid {}: {}", child_pid, e);
                        }
                    }
                    if !gid_maps_h.is_empty() {
                        // A root parent holding CAP_SETGID may write the gid_map while
                        // /proc/pid/setgroups stays "allow". Leaving it "allow" lets the
                        // container call setgroups(2) — required by apt (drops privileges
                        // to _apt), su, and other tools. Only the unprivileged path must
                        // write "deny" before an own-id gid_map. Denying here broke
                        // `apt-get` in nested/in-pod builds once #432 removed the
                        // privileged workaround (setgroups EPERM → "Method http died").
                        const CAP_SETGID: u32 = 6;
                        if !has_effective_cap(CAP_SETGID) {
                            let sg_path = format!("/proc/{}/setgroups", child_pid);
                            let _ = std::fs::write(&sg_path, b"deny\n");
                        }
                        let path = format!("/proc/{}/gid_map", child_pid);
                        let content: String = gid_maps_h
                            .iter()
                            .map(|m| format!("{} {} {}\n", m.inside, m.outside, m.count))
                            .collect();
                        if let Err(e) = std::fs::write(&path, content.as_bytes()) {
                            log::warn!("write gid_map for pid {}: {}", child_pid, e);
                        }
                    }
                    1u8
                };

                unsafe { libc::write(done_w, [status].as_ptr() as *const libc::c_void, 1) };
                unsafe { libc::close(done_w) };
            });
        }

        // Spawn the pasta helper thread *before* self.inner.spawn() below, so it
        // runs concurrently with that blocking call — same reasoning as the
        // idmap helper thread above. It reads the child's announced pid, hands
        // it to `pasta` via setup_pasta_network, and signals go-ahead; the
        // result (including the process handle needed for teardown) comes back
        // over `pasta_result_rx` once available.
        let pasta_result_rx = if is_pasta {
            let (result_tx, result_rx) = std::sync::mpsc::channel();
            let ready_r = pasta_pid_r;
            let go_w = pasta_go_w;
            let port_forwards = self.port_forwards.clone();
            std::thread::spawn(move || {
                let mut pid_bytes = [0u8; 4];
                let n =
                    unsafe { libc::read(ready_r, pid_bytes.as_mut_ptr() as *mut libc::c_void, 4) };
                unsafe { libc::close(ready_r) };
                if n != 4 {
                    let _ = result_tx.send(Err(io::Error::other(
                        "pasta: container process exited before namespace setup completed",
                    )));
                    unsafe { libc::close(go_w) };
                    return;
                }
                let pid = u32::from_ne_bytes(pid_bytes);
                let setup_result = crate::network::setup_pasta_network(pid, &port_forwards);
                let status: u8 = u8::from(setup_result.is_ok());
                let _ = result_tx.send(setup_result);
                unsafe { libc::write(go_w, [status].as_ptr() as *const libc::c_void, 1) };
                unsafe { libc::close(go_w) };
            });
            Some(result_rx)
        } else {
            None
        };

        // Spawn the process
        let child_inner = match self.inner.spawn() {
            Ok(c) => c,
            Err(e) => {
                if use_id_helpers || needs_parent_idmap {
                    // Close child-side pipe ends to unblock the helper thread.
                    unsafe { libc::close(idmap_ready_w) };
                    unsafe { libc::close(idmap_done_r) };
                }
                if is_pasta {
                    unsafe { libc::close(pasta_pid_w) };
                    unsafe { libc::close(pasta_go_r) };
                    // If pasta setup itself caused the pre_exec failure, surface
                    // its detailed error instead of the generic message the
                    // child could report (it only knows a 0/1 go/no-go byte).
                    if let Some(rx) = pasta_result_rx {
                        if let Ok(Err(pasta_err)) = rx.recv() {
                            return Err(Error::Io(pasta_err));
                        }
                    }
                }
                return Err(Error::Spawn(e));
            }
        };

        // Close child-side pipe ends in the parent (child inherited them via fork).
        if use_id_helpers || needs_parent_idmap {
            unsafe { libc::close(idmap_ready_w) };
            unsafe { libc::close(idmap_done_r) };
        }
        if is_pasta {
            unsafe { libc::close(pasta_pid_w) };
            unsafe { libc::close(pasta_go_r) };
        }

        // Keep join_ns_files alive until here so file descriptors remain valid
        drop(join_ns_files);

        // For rootless containers, set up the cgroup parent-side (user namespace
        // cgroup delegation; cannot be done in pre_exec).
        // For root containers with a PID namespace, the grandchild (PID 1 in its own
        // namespace) cannot write its host PID to cgroup.procs from within any
        // namespaced context — we do it here from the host process after spawn.
        // For root containers without a PID namespace, the child wrote its own PID
        // at step 0 in pre_exec (while still in the host cgroup namespace) — nothing
        // extra needed.
        let cgroup_pid = find_container_pid(child_inner.id()).unwrap_or_else(|| child_inner.id());
        if let Some(ref procs_path) = parent_cgroup_procs_path {
            let pid_str = format!("{}\n", cgroup_pid);
            if let Err(e) = std::fs::write(procs_path, pid_str.as_bytes()) {
                log::warn!("cgroup self-assign (parent): {}: {}", procs_path, e);
            }
        }
        let cgroup = if let Some(ref cfg) = self.cgroup_config {
            if is_rootless {
                match crate::cgroup_rootless::setup_rootless_cgroup(cfg, cgroup_pid) {
                    Ok(cg) => Some(CgroupHandle::Rootless(cg)),
                    Err(e) => {
                        log::warn!("rootless cgroup setup failed, skipping: {}", e);
                        None
                    }
                }
            } else {
                // The cgroup was pre-created; for PID-namespace containers the parent
                // wrote cgroup_pid above; for non-PID containers the child wrote its own
                // PID at step 0 in pre_exec — just return the handle.
                pre_cgroup_handle.map(CgroupHandle::Root)
            }
        } else {
            None
        };

        // Bridge networking was fully set up before fork; nothing to do here.
        let network = bridge_network;

        // Pasta: the helper thread spawned before self.inner.spawn() above has
        // already handed the child's announced pid to `pasta` and signalled it
        // to proceed (or to abort, on failure — in which case self.inner.spawn()
        // itself would have returned Err and we would not be here). Its result,
        // including the PastaSetup process handle needed for teardown, is
        // waiting on the channel by now.
        //
        // In root mode the child additionally bind-mounts its own netns to
        // /run/pelagos/pasta-ns/{pid} in pre_exec (step 1.61), before exec, so
        // setup_pasta_network works even independent of this synchronization.
        let pasta: Option<crate::network::PastaSetup> = if let Some(rx) = pasta_result_rx {
            match rx.recv() {
                Ok(Ok(setup)) => Some(setup),
                Ok(Err(e)) => return Err(Error::Io(e)),
                Err(_) => {
                    return Err(Error::Io(io::Error::other(
                        "pasta setup thread disconnected unexpectedly",
                    )));
                }
            }
        } else {
            None
        };

        // Receive the user_notif fd from the child and start the supervisor thread.
        // The child sent it via SCM_RIGHTS in pre_exec; we block here briefly until it
        // arrives (pre_exec runs immediately after fork, so the wait is negligible).
        let supervisor_thread: Option<std::thread::JoinHandle<()>> =
            if let Some(handler) = user_notif_handler {
                unsafe { libc::close(notif_child_sock) }; // parent doesn't use the child end
                match crate::notif::recv_notif_fd(notif_parent_sock) {
                    Ok(notif_fd) => {
                        unsafe { libc::close(notif_parent_sock) };
                        Some(std::thread::spawn(move || {
                            crate::notif::run_supervisor_loop(notif_fd, handler);
                            unsafe { libc::close(notif_fd) };
                        }))
                    }
                    Err(e) => {
                        log::warn!("failed to receive user_notif fd: {}", e);
                        unsafe { libc::close(notif_parent_sock) };
                        None
                    }
                }
            } else {
                if notif_parent_sock >= 0 {
                    unsafe { libc::close(notif_parent_sock) };
                }
                None
            };

        Ok(Child {
            inner: ChildInner::Process(child_inner),
            cgroup,
            network,
            secondary_networks,
            pasta,
            overlay_merged_dir,
            overlay_alias_dir,
            native_overlay_host_mounted,
            dns_temp_dir,
            hosts_temp_dir,
            fuse_overlay_child,
            fuse_overlay_merged,
            supervisor_thread,
        })
    }

    /// Inner implementation: spawn a Wasm module through an external runtime.
    ///
    /// Called by `spawn()` when a WASI config is present or magic bytes are detected.
    /// Bypasses the Linux fork/namespace path entirely; the Wasm runtime process
    /// is wrapped in a `Child` with all Linux-specific fields set to `None`.
    fn spawn_wasm_impl(
        self,
        prog_path: std::path::PathBuf,
        wasi: crate::wasm::WasiConfig,
    ) -> Result<Child, Error> {
        // ── Embedded path: in-process wasmtime (no subprocess) ──
        //
        // When Stdio::Piped is requested we create OS pipes and pass the write
        // ends to wasmtime via OutputFile, returning the read ends as
        // ChildStdout/ChildStderr.  This ensures that in detached mode (where
        // the watcher's fd 1/2 are redirected to /dev/null) the Wasm module's
        // output still reaches the log relay threads.
        //
        // When Stdio::Inherit (the default), wasmtime inherits the process
        // stdio directly — the old behaviour, correct for interactive use.
        #[cfg(feature = "embedded-wasm")]
        {
            use std::os::unix::io::FromRawFd as _;

            // Create a pipe for stdout if Piped was requested.
            let (stdout_r_fd, stdout_w_file) = if self.stdio_out == Stdio::Piped {
                let mut fds = [-1i32; 2];
                unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
                (
                    Some(fds[0]),
                    Some(unsafe { std::fs::File::from_raw_fd(fds[1]) }),
                )
            } else {
                (None, None)
            };

            // Create a pipe for stderr if Piped was requested.
            let (stderr_r_fd, stderr_w_file) = if self.stdio_err == Stdio::Piped {
                let mut fds = [-1i32; 2];
                unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
                (
                    Some(fds[0]),
                    Some(unsafe { std::fs::File::from_raw_fd(fds[1]) }),
                )
            } else {
                (None, None)
            };

            let extra_args: Vec<std::ffi::OsString> =
                self.inner.get_args().map(|a| a.to_owned()).collect();
            let handle = std::thread::spawn(move || {
                crate::wasm::run_wasm_embedded(
                    &prog_path,
                    &extra_args,
                    &wasi,
                    stdout_w_file,
                    stderr_w_file,
                )
            });

            let child_stdout = stdout_r_fd.map(|fd| unsafe {
                std::process::ChildStdout::from(std::os::fd::OwnedFd::from_raw_fd(fd))
            });
            let child_stderr = stderr_r_fd.map(|fd| unsafe {
                std::process::ChildStderr::from(std::os::fd::OwnedFd::from_raw_fd(fd))
            });

            return Ok(Child {
                inner: ChildInner::Embedded {
                    handle: Some(handle),
                    stdout: child_stdout,
                    stderr: child_stderr,
                },
                cgroup: None,
                network: None,
                secondary_networks: Vec::new(),
                pasta: None,
                overlay_merged_dir: None,
                overlay_alias_dir: None,
                native_overlay_host_mounted: false,
                dns_temp_dir: None,
                hosts_temp_dir: None,
                fuse_overlay_child: None,
                fuse_overlay_merged: None,
                supervisor_thread: None,
            });
        }

        // ── Subprocess path: used when embedded-wasm feature is off ──
        // When embedded-wasm is on the block above always returns; this code is
        // unreachable in that configuration but must remain for type-checking.
        #[allow(unreachable_code)]
        {
            let extra_args: Vec<std::ffi::OsString> =
                self.inner.get_args().map(|a| a.to_owned()).collect();

            let stdin: std::process::Stdio = self.stdio_in.into();
            let stdout: std::process::Stdio = self.stdio_out.into();
            let stderr: std::process::Stdio = self.stdio_err.into();

            let inner =
                crate::wasm::spawn_wasm(&prog_path, &extra_args, &wasi, stdin, stdout, stderr)
                    .map_err(Error::Io)?;

            Ok(Child {
                inner: ChildInner::Process(inner),
                cgroup: None,
                network: None,
                secondary_networks: Vec::new(),
                pasta: None,
                overlay_merged_dir: None,
                overlay_alias_dir: None,
                native_overlay_host_mounted: false,
                dns_temp_dir: None,
                hosts_temp_dir: None,
                fuse_overlay_child: None,
                fuse_overlay_merged: None,
                supervisor_thread: None,
            })
        }
    }

    /// Spawn the container with a PTY for proper session isolation.
    ///
    /// Allocates a PTY master/slave pair. The slave becomes the container's
    /// controlling terminal (stdin/stdout/stderr). The parent holds the master
    /// and uses it to relay I/O to/from the user's terminal.
    ///
    /// Returns an [`crate::pty::InteractiveSession`] — call `.run()` on it to
    /// start the relay loop, which blocks until the container exits.
    ///
    /// # Differences from `spawn()`
    ///
    /// - The container gets its own session (`setsid`) and controlling terminal
    /// - Signals (Ctrl+C, Ctrl+Z) are scoped to the container's session only
    /// - Terminal settings (colors, readline) are fully isolated
    pub fn spawn_interactive(mut self) -> Result<crate::pty::InteractiveSession, Error> {
        use std::os::fd::AsRawFd;

        // Allocate PTY pair in the parent before fork.
        // master: parent holds this and relays I/O through it.
        // slave:  child's stdin/stdout/stderr will be wired to this.
        let pty = nix::pty::openpty(None, None).map_err(|e| Error::Io(io::Error::from(e)))?;

        let master = pty.master;
        let slave = pty.slave;

        let slave_raw_fd = slave.as_raw_fd();
        let master_raw_fd = master.as_raw_fd();

        // Mark master CLOEXEC so the child doesn't accidentally inherit it
        unsafe {
            libc::fcntl(master_raw_fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }

        // Ensure slave is NOT CLOEXEC — it must survive exec in the child
        unsafe {
            let flags = libc::fcntl(slave_raw_fd, libc::F_GETFD);
            libc::fcntl(slave_raw_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
        }

        // --- From here, identical setup to spawn() except we capture slave_raw_fd ---

        // Privileged mode: all capabilities, no seccomp.
        if self.privileged {
            self.capabilities = None;
            self.seccomp_profile = None;
            self.seccomp_program = None;
        }

        let seccomp_filter: Option<seccompiler::BpfProgram> =
            if let Some(prog) = self.seccomp_program.take() {
                Some(prog)
            } else if let Some(profile) = &self.seccomp_profile {
                match profile {
                    SeccompProfile::Docker => {
                        Some(crate::seccomp::docker_default_filter().map_err(Error::Seccomp)?)
                    }
                    SeccompProfile::DockerWithIoUring => {
                        Some(crate::seccomp::docker_iouring_filter().map_err(Error::Seccomp)?)
                    }
                    SeccompProfile::Minimal => {
                        Some(crate::seccomp::minimal_filter().map_err(Error::Seccomp)?)
                    }
                    SeccompProfile::None => None,
                }
            } else {
                None
            };

        let join_ns_files: Vec<(File, Namespace)> = self
            .join_namespaces
            .iter()
            .map(|(path, ns)| File::open(path).map(|f| (f, *ns)).map_err(Error::Io))
            .collect::<Result<Vec<_>, _>>()?;

        let join_ns_fds: Vec<(i32, Namespace)> = join_ns_files
            .iter()
            .map(|(f, ns)| (f.as_raw_fd(), *ns))
            .collect();

        // Detect rootless mode and auto-configure (same logic as spawn()).
        // "uid 0 without CAP_SYS_ADMIN" (nested/in-pod) also needs a user
        // namespace — see has_effective_cap_sys_admin() and #426.
        let is_rootless = unsafe { libc::getuid() } != 0;
        let lacks_sys_admin = !has_effective_cap_sys_admin();
        let needs_user_ns = is_rootless || lacks_sys_admin;
        if needs_user_ns && !is_rootless {
            log::info!(
                "uid 0 without CAP_SYS_ADMIN (nested/in-pod) — creating a user \
                 namespace so container namespaces can be unshared"
            );
        }
        let joining_user_ns = self
            .join_namespaces
            .iter()
            .any(|(_, ns)| *ns == Namespace::USER);
        if needs_user_ns && !joining_user_ns && !self.skip_rootless_user_ns {
            // Pre-flight: catch host configurations that will fail with a
            // confusing EACCES on /proc/self/setgroups and emit a targeted
            // hint instead. Pure UX; bypassed by PELAGOS_SKIP_ROOTLESS_CHECK=1.
            // Only for true rootless (uid ≠ 0); uid-0 nested maps 0→0.
            if is_rootless {
                crate::rootless_check::check()
                    .map_err(|e| Error::Io(io::Error::other(e.to_string())))?;
            }
            self.namespaces |= Namespace::USER;
            let host_uid = unsafe { libc::getuid() };
            let host_gid = unsafe { libc::getgid() };

            // Try multi-range subordinate UID/GID mapping via newuidmap/newgidmap.
            // Skip if egid ≠ passwd pw_gid (e.g. newgrp shell).
            if self.uid_maps.is_empty() {
                if crate::idmap::has_newuidmap()
                    && crate::idmap::has_newgidmap()
                    && crate::idmap::newuidmap_will_work()
                {
                    if let Ok(username) = crate::idmap::current_username() {
                        let uid_ranges = crate::idmap::parse_subid_file(
                            std::path::Path::new("/etc/subuid"),
                            &username,
                            host_uid,
                        )
                        .unwrap_or_default();
                        let gid_ranges = crate::idmap::parse_subid_file(
                            std::path::Path::new("/etc/subgid"),
                            &username,
                            host_gid,
                        )
                        .unwrap_or_default();

                        if !uid_ranges.is_empty() && !gid_ranges.is_empty() {
                            self.uid_maps.push(UidMap {
                                inside: 0,
                                outside: host_uid,
                                count: 1,
                            });
                            self.uid_maps.push(UidMap {
                                inside: 1,
                                outside: uid_ranges[0].start,
                                count: uid_ranges[0].count,
                            });
                            self.gid_maps.push(GidMap {
                                inside: 0,
                                outside: host_gid,
                                count: 1,
                            });
                            self.gid_maps.push(GidMap {
                                inside: 1,
                                outside: gid_ranges[0].start,
                                count: gid_ranges[0].count,
                            });
                            self.use_id_helpers = true;
                            log::info!(
                                "rootless multi-UID: {} subordinate UIDs, {} subordinate GIDs",
                                uid_ranges[0].count,
                                gid_ranges[0].count
                            );
                        }
                    }
                }
                // Fallback map.  Two cases reach here:
                //
                // 1. Nested uid-0 (in-pod, no CAP_SYS_ADMIN — the #426 path).
                //    A single `0→0` map is NOT enough: container image layers own
                //    files as arbitrary uids/gids (rust's `/usr/local/cargo` is
                //    gid 983).  overlayfs copy-up must preserve that ownership onto
                //    the new upper file, and an id that is *unmapped* in the user
                //    namespace cannot be represented — so creating any file beneath
                //    such a directory fails with `EOVERFLOW` (#432; surfaces as
                //    cargo's misleading "failed to acquire package cache lock").
                //    We hold CAP_SETUID/CAP_SETGID here (only CAP_SYS_ADMIN was
                //    dropped), so identity-map the whole id space; the parent
                //    writes the multi-count map (`needs_parent_idmap`).
                //
                // 2. True rootless with no subuid delegation: keep the single-UID
                //    map — an unprivileged process may only map its own id.
                const FULL_ID_RANGE: u32 = u32::MAX; // maps [0, 0xFFFFFFFE]; excludes (id_t)-1
                const CAP_SETGID: u32 = 6;
                const CAP_SETUID: u32 = 7;
                if self.uid_maps.is_empty() {
                    if !is_rootless && has_effective_cap(CAP_SETUID) {
                        self.uid_maps.push(UidMap {
                            inside: 0,
                            outside: 0,
                            count: FULL_ID_RANGE,
                        });
                    } else {
                        self.uid_maps.push(UidMap {
                            inside: 0,
                            outside: host_uid,
                            count: 1,
                        });
                    }
                }
                if self.gid_maps.is_empty() {
                    if !is_rootless && has_effective_cap(CAP_SETGID) {
                        self.gid_maps.push(GidMap {
                            inside: 0,
                            outside: 0,
                            count: FULL_ID_RANGE,
                        });
                    } else {
                        self.gid_maps.push(GidMap {
                            inside: 0,
                            outside: host_gid,
                            count: 1,
                        });
                    }
                }
            }
            // Bridge networking requires root-level capabilities on the host network.
            if self
                .network_config
                .as_ref()
                .is_some_and(|c| c.mode.is_bridge())
            {
                return Err(Error::Io(io::Error::other(
                    "NetworkMode::Bridge requires root; use NetworkMode::Pasta for rootless internet access",
                )));
            }
        }

        // Pasta mode: validate pasta is available and auto-add NET namespace.
        let is_pasta = self
            .network_config
            .as_ref()
            .is_some_and(|c| c.mode == crate::network::NetworkMode::Pasta);
        if is_pasta {
            if !crate::network::is_pasta_available() {
                return Err(Error::Io(io::Error::other(
                    "NetworkMode::Pasta requires pasta — install from https://passt.top",
                )));
            }
            self.namespaces |= Namespace::NET;
        }
        // pivot_root(2) requires a private mount namespace.  MUST come before
        // namespaces is captured below.
        if self.chroot_dir.is_some() {
            self.namespaces |= Namespace::MOUNT;
        }

        // Generate unique put_old name before any fork (see spawn() for explanation).
        let pivot_put_old_name: Option<String> = if self.chroot_dir.is_some() {
            let n = PIVOT_ROOT_COUNTER.fetch_add(1, Ordering::Relaxed);
            Some(format!(
                ".pivot_root_old_{}_{}",
                unsafe { libc::getpid() },
                n
            ))
        } else {
            None
        };

        let namespaces = self.namespaces;
        let chroot_dir = self.chroot_dir.clone();
        let user_pre_exec = self.pre_exec.take();
        let uid_maps = self.uid_maps.clone();
        let gid_maps = self.gid_maps.clone();
        let uid = self.uid;
        let gid = self.gid;
        let mount_proc = self.mount_proc;
        let mount_sys = self.mount_sys;
        let mount_dev = self.mount_dev;
        let mount_run = self.mount_run;
        let capabilities = self.capabilities;
        let rlimits = self.rlimits.clone();
        let no_new_privileges = self.no_new_privileges;
        let readonly_rootfs = self.readonly_rootfs;
        let masked_paths = self.masked_paths.clone();
        let readonly_paths = self.readonly_paths.clone();
        let sysctl = self.sysctl.clone();
        let devices = self.devices.clone();
        let dev_symlinks = self.dev_symlinks.clone();
        let ldconfig_folders = self.ldconfig_folders.clone();
        let ambient_cap_numbers = self.ambient_cap_numbers.clone();
        let oom_score_adj = self.oom_score_adj;
        let additional_gids = self.additional_gids.clone();
        let umask_val = self.umask;
        let landlock_rules = self.landlock_rules.clone();
        let privileged = self.privileged;
        let apparmor_profile: Option<String> = self
            .apparmor_profile
            .clone()
            .filter(|_| crate::mac::is_apparmor_enabled());
        let selinux_label: Option<String> = self
            .selinux_label
            .clone()
            .filter(|_| crate::mac::is_selinux_enabled());
        let mut bind_mounts = self.bind_mounts.clone();
        // #444 / #452 / #453 / #455: same cgroup inject as in spawn() — see comment there.
        // Privileged = RW, non-privileged = RO to prevent libvirt cgroup write attempts.
        // Skipped when CAP_SYS_ADMIN is absent (nested/in-pod builds): EPERM inside user ns.
        // When mount_sys is true, cgroupfs is deferred to post-sysfs via O_PATH fd (#455).
        let inject_cgroup_after_sysfs = self.chroot_dir.is_some()
            && !lacks_sys_admin
            && self.mount_sys
            && std::path::Path::new("/sys/fs/cgroup").exists();
        if self.chroot_dir.is_some()
            && !lacks_sys_admin
            && !self.mount_sys
            && std::path::Path::new("/sys/fs/cgroup").exists()
        {
            let cgroup_target = std::path::PathBuf::from("/sys/fs/cgroup");
            if !bind_mounts.iter().any(|bm| bm.target == cgroup_target) {
                bind_mounts.push(BindMount {
                    source: std::path::PathBuf::from("/sys/fs/cgroup"),
                    target: cgroup_target,
                    readonly: !self.privileged,
                    recursive_readonly: false,
                    propagation: MountPropagation::Private,
                });
            }
        }
        let tmpfs_mounts = self.tmpfs_mounts.clone();
        let kernel_mounts = self.kernel_mounts.clone();
        let propagation_mounts = self.propagation_mounts.clone();
        let rootfs_propagation = self.rootfs_propagation;
        let hostname = self.hostname.clone();
        let use_id_helpers = self.use_id_helpers;
        let needs_parent_idmap = !is_rootless
            && namespaces.contains(Namespace::USER)
            && (!uid_maps.is_empty() || !gid_maps.is_empty());
        let bring_up_loopback = self.network_config.as_ref().is_some_and(|c| {
            c.mode == crate::network::NetworkMode::Loopback
                || c.mode == crate::network::NetworkMode::Pasta
        });
        let bridge_network_name: Option<String> = self
            .network_config
            .as_ref()
            .and_then(|c| c.mode.bridge_network_name().map(|s| s.to_owned()));
        let _is_bridge = bridge_network_name.is_some();

        // Bridge mode: create and fully configure the named netns BEFORE fork.
        let bridge_network: Option<crate::network::NetworkSetup> =
            if let Some(ref net_name) = bridge_network_name {
                let ns_name = crate::network::generate_ns_name();
                Some(
                    crate::network::setup_bridge_network(
                        &ns_name,
                        net_name,
                        self.nat,
                        self.port_forwards.clone(),
                    )
                    .map_err(Error::Io)?,
                )
            } else {
                None
            };
        let bridge_ns_path: Option<std::ffi::CString> = bridge_network
            .as_ref()
            .map(|n| std::ffi::CString::new(format!("/run/netns/{}", n.ns_name)).unwrap());

        // Attach additional bridge networks to the same netns (secondary interfaces).
        let mut secondary_networks: Vec<crate::network::NetworkSetup> = Vec::new();
        if let Some(ref primary) = bridge_network {
            for (i, net_name) in self.additional_networks.iter().enumerate() {
                let iface = format!("eth{}", i + 1);
                secondary_networks.push(
                    crate::network::attach_network_to_netns(&primary.ns_name, net_name, &iface)
                        .map_err(Error::Io)?,
                );
            }
        }

        // Validate overlay prerequisites before fork.
        if self.overlay.is_some() && !self.namespaces.contains(Namespace::MOUNT) {
            return Err(Error::Io(io::Error::other(
                "with_overlay requires Namespace::MOUNT",
            )));
        }
        if self.overlay.is_some() && self.chroot_dir.is_none() {
            return Err(Error::Io(io::Error::other(
                "with_overlay requires with_chroot",
            )));
        }

        // Create the overlay merged dir before fork.
        // When upper/work are empty (image-layer mode), auto-create them as siblings of merged.
        let overlay_merged_dir: Option<PathBuf> = if let Some(ref mut ov) = self.overlay {
            let pid = unsafe { libc::getpid() };
            let n = OVERLAY_COUNTER.fetch_add(1, Ordering::Relaxed);
            let base = crate::paths::overlay_scratch_base(pid, n, self.overlay_tmpfs);
            let merged = base.join("merged");
            std::fs::create_dir_all(&merged).map_err(Error::Io)?;
            if ov.upper_dir.as_os_str().is_empty() {
                let upper = base.join("upper");
                let work = base.join("work");
                std::fs::create_dir_all(&upper).map_err(Error::Io)?;
                std::fs::create_dir_all(&work).map_err(Error::Io)?;
                ov.upper_dir = upper;
                ov.work_dir = work;
                // For pasta containers: pre-seed the overlay upper dir with the host CA cert
                // as a plain file.  A bind-mount (the non-overlay fallback) would cause EBUSY
                // when apt's post-install hook runs `update-ca-certificates`, which renames a
                // .crt.new file onto the bind-mount target.  A plain file in the upper dir can
                // be freely renamed over by the container.
                if is_pasta && std::path::Path::new(HOST_CA_CERT).exists() {
                    let cert_dir = ov.upper_dir.join("etc/ssl/certs");
                    if std::fs::create_dir_all(&cert_dir).is_ok() {
                        let _ = std::fs::copy(HOST_CA_CERT, cert_dir.join("ca-certificates.crt"));
                    }
                }
            }
            Some(merged)
        } else {
            None
        };

        // Pre-allocate CStrings for the overlay mount (lower, upper, work, merged).
        let mut overlay_cstrings: Option<(
            std::ffi::CString,
            std::ffi::CString,
            std::ffi::CString,
            std::ffi::CString,
        )> = match (&self.overlay, &overlay_merged_dir) {
            (Some(ov), Some(merged)) => {
                use std::os::unix::ffi::OsStrExt as _;
                let lower_str = if !ov.lower_dirs.is_empty() {
                    ov.lower_dirs
                        .iter()
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join(":")
                } else {
                    self.chroot_dir
                        .as_ref()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned()
                };
                Some((
                    std::ffi::CString::new(lower_str.as_bytes()).unwrap(),
                    std::ffi::CString::new(ov.upper_dir.as_os_str().as_bytes()).unwrap(),
                    std::ffi::CString::new(ov.work_dir.as_os_str().as_bytes()).unwrap(),
                    std::ffi::CString::new(merged.as_os_str().as_bytes()).unwrap(),
                ))
            }
            _ => None,
        };

        // Rootless overlay: decide between native overlay+userxattr vs fuse-overlayfs.
        let mut fuse_overlay_child: Option<std::process::Child> = None;
        let mut fuse_overlay_merged: Option<PathBuf> = None;
        let use_fuse_overlay: bool;
        // Pre-built fuse-overlayfs option string for rootless inline launch (in pre_exec).
        // None in all other cases.
        let fuse_overlay_opts_c: Option<std::ffi::CString>;
        if is_rootless && self.overlay.is_some() {
            // #522: with only a single 1:1 uid/gid map (no subordinate range —
            // `use_id_helpers` false), any lower-layer file NOT owned by our own
            // uid/gid is unrepresentable in the user namespace. Native kernel
            // overlayfs's copy-up path fails to preserve such unmapped ownership
            // and returns EOVERFLOW (same mechanism already documented for the
            // nested-build case, #432 — just triggered here by ordinary
            // multi-owner image content, e.g. apt-installed files in real base
            // images). fuse-overlayfs's squash_to_uid/gid=0 presents every
            // lower-layer file as owned by 0, sidestepping the mapping problem
            // entirely, so prefer it whenever we lack a real subordinate range.
            let single_id_map = !use_id_helpers;
            if !single_id_map && native_rootless_overlay_supported() {
                log::debug!("rootless overlay: using native overlay+userxattr");
                use_fuse_overlay = false;
                fuse_overlay_opts_c = None;
            } else if is_fuse_overlayfs_available() {
                log::info!(
                    "rootless overlay: mounting fuse-overlayfs inline in container namespace"
                );
                use_fuse_overlay = true;
                // Build the opts CString now (no heap alloc allowed in pre_exec).
                if let Some((lower, upper, work, _merged)) = &overlay_cstrings {
                    let opts_str = format!(
                        "lowerdir={},upperdir={},workdir={},squash_to_uid=0,squash_to_gid=0,allow_other",
                        lower.to_string_lossy(),
                        upper.to_string_lossy(),
                        work.to_string_lossy(),
                    );
                    fuse_overlay_opts_c = std::ffi::CString::new(opts_str.as_bytes()).ok();
                } else {
                    fuse_overlay_opts_c = None;
                }
            } else if native_rootless_overlay_supported() {
                log::warn!(
                    "rootless overlay: no subordinate uid/gid range and fuse-overlayfs is \
                     unavailable — falling back to native overlay+userxattr; files owned by \
                     uids/gids other than ours in image layers may fail with EOVERFLOW on \
                     copy-up (#522); install fuse-overlayfs for full compatibility"
                );
                use_fuse_overlay = false;
                fuse_overlay_opts_c = None;
            } else {
                return Err(Error::Io(io::Error::other(
                    "rootless overlay requires kernel 5.11+ or fuse-overlayfs; \
                     install fuse-overlayfs or run as root",
                )));
            }
        } else {
            // Root mode with overlay: prefer native kernel overlayfs.
            // Fall back to fuse-overlayfs when CONFIG_OVERLAY_FS is not compiled in.
            fuse_overlay_opts_c = None;
            if self.overlay.is_some() && !kernel_supports_overlayfs() {
                if is_fuse_overlayfs_available() {
                    log::info!(
                        "overlay: kernel overlayfs unavailable (root) — falling back to fuse-overlayfs"
                    );
                    if let (Some(ov), Some(merged)) = (&self.overlay, &overlay_merged_dir) {
                        let lower_str = if !ov.lower_dirs.is_empty() {
                            ov.lower_dirs
                                .iter()
                                .map(|p| p.to_string_lossy().into_owned())
                                .collect::<Vec<_>>()
                                .join(":")
                        } else {
                            self.chroot_dir
                                .as_ref()
                                .unwrap()
                                .to_string_lossy()
                                .into_owned()
                        };
                        let child = spawn_fuse_overlayfs(
                            &lower_str,
                            &ov.upper_dir,
                            &ov.work_dir,
                            merged,
                            false,
                        )
                        .map_err(Error::Io)?;
                        fuse_overlay_merged = Some(merged.clone());
                        fuse_overlay_child = Some(child);
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                    use_fuse_overlay = true;
                } else {
                    return Err(Error::Io(io::Error::other(
                        "kernel does not support overlayfs (CONFIG_OVERLAY_FS not compiled in) \
                         and fuse-overlayfs is not installed; \
                         install fuse-overlayfs: sudo apt-get install fuse-overlayfs",
                    )));
                }
            } else {
                if self.overlay.is_some() {
                    log::debug!("overlay: root mode — using native kernel overlayfs");
                }
                use_fuse_overlay = false;
            }
        }

        // Mount native overlayfs in the HOST mount namespace (#451 — mirrors spawn()).
        // The kernel overlay's mount options must fit one page; with many image layers
        // the lowerdir list does not (#612), so mount through short symlink aliases.
        // fuse-overlayfs takes its options on the command line and has no such limit.
        let mut overlay_alias_dir: Option<PathBuf> = None;
        if !use_fuse_overlay {
            if let (Some(ov), Some(merged), Some(cs)) = (
                &self.overlay,
                &overlay_merged_dir,
                overlay_cstrings.as_mut(),
            ) {
                if !ov.lower_dirs.is_empty() {
                    let alias = overlay_alias_dir_for(merged);
                    let aliased = alias_long_overlay_lowers(
                        &ov.lower_dirs,
                        &ov.upper_dir,
                        &ov.work_dir,
                        &alias,
                    )
                    .map_err(|e| {
                        // Nothing was started: do not leave the scratch dirs created
                        // above behind (an image with too many layers lands here).
                        if let Some(base) = merged.parent() {
                            let _ = crate::paths::guarded_remove_dir_all(base);
                        }
                        Error::Io(e)
                    })?;
                    if let Some(joined) = aliased {
                        log::debug!(
                            "overlay: {} layers; mounting through short aliases in {}",
                            ov.lower_dirs.len(),
                            alias.display()
                        );
                        cs.0 = std::ffi::CString::new(joined.as_bytes()).map_err(|e| {
                            Error::Io(io::Error::other(format!("overlay lowerdir nul: {e}")))
                        })?;
                        overlay_alias_dir = Some(alias);
                    }
                }
            }
        }

        let native_overlay_host_mounted =
            if !use_fuse_overlay && !is_rootless && !lacks_sys_admin && self.overlay.is_some() {
                match &overlay_cstrings {
                    Some((lower, upper, work, merged)) => {
                        let opts = format!(
                            "lowerdir={},upperdir={},workdir={},metacopy=off",
                            lower.to_string_lossy(),
                            upper.to_string_lossy(),
                            work.to_string_lossy(),
                        );
                        let opts_c = std::ffi::CString::new(opts.as_bytes()).map_err(|e| {
                            Error::Io(io::Error::other(format!("overlay opts nul: {}", e)))
                        })?;
                        let ov_type = c"overlay";
                        let ret = unsafe {
                            libc::mount(
                                ov_type.as_ptr(),
                                merged.as_ptr(),
                                ov_type.as_ptr(),
                                0,
                                opts_c.as_ptr() as *const libc::c_void,
                            )
                        };
                        if ret != 0 {
                            return Err(Error::Io(io::Error::other(format!(
                                "mount overlay in host namespace: {}",
                                io::Error::last_os_error()
                            ))));
                        }
                        true
                    }
                    None => false,
                }
            } else {
                false
            };

        // Collect OCI sync fds.
        let oci_sync = self.oci_sync;
        let pty_slave = self.pty_slave;
        let container_cwd = self.container_cwd.clone();

        // DNS: auto-inject bridge gateway IP(s) as primary nameservers for the
        // embedded DNS daemon, then append user-specified --dns servers as fallback.
        let mut auto_dns: Vec<String> = Vec::new();
        if let Some(ref net) = bridge_network {
            if let Ok(net_def) = crate::network::load_network_def(&net.network_name) {
                auto_dns.push(net_def.gateway.to_string());
            }
        }
        for sec in &secondary_networks {
            if let Ok(net_def) = crate::network::load_network_def(&sec.network_name) {
                let gw = net_def.gateway.to_string();
                if !auto_dns.contains(&gw) {
                    auto_dns.push(gw);
                }
            }
        }
        if is_pasta && self.dns_servers.is_empty() {
            for server in host_upstream_dns() {
                if !auto_dns.contains(&server) {
                    auto_dns.push(server);
                }
            }
        }
        // Auto-inject host DNS for isolated containers with no explicit DNS config.
        if auto_dns.is_empty()
            && self.dns_servers.is_empty()
            && self.namespaces.contains(Namespace::MOUNT)
            && self.chroot_dir.is_some()
        {
            for server in host_upstream_dns() {
                if !auto_dns.contains(&server) {
                    auto_dns.push(server);
                }
            }
        }
        auto_dns.extend(self.dns_servers.iter().cloned());

        // DNS: write nameservers to a per-container temp file; bind-mount into container.
        if !auto_dns.is_empty() {
            if !self.namespaces.contains(Namespace::MOUNT) {
                return Err(Error::Io(io::Error::other(
                    "with_dns requires Namespace::MOUNT",
                )));
            }
            if self.chroot_dir.is_none() {
                return Err(Error::Io(io::Error::other("with_dns requires with_chroot")));
            }
        }
        let dns_temp_dir: Option<PathBuf> = if !auto_dns.is_empty() {
            let pid = unsafe { libc::getpid() };
            let n = DNS_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = crate::paths::dns_dir(pid, n);
            std::fs::create_dir_all(&dir).map_err(Error::Io)?;
            let mut content = String::new();
            for s in &auto_dns {
                content.push_str("nameserver ");
                content.push_str(s);
                content.push('\n');
            }
            if !self.dns_searches.is_empty() {
                content.push_str("search ");
                content.push_str(&self.dns_searches.join(" "));
                content.push('\n');
            }
            if !self.dns_options.is_empty() {
                content.push_str("options ");
                content.push_str(&self.dns_options.join(" "));
                content.push('\n');
            }
            std::fs::write(dir.join("resolv.conf"), content).map_err(Error::Io)?;
            Some(dir)
        } else {
            None
        };
        // Pre-seed resolv.conf for native-overlay containers (see spawn() for details).
        let dns_temp_file_cstring: Option<std::ffi::CString> = if let Some(ref dir) = dns_temp_dir {
            use std::os::unix::ffi::OsStrExt as _;
            let cstring =
                std::ffi::CString::new(dir.join("resolv.conf").as_os_str().as_bytes()).unwrap();
            let preseeded = if let Some(ref ov) = self.overlay {
                if !ov.upper_dir.as_os_str().is_empty() {
                    let etc_dir = ov.upper_dir.join("etc");
                    std::fs::create_dir_all(&etc_dir).is_ok()
                        && std::fs::copy(dir.join("resolv.conf"), etc_dir.join("resolv.conf"))
                            .is_ok()
                } else {
                    false
                }
            } else {
                false
            };
            if preseeded {
                None
            } else {
                Some(cstring)
            }
        } else {
            None
        };

        let pasta_ca_cert_cstring: Option<std::ffi::CString> = if is_pasta
            && self.namespaces.contains(Namespace::MOUNT)
            && self.chroot_dir.is_some()
            && std::path::Path::new(HOST_CA_CERT).exists()
        {
            use std::os::unix::ffi::OsStrExt as _;
            Some(
                std::ffi::CString::new(std::path::Path::new(HOST_CA_CERT).as_os_str().as_bytes())
                    .unwrap(),
            )
        } else {
            None
        };

        // Links: resolve container names → IPs and write /etc/hosts temp file.
        if !self.links.is_empty() {
            if !self.namespaces.contains(Namespace::MOUNT) {
                return Err(Error::Io(io::Error::other(
                    "with_link requires Namespace::MOUNT",
                )));
            }
            if self.chroot_dir.is_none() {
                return Err(Error::Io(io::Error::other(
                    "with_link requires with_chroot",
                )));
            }
        }
        // Collect this container's network names for smart link resolution.
        let my_networks: Vec<String> = {
            let mut nets = Vec::new();
            if let Some(ref name) = bridge_network_name {
                nets.push(name.clone());
            }
            for name in &self.additional_networks {
                nets.push(name.clone());
            }
            nets
        };
        // Always create /etc/hosts when MOUNT namespace + chroot is active.
        // Docker always provides this file so that getaddrinfo("localhost") works
        // without mDNS or any other resolver being present in the container.
        // Links (container-name → IP) are appended after the localhost block.
        let hosts_temp_dir: Option<PathBuf> =
            if self.namespaces.contains(Namespace::MOUNT) && self.chroot_dir.is_some() {
                let pid = unsafe { libc::getpid() };
                let n = HOSTS_COUNTER.fetch_add(1, Ordering::Relaxed);
                let dir = crate::paths::hosts_dir(pid, n);
                std::fs::create_dir_all(&dir).map_err(Error::Io)?;
                // Docker-compatible localhost block.
                let mut content = String::from(
                    "127.0.0.1\tlocalhost\n\
                     ::1\t\tlocalhost ip6-localhost ip6-loopback\n\
                     fe00::0\tip6-localnet\n",
                );
                // If a hostname is set, add a 127.0.1.1 alias (mirrors Docker).
                if let Some(ref h) = hostname {
                    content.push_str(&format!("127.0.1.1\t{}\n", h));
                }
                for (container_name, alias) in &self.links {
                    // Try to resolve on a shared network first, fall back to any IP.
                    let ip = resolve_container_ip_on_shared_network(container_name, &my_networks)
                        .or_else(|_| resolve_container_ip(container_name))
                        .map_err(Error::Io)?;
                    if alias == container_name {
                        content.push_str(&format!("{}\t{}\n", ip, alias));
                    } else {
                        content.push_str(&format!("{}\t{}\t{}\n", ip, alias, container_name));
                    }
                }
                std::fs::write(dir.join("hosts"), content).map_err(Error::Io)?;
                Some(dir)
            } else {
                None
            };
        // Pre-seed hosts into the overlay upper dir when possible; see spawn() for rationale.
        let hosts_temp_file_cstring: Option<std::ffi::CString> = if let Some(ref dir) =
            hosts_temp_dir
        {
            use std::os::unix::ffi::OsStrExt as _;
            let cstring = std::ffi::CString::new(dir.join("hosts").as_os_str().as_bytes()).unwrap();
            let preseeded = if let Some(ref ov) = self.overlay {
                if !ov.upper_dir.as_os_str().is_empty() {
                    let etc_dir = ov.upper_dir.join("etc");
                    std::fs::create_dir_all(&etc_dir).is_ok()
                        && std::fs::copy(dir.join("hosts"), etc_dir.join("hosts")).is_ok()
                } else {
                    false
                }
            } else {
                false
            };
            if preseeded {
                None
            } else {
                Some(cstring)
            }
        } else {
            None
        };

        // #522: see the matching block in spawn() for the full explanation.
        if is_rootless {
            if let Some(ref ov) = self.overlay {
                let layer_roots: Vec<&std::path::Path> = if !ov.lower_dirs.is_empty() {
                    ov.lower_dirs.iter().map(|p| p.as_path()).collect()
                } else {
                    self.chroot_dir.as_deref().into_iter().collect()
                };
                if let Some(&lower_base) = layer_roots.first() {
                    for bm in &bind_mounts {
                        let resolved_target =
                            resolve_mount_target_in_layers(&layer_roots, &bm.target);
                        let Ok(rel) = resolved_target.strip_prefix(lower_base) else {
                            continue;
                        };
                        let upper_target = ov.upper_dir.join(rel);
                        let source_is_dir = !bm.source.exists() || bm.source.is_dir();
                        if source_is_dir {
                            let _ = std::fs::create_dir_all(&upper_target);
                        } else if let Some(parent) = upper_target.parent() {
                            if std::fs::create_dir_all(parent).is_ok() && !upper_target.exists() {
                                let _ = std::fs::File::create(&upper_target);
                            }
                        }
                    }
                }
                if let Some(ref put_old_name) = pivot_put_old_name {
                    let _ = std::fs::create_dir_all(ov.upper_dir.join(put_old_name));
                }
            }
        }

        // Create idmap sync pipes before the pre_exec closure so it can capture the FDs.
        let (idmap_ready_w_i, idmap_done_r_i, idmap_ready_r_i, idmap_done_w_i) =
            if use_id_helpers || needs_parent_idmap {
                let mut ready_fds = [0i32; 2];
                let mut done_fds = [0i32; 2];
                if unsafe { libc::pipe(ready_fds.as_mut_ptr()) } != 0
                    || unsafe { libc::pipe(done_fds.as_mut_ptr()) } != 0
                {
                    return Err(Error::Io(io::Error::last_os_error()));
                }
                (ready_fds[1], done_fds[0], ready_fds[0], done_fds[1])
            } else {
                (-1, -1, -1, -1)
            };

        // Pasta sync pipes — see spawn()'s equivalent block for the full
        // rationale (blocking the child before it reaches exec, using the same
        // pre-spawn background-thread pattern as the idmap handshake above, to
        // avoid the fast-exiting-command race in #526).
        let (pasta_pid_w_i, pasta_go_r_i, pasta_pid_r_i, pasta_go_w_i) = if is_pasta {
            let mut pid_fds = [0i32; 2];
            let mut go_fds = [0i32; 2];
            if unsafe { libc::pipe(pid_fds.as_mut_ptr()) } != 0
                || unsafe { libc::pipe(go_fds.as_mut_ptr()) } != 0
            {
                return Err(Error::Io(io::Error::last_os_error()));
            }
            (pid_fds[1], go_fds[0], pid_fds[0], go_fds[1])
        } else {
            (-1, -1, -1, -1)
        };

        // Pre-compile user_notif BPF filter and create socketpair for fd transfer.
        let user_notif_handler_i = self.user_notif_handler.take();
        let (user_notif_bpf_i, notif_parent_sock_i, notif_child_sock_i): (
            Vec<libc::sock_filter>,
            i32,
            i32,
        ) = if user_notif_handler_i.is_some() && !self.user_notif_syscalls.is_empty() {
            let bpf = crate::notif::build_user_notif_bpf(&self.user_notif_syscalls);
            let mut sv = [-1i32; 2];
            if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sv.as_mut_ptr()) }
                != 0
            {
                return Err(Error::Io(io::Error::last_os_error()));
            }
            (bpf, sv[0], sv[1])
        } else {
            (Vec::new(), -1, -1)
        };

        // Pre-create the cgroup before fork (root mode only) — same as spawn().
        let (pre_cgroup_handle_i, pre_cgroup_procs_path_i): (
            Option<cgroups_rs::fs::Cgroup>,
            Option<String>,
        ) = if let Some(ref cfg) = self.cgroup_config {
            if !is_rootless {
                let cg_name = cfg
                    .path
                    .clone()
                    .unwrap_or_else(crate::cgroup::cgroup_unique_name);
                let (cg, procs_path) =
                    crate::cgroup::create_cgroup_no_task(cfg, &cg_name).map_err(Error::Io)?;
                (Some(cg), Some(procs_path))
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };

        // Keep a parent-side copy for post-spawn PID-namespace cgroup assignment
        // (same reasoning as parent_cgroup_procs_path / has_explicit_cgroup_path in spawn()).
        let has_explicit_cgroup_path_i = self
            .cgroup_config
            .as_ref()
            .and_then(|c| c.path.as_ref())
            .is_some();
        let parent_cgroup_procs_path_i: Option<String> = if has_explicit_cgroup_path_i {
            pre_cgroup_procs_path_i.clone()
        } else {
            None
        };

        bind_mounts.sort_by_key(|bm| bm.target.components().count());

        unsafe {
            self.inner.pre_exec(move || {
                use std::ffi::CString;
                use std::ptr;

                // Step 0: PTY slave setup — runs before everything else.
                //
                // setsid() here detaches from the parent's session so the
                // intermediate process (inner_pid > 0 in the PID-namespace
                // double-fork below) does not hold a controlling-terminal
                // association that would block the grandchild from claiming
                // it.  TIOCSCTTY is intentionally deferred: calling it here
                // would assign the PTY to *this* session (host-namespace SID),
                // and the grandchild's later TIOCSCTTY(arg=0) would then fail
                // (PTY already owned) — leaving the shell with no controlling
                // terminal.  Instead, TIOCSCTTY is called once, after the
                // double-fork, when the grandchild is PID 1 in the container
                // namespace and the PTY has no owner.  For non-PID-namespace
                // containers the same code path runs without a fork, so the
                // call is equally late and equally uncontested.
                let setsid_ret = libc::setsid();
                if setsid_ret < 0 {
                    return Err(io::Error::last_os_error());
                }

                for dest_fd in [0i32, 1, 2] {
                    if slave_raw_fd != dest_fd {
                        let dup_ret = libc::dup2(slave_raw_fd, dest_fd);
                        if dup_ret < 0 {
                            return Err(io::Error::last_os_error());
                        }
                    }
                }
                libc::close(slave_raw_fd);

                // Add ourselves to the pre-created cgroup immediately (same pattern as
                // spawn() Step 0): join BEFORE unshare/exec so the workload's memory
                // charges to the limit cgroup and the OOM killer fires at the limit (#343).
                if let Some(ref procs_path) = pre_cgroup_procs_path_i {
                    if !namespaces.contains(Namespace::PID) {
                        let pid = libc::getpid();
                        let pid_str = format!("{}\n", pid);
                        std::fs::write(procs_path, pid_str.as_bytes())
                            .map_err(|e| pre_exec_err("cgroup self-assign", e))?;
                    } else if has_explicit_cgroup_path_i {
                        // PID-namespace + explicit (kubepods-style) path: join here, before
                        // unshare(CLONE_NEWCGROUP) hides the host-anchored path. "0" moves
                        // the calling process; the PID-ns intermediate and grandchild
                        // inherit it. Best-effort — the parent's post-spawn write is the
                        // fallback.
                        let _ = std::fs::write(procs_path, b"0\n");
                    }
                }

                // Steps 1–7: identical to spawn() from here
                if !namespaces.is_empty() {
                    if is_rootless && namespaces.contains(Namespace::USER) {
                        unshare(CloneFlags::CLONE_NEWUSER)
                            .map_err(|e| pre_exec_err("unshare USER", e))?;
                        // 1b. Write uid/gid maps.
                        if use_id_helpers {
                            let pid: u32 = libc::getpid() as u32;
                            let pid_bytes = pid.to_ne_bytes();
                            libc::write(
                                idmap_ready_w_i,
                                pid_bytes.as_ptr() as *const libc::c_void,
                                4,
                            );
                            libc::close(idmap_ready_w_i);
                            // Parent writes 0x01 on success, 0x00 on failure.
                            let mut buf = [0u8; 1];
                            let n = libc::read(
                                idmap_done_r_i,
                                buf.as_mut_ptr() as *mut libc::c_void,
                                1,
                            );
                            libc::close(idmap_done_r_i);
                            if n != 1 || buf[0] == 0 {
                                return Err(io::Error::other(
                                    "rootless UID/GID map setup failed: newuidmap/newgidmap \
                                     could not write the subordinate ID map — check that \
                                     /etc/subuid and /etc/subgid are configured and that \
                                     newuidmap/newgidmap are installed setuid-root",
                                ));
                            }
                        } else {
                            use std::io::Write;
                            if !gid_maps.is_empty() {
                                let mut sg = std::fs::OpenOptions::new()
                                    .write(true)
                                    .open("/proc/self/setgroups")
                                    .map_err(|e| pre_exec_err("setgroups", e))?;
                                sg.write_all(b"deny\n")
                                    .map_err(|e| pre_exec_err("setgroups write", e))?;
                            }
                            if !uid_maps.is_empty() {
                                let mut content = String::new();
                                for map in &uid_maps {
                                    content.push_str(&format!(
                                        "{} {} {}\n",
                                        map.inside, map.outside, map.count
                                    ));
                                }
                                let mut f = std::fs::OpenOptions::new()
                                    .write(true)
                                    .open("/proc/self/uid_map")
                                    .map_err(|e| pre_exec_err("uid_map", e))?;
                                f.write_all(content.as_bytes())
                                    .map_err(|e| pre_exec_err("uid_map write", e))?;
                            }
                            if !gid_maps.is_empty() {
                                let mut content = String::new();
                                for map in &gid_maps {
                                    content.push_str(&format!(
                                        "{} {} {}\n",
                                        map.inside, map.outside, map.count
                                    ));
                                }
                                let mut f = std::fs::OpenOptions::new()
                                    .write(true)
                                    .open("/proc/self/gid_map")
                                    .map_err(|e| pre_exec_err("gid_map", e))?;
                                f.write_all(content.as_bytes())
                                    .map_err(|e| pre_exec_err("gid_map write", e))?;
                            }
                        }
                        let remaining = namespaces & !Namespace::USER;
                        if !remaining.is_empty() {
                            unshare(remaining.to_clone_flags())
                                .map_err(|e| pre_exec_err("unshare error", e))?;
                        }
                    } else {
                        unshare(namespaces.to_clone_flags())
                            .map_err(|e| pre_exec_err("unshare error", e))?;

                        if needs_parent_idmap {
                            let pid: u32 = libc::getpid() as u32;
                            libc::write(
                                idmap_ready_w_i,
                                pid.to_ne_bytes().as_ptr() as *const libc::c_void,
                                4,
                            );
                            libc::close(idmap_ready_w_i);
                            let mut buf = [0u8; 1];
                            libc::read(idmap_done_r_i, buf.as_mut_ptr() as *mut libc::c_void, 1);
                            libc::close(idmap_done_r_i);
                            // After uid_map is written, switch to container UID/GID 0
                            // to gain proper capabilities in the new user namespace.
                            if let Some(g) = gid {
                                libc::setgid(g);
                            } else {
                                libc::setgid(0);
                            }
                            if let Some(u) = uid {
                                libc::setuid(u);
                            } else {
                                libc::setuid(0);
                            }
                        }
                    }

                    // linux.rootfsPropagation overrides the default MS_PRIVATE|MS_REC.
                    if namespaces.contains(Namespace::MOUNT) {
                        let prop_flags = rootfs_propagation
                            .unwrap_or_else(|| default_rootfs_propagation(&bind_mounts));
                        let root = c"/";
                        let result = libc::mount(
                            ptr::null(),
                            root.as_ptr(),
                            ptr::null(),
                            prop_flags,
                            ptr::null(),
                        );
                        if result != 0 {
                            let err = io::Error::last_os_error();
                            // Any USER namespace causes MNT_LOCKED on inherited mounts (EINVAL).
                            let has_user_ns = is_rootless || namespaces.contains(Namespace::USER);
                            if !has_user_ns || err.raw_os_error() != Some(libc::EINVAL) {
                                return Err(err);
                            }
                        }
                    }

                    if bring_up_loopback {
                        crate::network::bring_up_loopback()
                            .map_err(|e| pre_exec_err("loopback up", e))?;
                    }

                    // Set container hostname in the UTS namespace.
                    if let Some(ref name) = hostname {
                        let r = libc::sethostname(name.as_ptr() as *const libc::c_char, name.len());
                        if r != 0 {
                            return Err(io::Error::last_os_error());
                        }
                    }
                }

                // Pasta — announce our pid and block for parent go-ahead. See
                // spawn() Step 1.63 for the full explanation of why this must
                // happen here (before this process forks the eventual command
                // process) rather than as a post-fork kill(SIGSTOP) from the
                // parent — the latter races fast-exiting commands (#526).
                if is_pasta {
                    let pid = libc::getpid() as u32;
                    let pid_bytes = pid.to_ne_bytes();
                    libc::write(pasta_pid_w_i, pid_bytes.as_ptr() as *const libc::c_void, 4);
                    libc::close(pasta_pid_w_i);
                    let mut buf = [0u8; 1];
                    let n = libc::read(pasta_go_r_i, buf.as_mut_ptr() as *mut libc::c_void, 1);
                    libc::close(pasta_go_r_i);
                    if n != 1 || buf[0] == 0 {
                        return Err(io::Error::other("pasta network setup failed"));
                    }
                }

                // PID namespace double-fork (same as spawn() Step 1.65).
                // See spawn() for detailed explanation of both cases.
                if namespaces.contains(Namespace::PID) {
                    let inner_pid = libc::fork();
                    if inner_pid < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    if inner_pid > 0 {
                        // Intermediate (P): die if watcher is killed.
                        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                        // NOTE: cgroup.procs is written by the host-side parent after spawn_interactive(),
                        // not here.  P is in a new cgroup namespace (post-unshare at step 1) and
                        // cannot see the host-root-anchored cgroup path.  See parent_cgroup_procs_path_i.
                        // Close all fds > 2 — see spawn() Step 1.65 for rationale.
                        for fd in 3..1024 {
                            libc::close(fd);
                        }
                        let mut status: libc::c_int = 0;
                        loop {
                            let r = libc::waitpid(inner_pid, &mut status, 0);
                            if r == inner_pid {
                                break;
                            }
                            if r < 0 {
                                // std::io::Error::last_os_error() reads errno
                                // without allocating — portable across glibc and musl.
                                let e =
                                    std::io::Error::last_os_error().raw_os_error().unwrap_or(-1);
                                if e != libc::EINTR {
                                    libc::_exit(1);
                                }
                            }
                        }
                        if libc::WIFEXITED(status) {
                            libc::_exit(libc::WEXITSTATUS(status));
                        } else {
                            libc::_exit(128 + libc::WTERMSIG(status));
                        }
                    }
                    // Grandchild (interactive): same cgroup assignment logic as spawn().
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                    if !has_explicit_cgroup_path_i {
                        if let Some(ref procs_path) = pre_cgroup_procs_path_i {
                            let pid = libc::getpid();
                            let pid_str = format!("{}\n", pid);
                            std::fs::write(procs_path, pid_str.as_bytes())
                                .map_err(|e| pre_exec_err("cgroup self-assign", e))?;
                        }
                    }
                } else if let Some(&(pid_join_fd, _)) =
                    join_ns_fds.iter().find(|(_, ns)| *ns == Namespace::PID)
                {
                    // Joining an existing PID namespace — setns then double-fork.
                    if libc::setns(pid_join_fd, 0) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    let inner_pid = libc::fork();
                    if inner_pid < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    if inner_pid > 0 {
                        // Intermediate (P): die if watcher is killed.
                        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                        for fd in 3..1024 {
                            libc::close(fd);
                        }
                        let mut status: libc::c_int = 0;
                        loop {
                            let r = libc::waitpid(inner_pid, &mut status, 0);
                            if r == inner_pid {
                                break;
                            }
                            let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(-1);
                            if e != libc::EINTR {
                                libc::_exit(1);
                            }
                        }
                        if libc::WIFEXITED(status) {
                            libc::_exit(libc::WEXITSTATUS(status));
                        } else {
                            libc::_exit(128 + libc::WTERMSIG(status));
                        }
                    }
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                }

                // Claim the PTY as our controlling terminal (#198).
                //
                // For PID-namespace containers (reached via the double-fork above):
                //   setsid() here runs while we ARE PID 1 in the container namespace,
                //   so the new session's SID maps to NSpid 1 (NSsid=1).  Without this,
                //   NSsid=0 (host SID unmapped in container), and dash/bash call
                //   tcsetpgrp(0, 0) on exit → ESRCH → "Cannot set tty process group".
                //
                // For non-PID-namespace containers (no double-fork, falls through here):
                //   setsid() fails with EPERM (already session leader from Step 0) —
                //   that is harmless.  TIOCSCTTY still runs and succeeds.
                //
                // In both cases the PTY (fd 0) has no controlling session yet: Step 0
                // intentionally skips TIOCSCTTY so the intermediate process in the
                // double-fork does not hold the terminal, which would cause this call
                // to fail (arg=0 does not steal an already-owned terminal).
                libc::setsid();
                libc::ioctl(0, libc::TIOCSCTTY as _, 0 as libc::c_int);

                // Bridge mode — join the pre-configured named netns via setns.
                if let Some(ref ns_path) = bridge_ns_path {
                    let fd = libc::open(ns_path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
                    if fd < 0 {
                        return Err(pre_exec_err(
                            &format!("open netns '{}'", ns_path.to_string_lossy()),
                            io::Error::last_os_error(),
                        ));
                    }
                    let ret = libc::setns(fd, libc::CLONE_NEWNET);
                    libc::close(fd);
                    if ret != 0 {
                        return Err(pre_exec_err(
                            &format!("setns netns '{}'", ns_path.to_string_lossy()),
                            io::Error::last_os_error(),
                        ));
                    }
                }

                // Step 3.9: Open MAC attr fds before chroot (mirrors spawn() step 3.9).
                let apparmor_attr_fd: libc::c_int = if apparmor_profile.is_some() {
                    crate::mac::open_apparmor_exec_attr()
                } else {
                    -1
                };
                let selinux_attr_fd: libc::c_int = if selinux_label.is_some() {
                    crate::mac::open_selinux_exec_attr()
                } else {
                    -1
                };

                // Step 2: UID/GID mapping for root-created user namespaces.
                // Maps are written by the parent (needs_parent_idmap pipe mechanism),
                // not by the child — same as spawn().

                // Step 3.5: Mount overlayfs (if configured).
                let overlay_merged: Option<&std::ffi::CString> =
                    if let Some((lower, upper, work, merged)) = &overlay_cstrings {
                        if use_fuse_overlay {
                            if is_rootless {
                                // Rootless: launch fuse-overlayfs inline in our user+mount namespace.
                                // See spawn path 1 comment for the deadlock-prevention strategy
                                // (MS_SHARED + grandchild unshare(CLONE_NEWNS)).
                                if let Some(ref opts) = fuse_overlay_opts_c {
                                    // Bind-mount merged to itself (makes it a proper mountpoint).
                                    libc::mount(
                                        merged.as_ptr(),
                                        merged.as_ptr(),
                                        std::ptr::null(),
                                        libc::MS_BIND,
                                        std::ptr::null(),
                                    );
                                    // Mark it shared so the grandchild's FUSE mount propagates here.
                                    libc::mount(
                                        std::ptr::null(),
                                        merged.as_ptr(),
                                        std::ptr::null(),
                                        libc::MS_SHARED,
                                        std::ptr::null(),
                                    );

                                    let fuse_pid = libc::fork();
                                    if fuse_pid < 0 {
                                        return Err(io::Error::last_os_error());
                                    }
                                    if fuse_pid == 0 {
                                        // Grandchild: separate mount namespace to survive pivot_root.
                                        libc::unshare(libc::CLONE_NEWNS);

                                        let dn = libc::open(
                                            b"/dev/null\0".as_ptr() as *const libc::c_char,
                                            libc::O_RDWR,
                                            0,
                                        );
                                        if dn >= 0 {
                                            libc::dup2(dn, 0);
                                            libc::dup2(dn, 1);
                                            libc::dup2(dn, 2);
                                            libc::close(dn);
                                        }
                                        let mut fd = 3i32;
                                        while fd < 1024 {
                                            libc::close(fd);
                                            fd += 1;
                                        }
                                        let argv: [*const libc::c_char; 6] = [
                                            b"fuse-overlayfs\0".as_ptr() as *const libc::c_char,
                                            b"-f\0".as_ptr() as *const libc::c_char,
                                            b"-o\0".as_ptr() as *const libc::c_char,
                                            opts.as_ptr(),
                                            merged.as_ptr(),
                                            std::ptr::null(),
                                        ];
                                        libc::execvp(
                                            b"fuse-overlayfs\0".as_ptr() as *const libc::c_char,
                                            argv.as_ptr(),
                                        );
                                        libc::_exit(4);
                                    }
                                    // Poll until FUSE_SUPER_MAGIC (0x6573_5546) or timeout.
                                    const FUSE_SUPER_MAGIC: u64 = 0x6573_5546;
                                    let deadline_ns: u64 = {
                                        let mut ts: libc::timespec = std::mem::zeroed();
                                        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
                                        ts.tv_sec as u64 * 1_000_000_000
                                            + ts.tv_nsec as u64
                                            + 5_000_000_000
                                    };
                                    loop {
                                        let mut st: libc::statfs = std::mem::zeroed();
                                        if libc::statfs(merged.as_ptr(), &mut st) == 0
                                            && st.f_type as u64 == FUSE_SUPER_MAGIC
                                        {
                                            break;
                                        }
                                        let now_ns: u64 = {
                                            let mut ts: libc::timespec = std::mem::zeroed();
                                            libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
                                            ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
                                        };
                                        if now_ns >= deadline_ns {
                                            libc::kill(fuse_pid, libc::SIGKILL);
                                            return Err(io::Error::other(
                                                "fuse-overlayfs: mount timeout (5s)",
                                            ));
                                        }
                                        let ts = libc::timespec {
                                            tv_sec: 0,
                                            tv_nsec: 50_000_000,
                                        };
                                        libc::nanosleep(&ts, std::ptr::null_mut());
                                    }
                                    // Demote the propagated FUSE mount from shared to slave.
                                    // pivot_root prohibits shared mounts as new_root
                                    // (IS_MNT_SHARED check → EINVAL); slave mounts are
                                    // allowed.  The slave still receives unmounts from the
                                    // master peer when fuse-overlayfs exits.
                                    libc::mount(
                                        std::ptr::null(),
                                        merged.as_ptr(),
                                        std::ptr::null(),
                                        libc::MS_SLAVE,
                                        std::ptr::null(),
                                    );
                                }
                                Some(merged)
                            } else {
                                // Root: fuse-overlayfs mounted by parent process pre-fork,
                                // visible in this mount namespace (inherited before CLONE_NEWNS).
                                Some(merged)
                            }
                        } else if native_overlay_host_mounted {
                            // Native overlay was already mounted in the host namespace
                            // before fork (#451).  This child inherited it; skip remount.
                            Some(merged)
                        } else {
                            let mut opts_str = format!(
                                "lowerdir={},upperdir={},workdir={},metacopy=off",
                                lower.to_string_lossy(),
                                upper.to_string_lossy(),
                                work.to_string_lossy()
                            );
                            if is_rootless {
                                opts_str.push_str(",userxattr");
                            }
                            let opts = std::ffi::CString::new(opts_str).unwrap();
                            let ov_type = c"overlay";
                            let ret = libc::mount(
                                ov_type.as_ptr(),
                                merged.as_ptr(),
                                ov_type.as_ptr(),
                                0,
                                opts.as_ptr() as *const libc::c_void,
                            );
                            if ret != 0 {
                                return Err(io::Error::last_os_error());
                            }
                            Some(merged)
                        }
                    } else {
                        None
                    };

                // #426: set when we stash a recursive bind of the parent's /proc
                // inside the new root before pivot_root (see the other spawn path).
                let mut proc_stashed = false;
                // #455: true when cgroupfs was staged at <effective_root>/.cg_tmp
                // before pivot_root (see the other spawn path for full explanation).
                let mut cgroup_staged = false;

                if let Some(ref dir) = chroot_dir {
                    use std::os::unix::ffi::OsStrExt;

                    // effective_root drives pre-chroot target path computation:
                    //   fuse overlay  → the merged dir (fuse mount point in our namespace)
                    //   kernel overlay → the merged dir path
                    //   plain chroot   → the chroot dir path
                    let effective_root: &std::path::Path = overlay_merged
                        .as_ref()
                        .map(|m| std::path::Path::new(m.to_str().unwrap()))
                        .unwrap_or(dir.as_path());

                    // DNS: bind-mount the per-container resolv.conf over /etc/resolv.conf.
                    if let Some(ref dns_src) = dns_temp_file_cstring {
                        let etc_host = resolve_mount_target_in_root(
                            effective_root,
                            std::path::Path::new("/etc"),
                        );
                        std::fs::create_dir_all(&etc_host)
                            .map_err(|e| pre_exec_err("dns mkdir /etc", e))?;
                        let resolv_host = etc_host.join("resolv.conf");
                        let tgt_c =
                            std::ffi::CString::new(resolv_host.as_os_str().as_bytes()).unwrap();
                        let fd = libc::open(
                            tgt_c.as_ptr(),
                            libc::O_CREAT | libc::O_WRONLY | libc::O_CLOEXEC,
                            0o644u32,
                        );
                        if fd >= 0 {
                            libc::close(fd);
                        }
                        let r = libc::mount(
                            dns_src.as_ptr(),
                            tgt_c.as_ptr(),
                            ptr::null(),
                            libc::MS_BIND,
                            ptr::null(),
                        );
                        if r != 0 {
                            // Preserve the real errno (e.g. ENOENT when a leaked
                            // bind mount left a ghost mountpoint on the shared
                            // rootfs) instead of letting std mask it to EINVAL(22).
                            return Err(pre_exec_err("dns bind mount", io::Error::last_os_error()));
                        }
                    }

                    // CA certs: bind-mount host trust store read-only for pasta containers.
                    // Overlay case: cert was pre-seeded in upper dir as a plain file — skip.
                    // Non-overlay case (static rootfs): bind-mount as before.
                    if let Some(ref ca_src) = pasta_ca_cert_cstring {
                        if overlay_merged.is_none() {
                            let ssl_dir = resolve_mount_target_in_root(
                                effective_root,
                                std::path::Path::new("/etc/ssl/certs"),
                            );
                            let ca_tgt = resolve_mount_target_in_root(
                                effective_root,
                                std::path::Path::new("/etc/ssl/certs/ca-certificates.crt"),
                            );
                            std::fs::create_dir_all(&ssl_dir)
                                .map_err(|e| pre_exec_err("ca mkdir", e))?;
                            let tgt_c =
                                std::ffi::CString::new(ca_tgt.as_os_str().as_bytes()).unwrap();
                            let fd = libc::open(
                                tgt_c.as_ptr(),
                                libc::O_CREAT | libc::O_WRONLY | libc::O_CLOEXEC,
                                0o644u32,
                            );
                            if fd >= 0 {
                                libc::close(fd);
                            }
                            let r = libc::mount(
                                ca_src.as_ptr(),
                                tgt_c.as_ptr(),
                                ptr::null(),
                                libc::MS_BIND | libc::MS_RDONLY,
                                ptr::null(),
                            );
                            if r != 0 {
                                return Err(pre_exec_err(
                                    "ca cert bind mount",
                                    io::Error::last_os_error(),
                                ));
                            }
                        }
                    }

                    // Hosts: bind-mount the per-container hosts file over /etc/hosts.
                    if let Some(ref hosts_src) = hosts_temp_file_cstring {
                        let etc_host = resolve_mount_target_in_root(
                            effective_root,
                            std::path::Path::new("/etc"),
                        );
                        std::fs::create_dir_all(&etc_host)
                            .map_err(|e| pre_exec_err("hosts mkdir /etc", e))?;
                        let hosts_host = etc_host.join("hosts");
                        let tgt_c =
                            std::ffi::CString::new(hosts_host.as_os_str().as_bytes()).unwrap();
                        let fd = libc::open(
                            tgt_c.as_ptr(),
                            libc::O_CREAT | libc::O_WRONLY | libc::O_CLOEXEC,
                            0o644u32,
                        );
                        if fd >= 0 {
                            libc::close(fd);
                        }
                        let r = libc::mount(
                            hosts_src.as_ptr(),
                            tgt_c.as_ptr(),
                            ptr::null(),
                            libc::MS_BIND,
                            ptr::null(),
                        );
                        if r != 0 {
                            return Err(pre_exec_err(
                                "hosts bind mount",
                                io::Error::last_os_error(),
                            ));
                        }
                    }

                    // Skip readonly self-bind when overlay active — overlayfs IS a proper mount point.
                    if readonly_rootfs && overlay_merged.is_none() {
                        let dir_c = CString::new(dir.as_os_str().as_bytes()).unwrap();
                        let result = libc::mount(
                            dir_c.as_ptr(),
                            dir_c.as_ptr(),
                            ptr::null(),
                            libc::MS_BIND | libc::MS_REC,
                            ptr::null(),
                        );
                        if result != 0 {
                            return Err(io::Error::last_os_error());
                        }
                    }

                    // Mount kernel filesystems BEFORE chroot (same ordering fix as spawn()).
                    for km in &kernel_mounts {
                        use std::os::unix::ffi::OsStrExt as _;
                        let host_target = resolve_mount_target_in_root(effective_root, &km.target);
                        std::fs::create_dir_all(&host_target).map_err(|e| {
                            pre_exec_err(
                                &format!("kernel mount mkdir {}", host_target.display()),
                                e,
                            )
                        })?;
                        let tgt_c = CString::new(host_target.as_os_str().as_bytes()).unwrap();
                        let src_c = CString::new(km.source.as_bytes()).unwrap();
                        let fst_c = CString::new(km.fs_type.as_bytes()).unwrap();
                        let dat_c = CString::new(km.data.as_bytes()).unwrap();
                        let dat_ptr: *const libc::c_void = if km.data.is_empty() {
                            ptr::null()
                        } else {
                            dat_c.as_ptr() as *const libc::c_void
                        };
                        let result = libc::mount(
                            src_c.as_ptr(),
                            tgt_c.as_ptr(),
                            fst_c.as_ptr(),
                            km.flags,
                            dat_ptr,
                        );
                        if result != 0 {
                            return Err(pre_exec_err(
                                &format!(
                                    "mount {} ({}) at {}",
                                    km.fs_type,
                                    km.source,
                                    host_target.display()
                                ),
                                io::Error::last_os_error(),
                            ));
                        }
                    }

                    // Minimal /dev setup BEFORE chroot — host /dev paths still accessible.
                    if mount_dev {
                        use std::os::unix::ffi::OsStrExt as _;
                        let dev_host = resolve_mount_target_in_root(
                            effective_root,
                            std::path::Path::new("/dev"),
                        );
                        std::fs::create_dir_all(&dev_host)
                            .map_err(|e| pre_exec_err("mkdir /dev", e))?;
                        let dev_host_c = CString::new(dev_host.as_os_str().as_bytes()).unwrap();
                        let tmpfs_type = CString::new("tmpfs").unwrap();
                        let dev_opts = CString::new("mode=755,size=65536k").unwrap();
                        let r = libc::mount(
                            tmpfs_type.as_ptr(),
                            dev_host_c.as_ptr(),
                            tmpfs_type.as_ptr(),
                            libc::MS_NOSUID | libc::MS_STRICTATIME,
                            dev_opts.as_ptr() as *const libc::c_void,
                        );
                        if r != 0 {
                            let e = io::Error::last_os_error();
                            if !is_rootless {
                                return Err(pre_exec_err("mount tmpfs /dev", e));
                            }
                        } else {
                            let _ = std::fs::create_dir_all(dev_host.join("pts"));
                            let _ = std::fs::create_dir_all(dev_host.join("shm"));
                            let _ = std::fs::create_dir_all(dev_host.join("mqueue"));

                            let devpts_path =
                                CString::new(dev_host.join("pts").as_os_str().as_bytes()).unwrap();
                            let devpts_type = CString::new("devpts").unwrap();
                            let devpts_opts =
                                CString::new("newinstance,ptmxmode=0666,mode=0620,gid=5").unwrap();
                            let _ = libc::mount(
                                devpts_type.as_ptr(),
                                devpts_path.as_ptr(),
                                devpts_type.as_ptr(),
                                libc::MS_NOSUID | libc::MS_NOEXEC,
                                devpts_opts.as_ptr() as *const libc::c_void,
                            );

                            let shm_path =
                                CString::new(dev_host.join("shm").as_os_str().as_bytes()).unwrap();
                            let shm_opts = CString::new("mode=1777,size=65536k").unwrap();
                            let _ = libc::mount(
                                tmpfs_type.as_ptr(),
                                shm_path.as_ptr(),
                                tmpfs_type.as_ptr(),
                                libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
                                shm_opts.as_ptr() as *const libc::c_void,
                            );

                            let mqueue_path =
                                CString::new(dev_host.join("mqueue").as_os_str().as_bytes())
                                    .unwrap();
                            let mqueue_type = CString::new("mqueue").unwrap();
                            let _ = libc::mount(
                                mqueue_type.as_ptr(),
                                mqueue_path.as_ptr(),
                                mqueue_type.as_ptr(),
                                libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
                                ptr::null(),
                            );

                            for dev_name in &["null", "zero", "full", "random", "urandom", "tty"] {
                                let host_dev = CString::new(format!("/dev/{}", dev_name)).unwrap();
                                let target = dev_host.join(dev_name);
                                let target_c = CString::new(target.as_os_str().as_bytes()).unwrap();
                                let tfd = libc::open(
                                    target_c.as_ptr(),
                                    libc::O_CREAT | libc::O_WRONLY | libc::O_CLOEXEC,
                                    0o666u32,
                                );
                                if tfd >= 0 {
                                    libc::close(tfd);
                                }
                                let r = libc::mount(
                                    host_dev.as_ptr(),
                                    target_c.as_ptr(),
                                    ptr::null(),
                                    libc::MS_BIND,
                                    ptr::null(),
                                );
                                if r != 0 {
                                    log::debug!(
                                        "bind-mount /dev/{} failed: {}",
                                        dev_name,
                                        io::Error::last_os_error()
                                    );
                                }
                            }

                            let _ =
                                std::os::unix::fs::symlink("/proc/self/fd", dev_host.join("fd"));
                            let _ = std::os::unix::fs::symlink(
                                "/proc/self/fd/0",
                                dev_host.join("stdin"),
                            );
                            let _ = std::os::unix::fs::symlink(
                                "/proc/self/fd/1",
                                dev_host.join("stdout"),
                            );
                            let _ = std::os::unix::fs::symlink(
                                "/proc/self/fd/2",
                                dev_host.join("stderr"),
                            );
                            let _ = std::os::unix::fs::symlink("pts/ptmx", dev_host.join("ptmx"));

                            // Privileged containers get the full host device tree — mirrors
                            // spawn() step 4.75 (#452).
                            if privileged {
                                fn bind_host_devs_i(
                                    host_dir: &std::path::Path,
                                    container_dir: &std::path::Path,
                                ) {
                                    let rd = match std::fs::read_dir(host_dir) {
                                        Ok(d) => d,
                                        Err(_) => return,
                                    };
                                    for entry in rd.flatten() {
                                        use std::os::unix::fs::MetadataExt as _;
                                        let epath = entry.path();
                                        let meta = match entry.metadata() {
                                            Ok(m) => m,
                                            Err(_) => continue,
                                        };
                                        let ftype = meta.file_type();
                                        let name = entry.file_name();
                                        let target = container_dir.join(&name);
                                        if ftype.is_dir() {
                                            let _ = std::fs::create_dir_all(&target);
                                            bind_host_devs_i(&epath, &target);
                                        } else if ftype.is_symlink() {
                                            if let Ok(link_target) = std::fs::read_link(&epath) {
                                                let _ = std::os::unix::fs::symlink(
                                                    &link_target,
                                                    &target,
                                                );
                                            }
                                        } else {
                                            let mode = meta.mode() & 0o170000;
                                            if mode == 0o020000 || mode == 0o060000 {
                                                if let (Ok(src_c), Ok(tgt_c)) = (
                                                    std::ffi::CString::new(
                                                        epath.as_os_str().as_encoded_bytes(),
                                                    ),
                                                    std::ffi::CString::new(
                                                        target.as_os_str().as_encoded_bytes(),
                                                    ),
                                                ) {
                                                    let tfd = unsafe {
                                                        libc::open(
                                                            tgt_c.as_ptr(),
                                                            libc::O_CREAT
                                                                | libc::O_WRONLY
                                                                | libc::O_CLOEXEC,
                                                            0o666u32,
                                                        )
                                                    };
                                                    if tfd >= 0 {
                                                        unsafe { libc::close(tfd) };
                                                    }
                                                    unsafe {
                                                        libc::mount(
                                                            src_c.as_ptr(),
                                                            tgt_c.as_ptr(),
                                                            ptr::null(),
                                                            libc::MS_BIND,
                                                            ptr::null(),
                                                        )
                                                    };
                                                }
                                            }
                                        }
                                    }
                                }
                                bind_host_devs_i(std::path::Path::new("/dev"), &dev_host);
                            }
                        }
                    }

                    // Fresh tmpfs over /run BEFORE chroot — see the same block in
                    // spawn() for rationale (#559); must happen before the bind-mount
                    // loop below that creates directories under /run/**.
                    if mount_run {
                        use std::os::unix::ffi::OsStrExt as _;
                        let run_host = resolve_mount_target_in_root(
                            effective_root,
                            std::path::Path::new("/run"),
                        );
                        std::fs::create_dir_all(&run_host)
                            .map_err(|e| pre_exec_err("mkdir /run", e))?;
                        let run_host_c = CString::new(run_host.as_os_str().as_bytes()).unwrap();
                        let tmpfs_type = CString::new("tmpfs").unwrap();
                        let run_opts = CString::new("mode=755,size=65536k").unwrap();
                        let r = libc::mount(
                            tmpfs_type.as_ptr(),
                            run_host_c.as_ptr(),
                            tmpfs_type.as_ptr(),
                            libc::MS_NOSUID | libc::MS_NODEV | libc::MS_STRICTATIME,
                            run_opts.as_ptr() as *const libc::c_void,
                        );
                        if r != 0 {
                            let e = io::Error::last_os_error();
                            if !is_rootless {
                                return Err(pre_exec_err("mount tmpfs /run", e));
                            }
                        }
                    }

                    // Pre-chroot device bind-mounts for USER namespace containers.
                    // See the same block in spawn() for rationale.
                    if (is_rootless || namespaces.contains(Namespace::USER)) && !devices.is_empty()
                    {
                        use std::os::unix::ffi::OsStrExt as _;
                        for dev in &devices {
                            if dev.kind != 'c' && dev.kind != 'b' {
                                continue;
                            }
                            let dev_name = match dev.path.file_name() {
                                Some(n) => n,
                                None => continue,
                            };
                            let host_src = std::path::PathBuf::from("/dev").join(dev_name);
                            if !host_src.exists() {
                                continue;
                            }
                            let target = resolve_mount_target_in_root(effective_root, &dev.path);
                            if let Some(parent) = target.parent() {
                                let _ = std::fs::create_dir_all(parent);
                            }
                            let tgt_c = CString::new(target.as_os_str().as_bytes()).unwrap();
                            let tfd = libc::open(
                                tgt_c.as_ptr(),
                                libc::O_CREAT | libc::O_WRONLY | libc::O_CLOEXEC,
                                0o666u32,
                            );
                            if tfd >= 0 {
                                libc::close(tfd);
                            }
                            let src_c = CString::new(host_src.as_os_str().as_bytes()).unwrap();
                            let r = libc::mount(
                                src_c.as_ptr(),
                                tgt_c.as_ptr(),
                                ptr::null(),
                                libc::MS_BIND,
                                ptr::null(),
                            );
                            if r != 0 {
                                log::debug!(
                                    "user-ns device bind-mount {} failed: {}",
                                    dev.path.display(),
                                    io::Error::last_os_error()
                                );
                            }
                        }
                    }

                    // Bind mounts run after /dev/ tmpfs setup so that mounts targeting
                    // /dev/** (e.g. /dev/termination-log) land in the tmpfs rather than
                    // being covered by it.  Source paths are still host paths here
                    // (chroot has not happened yet).
                    for bm in &bind_mounts {
                        use std::os::unix::ffi::OsStrExt as _;
                        // Resolve symlinked parents in the image rootfs (e.g.
                        // /var/run -> /run) before binding. See issue #334.
                        let host_target = resolve_mount_target_in_root(effective_root, &bm.target);
                        // #445: create missing source as a directory (containerd compat).
                        if !bm.source.exists() {
                            std::fs::create_dir_all(&bm.source)
                                .map_err(|e| pre_exec_err("bind mount mkdir source", e))?;
                        }
                        if bm.source.is_dir() {
                            std::fs::create_dir_all(&host_target)
                                .map_err(|e| pre_exec_err("bind mount mkdir", e))?;
                        } else {
                            if let Some(parent) = host_target.parent() {
                                std::fs::create_dir_all(parent)
                                    .map_err(|e| pre_exec_err("bind mount mkdir", e))?;
                            }
                            if !host_target.exists() {
                                std::fs::File::create(&host_target)
                                    .map_err(|e| pre_exec_err("bind mount mkfile", e))?;
                            }
                        }
                        let src_c = CString::new(bm.source.as_os_str().as_bytes()).unwrap();
                        let tgt_c = CString::new(host_target.as_os_str().as_bytes()).unwrap();
                        // #341: bidirectional needs the source to be a shared mount.
                        if bm.propagation == MountPropagation::Bidirectional {
                            let _ = libc::mount(
                                ptr::null(),
                                src_c.as_ptr(),
                                ptr::null(),
                                libc::MS_SHARED | libc::MS_REC,
                                ptr::null(),
                            );
                        }
                        // Recursive bind so submounts under the source are carried in;
                        // the readonly remount below stays non-recursive (#356).
                        let r = libc::mount(
                            src_c.as_ptr(),
                            tgt_c.as_ptr(),
                            ptr::null(),
                            libc::MS_BIND | libc::MS_REC,
                            ptr::null(),
                        );
                        if r != 0 {
                            return Err(pre_exec_err(
                                &format!(
                                    "bind mount {} -> {}",
                                    bm.source.display(),
                                    host_target.display()
                                ),
                                io::Error::last_os_error(),
                            ));
                        }
                        if !bm.readonly {
                            clear_mount_rdonly(&tgt_c, &host_target);
                            log_nested_ro_mounts(&host_target);
                        }
                        if bm.readonly {
                            // Recursive RO (#356) via mount_setattr(AT_RECURSIVE);
                            // fall back to a non-recursive remount on older kernels.
                            let did_recursive =
                                bm.recursive_readonly && mount_setattr_rdonly_recursive(&tgt_c);
                            if !did_recursive {
                                let r2 = libc::mount(
                                    ptr::null(),
                                    tgt_c.as_ptr(),
                                    ptr::null(),
                                    libc::MS_REMOUNT | libc::MS_BIND | libc::MS_RDONLY,
                                    ptr::null(),
                                );
                                if r2 != 0 {
                                    return Err(pre_exec_err(
                                        &format!("bind mount remount ro {}", host_target.display()),
                                        io::Error::last_os_error(),
                                    ));
                                }
                            }
                        }
                        // #341: apply requested propagation on the target (best-effort).
                        let prop_flags = match bm.propagation {
                            MountPropagation::Private => libc::MS_PRIVATE | libc::MS_REC,
                            MountPropagation::HostToContainer => libc::MS_SLAVE | libc::MS_REC,
                            MountPropagation::Bidirectional => libc::MS_SHARED | libc::MS_REC,
                        };
                        let _ = libc::mount(
                            ptr::null(),
                            tgt_c.as_ptr(),
                            ptr::null(),
                            prop_flags,
                            ptr::null(),
                        );
                    }

                    // #426: recursively bind the parent's /proc to a fixed path
                    // inside the new root BEFORE pivot_root detaches the old root.
                    // This serves TWO purposes — do not remove it thinking it is
                    // only a fallback:
                    //   1. Its mere presence makes the fresh `mount -t proc` below
                    //      SUCCEED in a nested user namespace.  The kernel's
                    //      mount_too_revealing check only permits a fresh procfs
                    //      from a non-initial userns when a fully-visible procfs is
                    //      already mounted in the mount namespace; the stash is
                    //      exactly that.  Without it the fresh mount is rejected
                    //      with EPERM in a pod / nested container.  With it, the
                    //      container gets a proper private /proc (its own PID
                    //      namespace).
                    //   2. If the fresh mount still fails, we bind this stash onto
                    //      /proc as a fallback so there is at least a working (if
                    //      less isolated) /proc.
                    // The stash is always detached and removed before exec, so a
                    // normal (non-nested) container is unaffected apart from one
                    // extra bind + unmount.
                    if mount_proc {
                        let stash = effective_root.join(PROC_STASH_NAME);
                        let _ = std::fs::create_dir_all(&stash);
                        let src_c = CString::new("/proc").unwrap();
                        let tgt_c = CString::new(stash.as_os_str().as_bytes()).unwrap();
                        let r = libc::mount(
                            src_c.as_ptr(),
                            tgt_c.as_ptr(),
                            ptr::null(),
                            libc::MS_BIND | libc::MS_REC,
                            ptr::null(),
                        );
                        if r == 0 {
                            proc_stashed = true;
                        } else {
                            log::debug!(
                                "/proc stash bind failed (a fresh mount will still \
                                 be attempted after pivot): {}",
                                io::Error::last_os_error()
                            );
                        }
                    }

                    // Normal path: pivot_root atomically makes new_root the
                    // mount namespace root and detaches the old root.
                    // Fuse overlay (rootless) uses the same path — effective_root
                    // is the merged dir, which is in our private mount namespace.

                    // #455: stage cgroupfs at <effective_root>/.cg_tmp before
                    // pivot_root — mirrors the spawn() path (see comment there).
                    if inject_cgroup_after_sysfs && std::path::Path::new("/sys/fs/cgroup").exists()
                    {
                        let tmp = effective_root.join(".cg_tmp");
                        let _ = std::fs::create_dir_all(&tmp);
                        let src_c = CString::new("/sys/fs/cgroup").unwrap();
                        let tgt_c = CString::new(tmp.as_os_str().as_bytes()).unwrap();
                        let r = libc::mount(
                            src_c.as_ptr(),
                            tgt_c.as_ptr(),
                            ptr::null(),
                            libc::MS_BIND,
                            ptr::null(),
                        );
                        cgroup_staged = r == 0;
                        if cgroup_staged {
                            // Make the staged bind private so MS_MOVE succeeds after
                            // pivot_root (#461).  MS_PRIVATE|MS_REC on "/" silently skips
                            // MNT_LOCKED mounts (kernel returns 0 but leaves them shared),
                            // so the new bind can inherit shared propagation from a host
                            // mount that survived the MS_PRIVATE sweep.  Explicitly
                            // privatising our own new bind is always allowed because we
                            // just created it in this namespace — it cannot be MNT_LOCKED.
                            libc::mount(
                                ptr::null(),
                                tgt_c.as_ptr(),
                                ptr::null(),
                                libc::MS_PRIVATE,
                                ptr::null(),
                            );
                        } else {
                            log::debug!(
                                "cgroupfs staging bind failed: {}",
                                io::Error::last_os_error()
                            );
                        }
                    }

                    let put_old_name = pivot_put_old_name.as_deref().unwrap_or(".pivot_root_old");
                    do_pivot_root(effective_root, put_old_name)?;
                    let cwd = container_cwd
                        .as_deref()
                        .unwrap_or(std::path::Path::new("/"));
                    if cwd != std::path::Path::new("/") {
                        std::env::set_current_dir(cwd)?;
                    }
                }

                if mount_proc {
                    // Ensure /proc exists — some minimal images omit it.
                    let _ = std::fs::create_dir_all("/proc");
                    let proc_src = CString::new("proc").unwrap();
                    let proc_tgt = CString::new("/proc").unwrap();
                    // Prefer a fresh, private procfs (nosuid,nodev,noexec — matches
                    // runc/Docker and carries the flags the kernel requires of a
                    // procfs mounted from a nested user namespace). See the other
                    // proc mount site for the full rationale and the #426 fallback.
                    let result = libc::mount(
                        proc_src.as_ptr(),
                        proc_tgt.as_ptr(),
                        proc_src.as_ptr(),
                        libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
                        ptr::null(),
                    );
                    let mut fatal: Option<io::Error> = None;
                    if result != 0 {
                        // #426: fresh procfs refused (nested/in-pod). Fall back to the
                        // parent's /proc stashed before the pivot; tolerate in
                        // rootless mode, fail otherwise.
                        let fresh_err = io::Error::last_os_error();
                        let bound = proc_stashed && {
                            let stash_c = CString::new(format!("/{PROC_STASH_NAME}")).unwrap();
                            libc::mount(
                                stash_c.as_ptr(),
                                proc_tgt.as_ptr(),
                                ptr::null(),
                                libc::MS_BIND | libc::MS_REC,
                                ptr::null(),
                            ) == 0
                        };
                        if bound {
                            log::warn!(
                                "mounting a fresh /proc was rejected ({}); bound the \
                                 parent's /proc instead. pelagos is running nested in a \
                                 restricted user namespace (e.g. an in-pod build), so \
                                 /proc reflects the parent PID namespace, not the \
                                 container's. See #426.",
                                fresh_err
                            );
                        } else if !is_rootless {
                            fatal = Some(fresh_err);
                        } else {
                            log::warn!(
                                "proc mount unavailable ({}) with no usable fallback; \
                                 continuing without a private /proc",
                                fresh_err
                            );
                        }
                    }
                    if proc_stashed {
                        let stash_c = CString::new(format!("/{PROC_STASH_NAME}")).unwrap();
                        libc::umount2(stash_c.as_ptr(), libc::MNT_DETACH);
                        libc::rmdir(stash_c.as_ptr());
                    }
                    if let Some(e) = fatal {
                        return Err(pre_exec_err("mount proc", e));
                    }
                }

                if mount_sys {
                    // Fresh sysfs (#452) — mirrors spawn() path.
                    let _ = std::fs::create_dir_all("/sys");
                    let sysfs_src = CString::new("sysfs").unwrap();
                    let sys_tgt = CString::new("/sys").unwrap();
                    let ro_flags = libc::MS_NOSUID | libc::MS_NOEXEC | libc::MS_NODEV;
                    let flags = if privileged {
                        ro_flags
                    } else {
                        ro_flags | libc::MS_RDONLY
                    };
                    let result = libc::mount(
                        sysfs_src.as_ptr(),
                        sys_tgt.as_ptr(),
                        sysfs_src.as_ptr(),
                        flags,
                        ptr::null(),
                    );
                    if result != 0 && !is_rootless && !lacks_sys_admin {
                        return Err(pre_exec_err("mount sysfs", io::Error::last_os_error()));
                    }

                    // #455: MS_MOVE staged cgroupfs from /.cg_tmp onto
                    // /sys/fs/cgroup inside sysfs — mirrors the spawn() path.
                    if cgroup_staged {
                        let _ = std::fs::create_dir_all("/sys/fs/cgroup");
                        let cg_src = CString::new("/.cg_tmp").unwrap();
                        let cg_tgt = CString::new("/sys/fs/cgroup").unwrap();
                        let r = libc::mount(
                            cg_src.as_ptr(),
                            cg_tgt.as_ptr(),
                            ptr::null(),
                            libc::MS_MOVE,
                            ptr::null(),
                        );
                        // Capture errno immediately after MS_MOVE, before any other
                        // syscall (remount, rmdir) can clobber it (#520: rmdir() below
                        // was overwriting the real MS_MOVE failure's errno).
                        let move_err = io::Error::last_os_error();
                        if r == 0 && !privileged {
                            libc::mount(
                                ptr::null(),
                                cg_tgt.as_ptr(),
                                ptr::null(),
                                libc::MS_REMOUNT | libc::MS_BIND | libc::MS_RDONLY,
                                ptr::null(),
                            );
                        }
                        libc::rmdir(cg_src.as_ptr());
                        if r != 0 && !is_rootless && !lacks_sys_admin {
                            return Err(pre_exec_err("move cgroupfs", move_err));
                        }
                    }
                }

                // Mount tmpfs filesystems AFTER chroot
                for tm in &tmpfs_mounts {
                    std::fs::create_dir_all(&tm.target)
                        .map_err(|e| pre_exec_err("tmpfs mkdir", e))?;
                    let tgt_c = CString::new(tm.target.as_os_str().as_encoded_bytes()).unwrap();
                    let tmpfs_c = CString::new("tmpfs").unwrap();
                    let opts_c = CString::new(tm.options.as_bytes()).unwrap();
                    let opts_ptr = if tm.options.is_empty() {
                        ptr::null()
                    } else {
                        opts_c.as_ptr() as *const libc::c_void
                    };
                    let result = libc::mount(
                        tmpfs_c.as_ptr(),
                        tgt_c.as_ptr(),
                        tmpfs_c.as_ptr(),
                        libc::MS_NOSUID | libc::MS_NODEV,
                        opts_ptr,
                    );
                    if result != 0 {
                        return Err(pre_exec_err(
                            &format!("tmpfs mount {}", tm.target.display()),
                            io::Error::last_os_error(),
                        ));
                    }
                }

                // Propagation-only remounts (MS_SHARED, MS_SLAVE, etc.)
                for (target, flags) in &propagation_mounts {
                    let tgt_c = CString::new(target.as_os_str().as_encoded_bytes()).unwrap();
                    let result = libc::mount(
                        ptr::null(),
                        tgt_c.as_ptr(),
                        ptr::null(),
                        *flags,
                        ptr::null(),
                    );
                    if result != 0 {
                        return Err(pre_exec_err(
                            &format!("propagation remount at {}", target.display()),
                            io::Error::last_os_error(),
                        ));
                    }
                }

                for (key, value) in &sysctl {
                    let proc_path = format!("/proc/sys/{}", key.replace('.', "/"));
                    let path_c = match std::ffi::CString::new(proc_path.as_bytes()) {
                        Ok(p) => p,
                        Err(_) => continue,
                    };
                    let fd = libc::open(path_c.as_ptr(), libc::O_WRONLY | libc::O_TRUNC, 0);
                    if fd >= 0 {
                        let bytes = value.as_bytes();
                        libc::write(fd, bytes.as_ptr() as *const libc::c_void, bytes.len());
                        libc::close(fd);
                    }
                }

                if !devices.is_empty() {
                    let old_umask = libc::umask(0);
                    for dev in &devices {
                        let path_c =
                            match std::ffi::CString::new(dev.path.as_os_str().as_encoded_bytes()) {
                                Ok(p) => p,
                                Err(_) => continue,
                            };
                        // Create parent directory if needed (e.g. /dev/net/ for /dev/net/tun).
                        if let Some(parent) = dev.path.parent() {
                            if parent != std::path::Path::new("")
                                && parent != std::path::Path::new("/")
                            {
                                let _ = std::fs::create_dir_all(parent);
                            }
                        }
                        let type_bits: libc::mode_t = match dev.kind {
                            'b' => libc::S_IFBLK,
                            'p' => libc::S_IFIFO,
                            _ => libc::S_IFCHR,
                        };
                        let devnum =
                            libc::makedev(dev.major as libc::c_uint, dev.minor as libc::c_uint);
                        let r = libc::mknod(
                            path_c.as_ptr(),
                            type_bits | (dev.mode as libc::mode_t),
                            devnum,
                        );
                        if r == 0 {
                            if dev.uid != 0 || dev.gid != 0 {
                                libc::chown(path_c.as_ptr(), dev.uid, dev.gid);
                            }
                        } else {
                            libc::chmod(path_c.as_ptr(), dev.mode as libc::mode_t);
                        }
                    }
                    libc::umask(old_umask);
                }

                // Create /dev symlinks (mirrors spawn() step 4.73).
                for (link, target) in &dev_symlinks {
                    if let (Ok(link_c), Ok(tgt_c)) = (
                        CString::new(link.as_os_str().as_encoded_bytes()),
                        CString::new(target.as_os_str().as_encoded_bytes()),
                    ) {
                        libc::symlink(tgt_c.as_ptr(), link_c.as_ptr());
                    }
                }

                // Step 4.74: Refresh the dynamic linker cache for directories named by
                // the CDI update-ldcache hook (see CdiHook::update_ldcache_folder()).
                // Libraries dropped in by create-symlinks above are otherwise invisible
                // to dlopen-based resolution (Triton, PyTorch's inductor backend, etc.)
                // until /etc/ld.so.cache is regenerated — see #529. Runs the container's
                // own ldconfig (tried at its common install paths), not the host's.
                // Best-effort: a missing ldconfig binary is not fatal.
                for folder in &ldconfig_folders {
                    if let Ok(folder_c) = CString::new(folder.as_os_str().as_encoded_bytes()) {
                        for candidate in [
                            "/sbin/ldconfig",
                            "/usr/sbin/ldconfig",
                            "/bin/ldconfig",
                            "/usr/bin/ldconfig",
                        ] {
                            let prog_c = CString::new(candidate).unwrap();
                            let argv = [prog_c.as_ptr(), folder_c.as_ptr(), ptr::null()];
                            let pid = libc::fork();
                            if pid == 0 {
                                libc::execv(prog_c.as_ptr(), argv.as_ptr());
                                libc::_exit(127);
                            } else if pid > 0 {
                                let mut status: libc::c_int = 0;
                                libc::waitpid(pid, &mut status, 0);
                                if libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0 {
                                    break;
                                }
                            }
                        }
                    }
                }

                if !masked_paths.is_empty() {
                    let dev_null = CString::new("/dev/null").unwrap();
                    let tmpfs = CString::new("tmpfs").unwrap();
                    for path in &masked_paths {
                        let path_c = match CString::new(path.as_os_str().as_encoded_bytes()) {
                            Ok(p) => p,
                            Err(_) => continue,
                        };
                        let result = libc::mount(
                            dev_null.as_ptr(),
                            path_c.as_ptr(),
                            ptr::null(),
                            libc::MS_BIND,
                            ptr::null(),
                        );
                        if result != 0 && *libc::__errno_location() == libc::ENOTDIR {
                            libc::mount(
                                tmpfs.as_ptr(),
                                path_c.as_ptr(),
                                tmpfs.as_ptr(),
                                libc::MS_RDONLY,
                                ptr::null(),
                            );
                        }
                    }
                }

                if !readonly_paths.is_empty() {
                    for path in &readonly_paths {
                        let path_c = match CString::new(path.as_os_str().as_encoded_bytes()) {
                            Ok(p) => p,
                            Err(_) => continue,
                        };
                        let r = libc::mount(
                            path_c.as_ptr(),
                            path_c.as_ptr(),
                            ptr::null(),
                            libc::MS_BIND,
                            ptr::null(),
                        );
                        if r != 0 {
                            continue;
                        }
                        libc::mount(
                            ptr::null(),
                            path_c.as_ptr(),
                            ptr::null(),
                            libc::MS_REMOUNT | libc::MS_BIND | libc::MS_RDONLY,
                            ptr::null(),
                        );
                    }
                }

                if readonly_rootfs {
                    let root = CString::new("/").unwrap();
                    let result = libc::mount(
                        ptr::null(),
                        root.as_ptr(),
                        ptr::null(),
                        libc::MS_REMOUNT | libc::MS_RDONLY | libc::MS_BIND,
                        ptr::null(),
                    );
                    if result != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }

                // Set resource limits BEFORE capability drops (mirrors spawn() step 4.9).
                // CAP_SYS_RESOURCE is required to raise rlimit hard limits; it is
                // dropped by capset below. On many systems RLIMIT_CORE hard=0 by
                // default, so raising it requires the capability still be held.
                for limit in &rlimits {
                    let rlimit = libc::rlimit {
                        rlim_cur: limit.soft,
                        rlim_max: limit.hard,
                    };
                    let result = libc::setrlimit(limit.resource, &rlimit);
                    if result != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }

                // Apply Landlock before early seccomp (mirrors spawn() step 4.848).
                if !no_new_privileges && !landlock_rules.is_empty() {
                    crate::landlock::apply_landlock(&landlock_rules)?;
                }

                // Apply seccomp early without NNP (mirrors spawn() step 4.849).
                if !no_new_privileges {
                    if let Some(ref filter) = seccomp_filter {
                        crate::seccomp::apply_filter_no_nnp(filter)?;
                    }
                }

                // Install user_notif filter (NNP=false path, mirrors spawn() step 4.850).
                if !no_new_privileges && !user_notif_bpf_i.is_empty() {
                    let notif_fd = crate::notif::install_user_notif_filter(&user_notif_bpf_i)?;
                    crate::notif::send_notif_fd(notif_child_sock_i, notif_fd)?;
                    libc::close(notif_fd);
                    libc::close(notif_child_sock_i);
                }

                // Drop bounding capability set after all mount operations.
                // capset() is deferred to step 8.6 (after setuid) — same fix
                // as the chroot path (spawn() step 4.86).
                if let Some(keep_caps) = capabilities {
                    const PR_CAPBSET_DROP: i32 = 24;
                    for cap in 0..41u64 {
                        let cap_bit = 1u64 << cap;
                        if !keep_caps.contains(Capability::from_bits_truncate(cap_bit)) {
                            let result = libc::prctl(PR_CAPBSET_DROP, cap, 0, 0, 0);
                            if result != 0 {
                                let err = io::Error::last_os_error();
                                if err.raw_os_error() != Some(libc::EINVAL) {
                                    return Err(err);
                                }
                            }
                        }
                    }
                }

                // Raise ambient capabilities (mirrors spawn() step 4.87).
                if !ambient_cap_numbers.is_empty() {
                    const PR_CAP_AMBIENT: i32 = 47;
                    const PR_CAP_AMBIENT_RAISE: libc::c_ulong = 2;
                    for &cap_num in &ambient_cap_numbers {
                        libc::prctl(
                            PR_CAP_AMBIENT,
                            PR_CAP_AMBIENT_RAISE,
                            cap_num as libc::c_ulong,
                            0,
                            0,
                        );
                    }
                }

                // OOM score adjustment (mirrors spawn() step 4.88).
                if let Some(score) = oom_score_adj {
                    let score_str = format!("{}", score);
                    let fd = libc::open(
                        c"/proc/self/oom_score_adj".as_ptr(),
                        libc::O_WRONLY | libc::O_CLOEXEC,
                        0,
                    );
                    if fd >= 0 {
                        libc::write(
                            fd,
                            score_str.as_ptr() as *const libc::c_void,
                            score_str.len(),
                        );
                        libc::close(fd);
                    }
                }

                // User callback BEFORE setuid — exec's callback does setns
                // which requires CAP_SYS_ADMIN.
                if let Some(cb) = &user_pre_exec {
                    cb()?;
                }

                for (fd, ns) in &join_ns_fds {
                    if *ns == Namespace::PID {
                        // Handled at step 1.65 (double-fork) — skip here.
                        continue;
                    }
                    let result = libc::setns(*fd, 0);
                    if result != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }

                // (NNP deferred to step 8.7 — see spawn() step 6.5 comment, #447)

                // PTY slave setup for OCI terminal mode (same logic as spawn()).
                if let Some(slave_fd) = pty_slave {
                    libc::setsid();
                    libc::dup2(slave_fd, 0);
                    libc::dup2(slave_fd, 1);
                    libc::dup2(slave_fd, 2);
                    libc::ioctl(slave_fd, libc::TIOCSCTTY, 0);
                    if slave_fd > 2 {
                        libc::close(slave_fd);
                    }
                }

                // Apply Landlock (NNP=true path, mirrors spawn() step 6.55).
                if no_new_privileges && !landlock_rules.is_empty() {
                    crate::landlock::apply_landlock(&landlock_rules)?;
                }

                // Step 6.56: Write MAC labels (mirrors spawn() step 6.56).
                if let Some(ref profile) = apparmor_profile {
                    // AppArmor exec attr requires "exec <profile>" format (same as runc).
                    let aa_label = format!("exec {}", profile);
                    crate::mac::write_mac_attr(apparmor_attr_fd, &aa_label)?;
                }
                if let Some(ref label) = selinux_label {
                    crate::mac::write_mac_attr(selinux_attr_fd, label)?;
                }

                // Apply seccomp (no_new_privileges=true path only, mirrors spawn() step 7).
                // See step 7 comment in spawn() for the two-path logic (#447 #461).
                if no_new_privileges {
                    if let Some(ref filter) = seccomp_filter {
                        if ambient_cap_numbers.is_empty() {
                            const PR_SET_NO_NEW_PRIVS: i32 = 38;
                            let r = libc::prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
                            if r != 0 {
                                return Err(pre_exec_err(
                                    "PR_SET_NO_NEW_PRIVS",
                                    io::Error::last_os_error(),
                                ));
                            }
                        }
                        crate::seccomp::apply_filter_no_nnp(filter)?;
                    }
                }

                // Install user_notif filter (NNP=true path, mirrors spawn() step 7.1).
                // Uses CAP_SYS_ADMIN (still held here; NNP deferred to step 8.7).
                if no_new_privileges && !user_notif_bpf_i.is_empty() {
                    let notif_fd = crate::notif::install_user_notif_filter(&user_notif_bpf_i)?;
                    crate::notif::send_notif_fd(notif_child_sock_i, notif_fd)?;
                    libc::close(notif_fd);
                    libc::close(notif_child_sock_i);
                }

                // Step 8: OCI sync (same as spawn()).
                if let Some((ready_w, listen_fd)) = oci_sync {
                    let pid: i32 = libc::getpid();
                    let pid_bytes = pid.to_ne_bytes();
                    libc::write(ready_w, pid_bytes.as_ptr() as *const libc::c_void, 4);
                    libc::close(ready_w);
                    let conn = libc::accept4(listen_fd, ptr::null_mut(), ptr::null_mut(), 0);
                    if conn >= 0 {
                        let mut buf = [0u8; 1];
                        libc::read(conn, buf.as_mut_ptr() as *mut libc::c_void, 1);
                        libc::close(conn);
                    }
                    libc::close(listen_fd);
                }

                // Step 8.5: Set UID/GID after OCI sync (mirrors spawn()).
                if !additional_gids.is_empty() {
                    let result = libc::setgroups(additional_gids.len(), additional_gids.as_ptr());
                    if result != 0 {
                        return Err(pre_exec_err("setgroups", io::Error::last_os_error()));
                    }
                }

                if let Some(mask) = umask_val {
                    libc::umask(mask);
                }

                // PR_SET_KEEPCAPS: preserve permitted caps across setuid(non-root).
                if uid.is_some_and(|u| u != 0)
                    && (!ambient_cap_numbers.is_empty() || capabilities.is_some())
                {
                    const PR_SET_KEEPCAPS: i32 = 8;
                    libc::prctl(PR_SET_KEEPCAPS, 1, 0, 0, 0);
                }

                if let Some(gid_val) = gid {
                    let result = libc::setgid(gid_val);
                    if result != 0 {
                        return Err(pre_exec_err("setgid", io::Error::last_os_error()));
                    }
                }
                if let Some(uid_val) = uid {
                    let result = libc::setuid(uid_val);
                    if result != 0 {
                        return Err(pre_exec_err("setuid", io::Error::last_os_error()));
                    }
                }

                // Step 8.6: Apply capability set after setuid.
                // capset() must follow setuid() — doing it before zeroes CAP_SETUID,
                // causing setuid(non-root) to fail with EPERM.
                if let Some(keep_caps) = capabilities {
                    let bits = keep_caps.bits();
                    let lo = bits as u32;
                    let hi = (bits >> 32) as u32;
                    #[repr(C)]
                    struct CapHeader {
                        version: u32,
                        pid: i32,
                    }
                    #[repr(C)]
                    struct CapData {
                        effective: u32,
                        permitted: u32,
                        inheritable: u32,
                    }
                    let header = CapHeader {
                        version: 0x2008_0522,
                        pid: 0,
                    };
                    let data = [
                        CapData {
                            effective: lo,
                            permitted: lo,
                            inheritable: lo,
                        },
                        CapData {
                            effective: hi,
                            permitted: hi,
                            inheritable: hi,
                        },
                    ];
                    let ret =
                        libc::syscall(libc::SYS_capset, &header as *const CapHeader, data.as_ptr());
                    if ret != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }

                // Re-raise ambient capabilities after setuid (mirrors spawn()).
                for &cap_num in &ambient_cap_numbers {
                    libc::prctl(
                        libc::PR_CAP_AMBIENT,
                        libc::PR_CAP_AMBIENT_RAISE as libc::c_ulong,
                        cap_num as libc::c_ulong,
                        0,
                        0,
                    );
                }

                // Step 8.7: Set NNP after all capability setup (mirrors spawn() step 8.7).
                if no_new_privileges {
                    const PR_SET_NO_NEW_PRIVS: i32 = 38;
                    let result = libc::prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
                    if result != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }

                Ok(())
            });
        }

        // Spawn the idmap helper thread (same logic as in spawn()).
        if use_id_helpers || needs_parent_idmap {
            let uid_maps_h = self.uid_maps.clone();
            let gid_maps_h = self.gid_maps.clone();
            let ready_r = idmap_ready_r_i;
            let done_w = idmap_done_w_i;
            let via_helpers = use_id_helpers;

            std::thread::spawn(move || {
                let mut pid_bytes = [0u8; 4];
                let n =
                    unsafe { libc::read(ready_r, pid_bytes.as_mut_ptr() as *mut libc::c_void, 4) };
                unsafe { libc::close(ready_r) };
                if n != 4 {
                    unsafe { libc::close(done_w) };
                    return;
                }
                let child_pid = u32::from_ne_bytes(pid_bytes);

                // 0x01 = maps written successfully; 0x00 = failure (child must abort).
                let status: u8 = if via_helpers {
                    let mut ok = true;
                    if let Err(e) = crate::idmap::apply_uid_map(child_pid, &uid_maps_h) {
                        log::warn!("newuidmap failed: {}", e);
                        ok = false;
                    }
                    if let Err(e) = crate::idmap::apply_gid_map(child_pid, &gid_maps_h) {
                        log::warn!("newgidmap failed: {}", e);
                        ok = false;
                    }
                    u8::from(ok)
                } else {
                    if !uid_maps_h.is_empty() {
                        let path = format!("/proc/{}/uid_map", child_pid);
                        let content: String = uid_maps_h
                            .iter()
                            .map(|m| format!("{} {} {}\n", m.inside, m.outside, m.count))
                            .collect();
                        if let Err(e) = std::fs::write(&path, content.as_bytes()) {
                            log::warn!("write uid_map for pid {}: {}", child_pid, e);
                        }
                    }
                    if !gid_maps_h.is_empty() {
                        // See spawn(): keep setgroups "allow" when we hold CAP_SETGID so
                        // the container can call setgroups(2) (apt/_apt, su). Only the
                        // unprivileged path must deny before an own-id gid_map.
                        const CAP_SETGID: u32 = 6;
                        if !has_effective_cap(CAP_SETGID) {
                            let sg_path = format!("/proc/{}/setgroups", child_pid);
                            let _ = std::fs::write(&sg_path, b"deny\n");
                        }
                        let path = format!("/proc/{}/gid_map", child_pid);
                        let content: String = gid_maps_h
                            .iter()
                            .map(|m| format!("{} {} {}\n", m.inside, m.outside, m.count))
                            .collect();
                        if let Err(e) = std::fs::write(&path, content.as_bytes()) {
                            log::warn!("write gid_map for pid {}: {}", child_pid, e);
                        }
                    }
                    1u8
                };

                unsafe { libc::write(done_w, [status].as_ptr() as *const libc::c_void, 1) };
                unsafe { libc::close(done_w) };
            });
        }

        // Spawn the pasta helper thread (same logic as in spawn()).
        let pasta_result_rx_i = if is_pasta {
            let (result_tx, result_rx) = std::sync::mpsc::channel();
            let ready_r = pasta_pid_r_i;
            let go_w = pasta_go_w_i;
            let port_forwards = self.port_forwards.clone();
            std::thread::spawn(move || {
                let mut pid_bytes = [0u8; 4];
                let n =
                    unsafe { libc::read(ready_r, pid_bytes.as_mut_ptr() as *mut libc::c_void, 4) };
                unsafe { libc::close(ready_r) };
                if n != 4 {
                    let _ = result_tx.send(Err(io::Error::other(
                        "pasta: container process exited before namespace setup completed",
                    )));
                    unsafe { libc::close(go_w) };
                    return;
                }
                let pid = u32::from_ne_bytes(pid_bytes);
                let setup_result = crate::network::setup_pasta_network(pid, &port_forwards);
                let status: u8 = u8::from(setup_result.is_ok());
                let _ = result_tx.send(setup_result);
                unsafe { libc::write(go_w, [status].as_ptr() as *const libc::c_void, 1) };
                unsafe { libc::close(go_w) };
            });
            Some(result_rx)
        } else {
            None
        };

        // Spawn the process
        let child_inner = match self.inner.spawn() {
            Ok(c) => c,
            Err(e) => {
                if use_id_helpers || needs_parent_idmap {
                    // Close child-side pipe ends to unblock the helper thread.
                    unsafe { libc::close(idmap_ready_w_i) };
                    unsafe { libc::close(idmap_done_r_i) };
                }
                if is_pasta {
                    unsafe { libc::close(pasta_pid_w_i) };
                    unsafe { libc::close(pasta_go_r_i) };
                    if let Some(rx) = pasta_result_rx_i {
                        if let Ok(Err(pasta_err)) = rx.recv() {
                            return Err(Error::Io(pasta_err));
                        }
                    }
                }
                return Err(Error::Spawn(e));
            }
        };

        // Close child-side pipe ends in the parent (child inherited them via fork).
        if use_id_helpers || needs_parent_idmap {
            unsafe { libc::close(idmap_ready_w_i) };
            unsafe { libc::close(idmap_done_r_i) };
        }
        if is_pasta {
            unsafe { libc::close(pasta_pid_w_i) };
            unsafe { libc::close(pasta_go_r_i) };
        }

        // Close the slave in the parent — only the child should have it.
        // If we keep it open, POLLHUP on the master will never fire when
        // the container exits (because we still hold a reference to the slave).
        drop(slave);
        drop(join_ns_files);

        // For rootless: set up cgroup parent-side; for root: use the pre-created handle.
        // For root + PID namespace, write cgroup_pid from the host (same as spawn()).
        let cgroup_pid = find_container_pid(child_inner.id()).unwrap_or_else(|| child_inner.id());
        if let Some(ref procs_path) = parent_cgroup_procs_path_i {
            let pid_str = format!("{}\n", cgroup_pid);
            if let Err(e) = std::fs::write(procs_path, pid_str.as_bytes()) {
                log::warn!(
                    "cgroup self-assign interactive (parent): {}: {}",
                    procs_path,
                    e
                );
            }
        }
        let cgroup = if let Some(ref cfg) = self.cgroup_config {
            if is_rootless {
                match crate::cgroup_rootless::setup_rootless_cgroup(cfg, cgroup_pid) {
                    Ok(cg) => Some(CgroupHandle::Rootless(cg)),
                    Err(e) => {
                        log::warn!("rootless cgroup setup failed, skipping: {}", e);
                        None
                    }
                }
            } else {
                pre_cgroup_handle_i.map(CgroupHandle::Root)
            }
        } else {
            None
        };

        // Bridge networking was fully set up before fork; nothing to do here.
        let network = bridge_network;

        // Pasta: the helper thread spawned before self.inner.spawn() above has
        // already handed the child's announced pid to `pasta` and signalled it
        // to proceed — see spawn()'s equivalent block for the full rationale.
        let pasta: Option<crate::network::PastaSetup> = if let Some(rx) = pasta_result_rx_i {
            match rx.recv() {
                Ok(Ok(setup)) => Some(setup),
                Ok(Err(e)) => return Err(Error::Io(e)),
                Err(_) => {
                    return Err(Error::Io(io::Error::other(
                        "pasta setup thread disconnected unexpectedly",
                    )));
                }
            }
        } else {
            None
        };

        // Receive the user_notif fd and start the supervisor thread.
        let supervisor_thread: Option<std::thread::JoinHandle<()>> =
            if let Some(handler) = user_notif_handler_i {
                unsafe { libc::close(notif_child_sock_i) };
                match crate::notif::recv_notif_fd(notif_parent_sock_i) {
                    Ok(notif_fd) => {
                        unsafe { libc::close(notif_parent_sock_i) };
                        Some(std::thread::spawn(move || {
                            crate::notif::run_supervisor_loop(notif_fd, handler);
                            unsafe { libc::close(notif_fd) };
                        }))
                    }
                    Err(e) => {
                        log::warn!("failed to receive user_notif fd (interactive): {}", e);
                        unsafe { libc::close(notif_parent_sock_i) };
                        None
                    }
                }
            } else {
                if notif_parent_sock_i >= 0 {
                    unsafe { libc::close(notif_parent_sock_i) };
                }
                None
            };

        Ok(crate::pty::InteractiveSession {
            master,
            child: Child {
                inner: ChildInner::Process(child_inner),
                cgroup,
                network,
                secondary_networks,
                pasta,
                overlay_merged_dir,
                overlay_alias_dir,
                native_overlay_host_mounted,
                dns_temp_dir,
                hosts_temp_dir,
                fuse_overlay_child,
                fuse_overlay_merged,
                supervisor_thread,
            },
        })
    }
}

/// A handle to a spawned child process.
///
/// Provides access to the process ID and methods to wait for completion.
/// Similar to [`std::process::Child`] but specifically for containerized processes.
///
/// # Examples
///
/// ```no_run
/// use pelagos::container::{Command, Namespace};
///
/// let mut child = Command::new("/bin/sleep")
///     .args(["5"])
///     .with_namespaces(Namespace::PID)
///     .spawn()?;
///
/// println!("Spawned process with PID: {}", child.pid());
///
/// let status = child.wait()?;
/// println!("Process exited with: {:?}", status);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
/// Handle for either a root (cgroups-rs) or rootless (direct fs) cgroup.
pub(crate) enum CgroupHandle {
    Root(cgroups_rs::fs::Cgroup),
    Rootless(crate::cgroup_rootless::RootlessCgroup),
}

/// Inner handle for a spawned child — either an OS process or an embedded Wasm thread.
pub(crate) enum ChildInner {
    /// Standard OS process (Linux containers and subprocess Wasm dispatch).
    Process(std::process::Child),
    /// In-process Wasm execution running in a background thread.
    ///
    /// The thread returns the WASI exit code as `i32`.
    /// Wrapped in `Option` so it can be taken by value in `wait()`.
    /// stdout/stderr are the read-ends of OS pipes when Stdio::Piped was
    /// requested; the write-ends are dup2'd into the thread before wasmtime runs.
    #[cfg(feature = "embedded-wasm")]
    Embedded {
        handle: Option<std::thread::JoinHandle<i32>>,
        stdout: Option<std::process::ChildStdout>,
        stderr: Option<std::process::ChildStderr>,
    },
}

pub struct Child {
    inner: ChildInner,
    /// Optional cgroup for this container. Deleted after the child exits.
    pub(crate) cgroup: Option<CgroupHandle>,
    /// Optional network state (veth pair). Torn down after the child exits.
    network: Option<crate::network::NetworkSetup>,
    /// Secondary network attachments (eth1, eth2, ...). Torn down before primary.
    secondary_networks: Vec<crate::network::NetworkSetup>,
    /// Optional pasta relay process. Killed after the child exits.
    pasta: Option<crate::network::PastaSetup>,
    /// Overlay merged-dir created before fork; removed after the child exits.
    overlay_merged_dir: Option<PathBuf>,
    /// Short symlink aliases of the overlay's lower layers (#612); removed at teardown.
    overlay_alias_dir: Option<PathBuf>,
    /// True when the native overlayfs was mounted in the host namespace before fork (#451).
    /// Cleanup must call umount2(merged, MNT_DETACH) before removing the overlay base dir.
    native_overlay_host_mounted: bool,
    /// Per-container DNS temp dir (`/run/pelagos/dns-{pid}-{n}/`); removed after child exits.
    dns_temp_dir: Option<PathBuf>,
    /// Per-container hosts temp dir; removed after child exits.
    hosts_temp_dir: Option<PathBuf>,
    /// fuse-overlayfs subprocess (root mode only). Unmounted + reaped after child exits.
    fuse_overlay_child: Option<std::process::Child>,
    /// Merged dir path for fuse-overlayfs unmount (root mode: fusermount3 path).
    fuse_overlay_merged: Option<PathBuf>,
    /// Supervisor thread for SECCOMP_RET_USER_NOTIF interception (if configured).
    /// Joined when the child exits.
    supervisor_thread: Option<std::thread::JoinHandle<()>>,
}

/// Find the actual container process PID when a PID-namespace double-fork is used.
///
/// With `Namespace::PID`, `spawn()` returns an intermediate waiter (the direct
/// child) that forks the real container as a grandchild and immediately calls
/// `waitpid`. Cgroup limits must target the grandchild, not the waiter.
///
/// Reads `/proc/{pid}/task/{pid}/children`, which is populated as soon as the
/// fork completes — guaranteed by the time `spawn()` returns, because the
/// intermediate only closes the CLOEXEC error pipe *after* forking the grandchild.
///
/// Returns `None` for single-fork containers (no PID namespace → no grandchild).
fn find_container_pid(intermediate_pid: u32) -> Option<u32> {
    let path = format!(
        "/proc/{}/task/{}/children",
        intermediate_pid, intermediate_pid
    );
    let contents = std::fs::read_to_string(&path).ok()?;
    contents.split_whitespace().next()?.parse::<u32>().ok()
}

impl Child {
    /// Returns the process ID of the child.
    pub fn pid(&self) -> i32 {
        match &self.inner {
            ChildInner::Process(c) => c.id() as i32,
            #[cfg(feature = "embedded-wasm")]
            ChildInner::Embedded { .. } => 0,
        }
    }

    /// Returns the host-side veth interface name if bridge networking is active.
    pub fn veth_name(&self) -> Option<&str> {
        self.network.as_ref().map(|n| n.veth_host.as_str())
    }

    /// Returns the named network namespace name (e.g. `rem-12345-0`) if bridge
    /// networking is active. Useful for verifying teardown in tests.
    pub fn netns_name(&self) -> Option<&str> {
        self.network.as_ref().map(|n| n.ns_name.as_str())
    }

    /// Returns the container's bridge IP (e.g. `172.19.0.5`) if bridge networking is active.
    pub fn container_ip(&self) -> Option<String> {
        self.network.as_ref().map(|n| n.container_ip.to_string())
    }

    /// Returns all network IPs as `(network_name, ip_string)` pairs.
    ///
    /// Includes the primary network (if any) and all secondary networks.
    pub fn container_ips(&self) -> Vec<(&str, String)> {
        let mut ips = Vec::new();
        if let Some(ref net) = self.network {
            ips.push((net.network_name.as_str(), net.container_ip.to_string()));
        }
        for net in &self.secondary_networks {
            ips.push((net.network_name.as_str(), net.container_ip.to_string()));
        }
        ips
    }

    /// Returns the container's IP on a specific network, or `None` if not attached.
    pub fn container_ip_on(&self, network_name: &str) -> Option<String> {
        if let Some(ref net) = self.network {
            if net.network_name == network_name {
                return Some(net.container_ip.to_string());
            }
        }
        for net in &self.secondary_networks {
            if net.network_name == network_name {
                return Some(net.container_ip.to_string());
            }
        }
        None
    }

    /// Returns the secondary network setups (for test assertions).
    pub fn secondary_networks(&self) -> &[crate::network::NetworkSetup] {
        &self.secondary_networks
    }

    /// Returns the overlay merged-dir path if an overlay filesystem was configured.
    ///
    /// The path is removed by `wait()` / `wait_with_output()`. Useful in tests to
    /// verify cleanup without relying on global directory state.
    pub fn overlay_merged_dir(&self) -> Option<&std::path::Path> {
        self.overlay_merged_dir.as_deref()
    }

    /// Take ownership of the child's piped stdout handle.
    ///
    /// Returns `None` if stdout was not set to `Stdio::Piped`, or if already taken.
    /// Call this once before `wait()` to stream output concurrently.
    pub fn take_stdout(&mut self) -> Option<std::process::ChildStdout> {
        match &mut self.inner {
            ChildInner::Process(c) => c.stdout.take(),
            #[cfg(feature = "embedded-wasm")]
            ChildInner::Embedded { stdout, .. } => stdout.take(),
        }
    }

    /// Take ownership of the child's piped stderr handle.
    ///
    /// Returns `None` if stderr was not set to `Stdio::Piped`, or if already taken.
    /// Call this once before `wait()` to stream output concurrently.
    pub fn take_stderr(&mut self) -> Option<std::process::ChildStderr> {
        match &mut self.inner {
            ChildInner::Process(c) => c.stderr.take(),
            #[cfg(feature = "embedded-wasm")]
            ChildInner::Embedded { stderr, .. } => stderr.take(),
        }
    }

    /// Internal: block until the child finishes and return the raw OS exit status.
    ///
    /// Handles both the process and embedded-wasm variants uniformly.
    fn wait_inner(&mut self) -> Result<StdExitStatus, Error> {
        match &mut self.inner {
            ChildInner::Process(c) => c.wait().map_err(Error::Wait),
            #[cfg(feature = "embedded-wasm")]
            ChildInner::Embedded { handle: h, .. } => {
                let code = h
                    .take()
                    .expect("wait_inner() called twice on embedded child")
                    .join()
                    .unwrap_or(1);
                use std::os::unix::process::ExitStatusExt;
                Ok(StdExitStatus::from_raw((code & 0xff) << 8))
            }
        }
    }

    /// Wait for the child process to exit.
    ///
    /// This will block until the process terminates and return its exit status.
    /// If a cgroup was configured, it is deleted after the child exits.
    pub fn wait(&mut self) -> Result<ExitStatus, Error> {
        let status = self.wait_inner()?;
        // Read the OOM-kill counter from the cgroup BEFORE teardown removes it (#343).
        let oom_killed = self
            .cgroup_path()
            .map(|p| cgroup_oom_killed(&p))
            .unwrap_or(false);
        self.teardown_resources(false);
        Ok(ExitStatus {
            inner: status,
            oom_killed,
        })
    }

    /// Wait for the child process to exit, preserving the overlay base directory.
    ///
    /// Performs all normal teardown (cgroup, network, pasta, fuse-overlayfs, dns/hosts)
    /// but **does not remove** the overlay base directory. Instead, it returns the
    /// path to the overlay base dir (parent of `merged/`) so the caller can inspect
    /// the upper layer before cleaning up.
    ///
    /// Used by the build engine to extract modified files from each RUN step.
    pub fn wait_preserve_overlay(&mut self) -> Result<(ExitStatus, Option<PathBuf>), Error> {
        let status = self.wait_inner()?;
        // Capture the overlay base dir path before teardown consumes it.
        let overlay_base = self
            .overlay_merged_dir
            .as_ref()
            .and_then(|merged| merged.parent().map(|p| p.to_path_buf()));
        self.teardown_resources(true);
        Ok((
            ExitStatus {
                inner: status,
                oom_killed: false,
            },
            overlay_base,
        ))
    }

    /// Wait for the child to exit and collect all output.
    ///
    /// Returns (exit_status, stdout_bytes, stderr_bytes).
    /// Only works if Stdio::Piped was set for stdout/stderr.
    /// If a cgroup was configured, it is deleted after the child exits.
    pub fn wait_with_output(&mut self) -> Result<(ExitStatus, Vec<u8>, Vec<u8>), Error> {
        use std::io::Read;
        // Drain stdout/stderr before waiting (avoids pipe deadlock on large output).
        let mut stdout_buf = Vec::new();
        let mut stderr_buf = Vec::new();
        match &mut self.inner {
            ChildInner::Process(c) => {
                if let Some(mut out) = c.stdout.take() {
                    let _ = out.read_to_end(&mut stdout_buf);
                }
                if let Some(mut err) = c.stderr.take() {
                    let _ = err.read_to_end(&mut stderr_buf);
                }
            }
            #[cfg(feature = "embedded-wasm")]
            ChildInner::Embedded { stdout, stderr, .. } => {
                if let Some(mut out) = stdout.take() {
                    let _ = out.read_to_end(&mut stdout_buf);
                }
                if let Some(mut err) = stderr.take() {
                    let _ = err.read_to_end(&mut stderr_buf);
                }
            }
        }
        let status = self.wait_inner()?;
        let oom_killed = self
            .cgroup_path()
            .map(|p| cgroup_oom_killed(&p))
            .unwrap_or(false);
        self.teardown_resources(false);
        Ok((
            ExitStatus {
                inner: status,
                oom_killed,
            },
            stdout_buf,
            stderr_buf,
        ))
    }

    /// Read current resource usage from the container's cgroup.
    ///
    /// Returns statistics on memory, CPU, and process count. Only available
    /// if the container was spawned with cgroup limits configured (e.g.
    /// [`Command::with_cgroup_memory`]). Returns zeros if no cgroup is active.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let stats = child.resource_stats()?;
    /// println!("Memory: {} bytes", stats.memory_current_bytes);
    /// println!("CPU: {} ns", stats.cpu_usage_ns);
    /// println!("PIDs: {}", stats.pids_current);
    /// ```
    /// Return the relative cgroup path for this container (e.g. `"pelagos-1234-0"`),
    /// or `None` if no cgroup was configured.  The cgroup remains on the filesystem
    /// until [`Child::wait`] is called, so this is safe to call after the container
    /// process has exited.
    pub fn cgroup_path(&self) -> Option<String> {
        match self.cgroup.as_ref()? {
            CgroupHandle::Root(cg) => Some(cg.path().to_string()),
            CgroupHandle::Rootless(_) => None,
        }
    }

    pub fn resource_stats(&self) -> Result<crate::cgroup::ResourceStats, Error> {
        if let Some(ref cg) = self.cgroup {
            match cg {
                CgroupHandle::Root(cg) => crate::cgroup::read_stats(cg).map_err(Error::Io),
                CgroupHandle::Rootless(cg) => {
                    crate::cgroup_rootless::read_rootless_stats(cg).map_err(Error::Io)
                }
            }
        } else {
            Ok(crate::cgroup::ResourceStats::default())
        }
    }

    /// Tear down all resources owned by this `Child`.
    ///
    /// Uses `take()` / `drain()` so the method is idempotent — calling it
    /// twice (e.g. from `wait()` then `Drop`) is harmless.
    ///
    /// When `preserve_overlay` is true the overlay base directory is kept
    /// intact (used by the build engine to extract upper-layer diffs).
    fn teardown_resources(&mut self, preserve_overlay: bool) {
        if let Some(cg) = self.cgroup.take() {
            match cg {
                CgroupHandle::Root(cg) => crate::cgroup::teardown_cgroup(cg),
                CgroupHandle::Rootless(ref cg) => {
                    crate::cgroup_rootless::teardown_rootless_cgroup(cg)
                }
            }
        }
        // Tear down secondary networks before primary (veths before netns).
        for net in self.secondary_networks.drain(..) {
            crate::network::teardown_secondary_network(&net);
        }
        if let Some(net) = self.network.take() {
            crate::network::teardown_network(net);
        }
        if let Some(ref mut p) = self.pasta.take() {
            crate::network::teardown_pasta_network(p);
        }
        // Unmount fuse-overlayfs before removing the overlay base dir.
        // Root mode: unmount fuse-overlayfs via fusermount3 from host namespace.
        // (Rootless fuse-overlayfs runs in the container's private mount namespace —
        // it unmounts automatically when the container's mount namespace is destroyed.)
        if let Some(fuse_merged) = self.fuse_overlay_merged.take() {
            let merged_str = fuse_merged.to_string_lossy();
            let unmounted = std::process::Command::new("fusermount3")
                .args(["-u", &*merged_str])
                .status()
                .is_ok_and(|s| s.success())
                || std::process::Command::new("fusermount")
                    .args(["-u", &*merged_str])
                    .status()
                    .is_ok_and(|s| s.success());
            if !unmounted {
                log::warn!(
                    "failed to unmount fuse-overlayfs at {}; is fusermount3 installed?",
                    merged_str
                );
            }
        }
        if let Some(ref mut fuse_child) = self.fuse_overlay_child.take() {
            match fuse_child.try_wait() {
                Ok(Some(_)) => {}
                _ => {
                    log::warn!("fuse-overlayfs did not exit after unmount; killing");
                    let _ = fuse_child.kill();
                }
            }
            let _ = fuse_child.wait();
        }
        // Unmount native overlay from host namespace before removing the base dir (#451).
        // When native_overlay_host_mounted=true the overlay was created in the parent
        // process; it must be explicitly detached before the merged dir is removed.
        if self.native_overlay_host_mounted {
            if let Some(ref merged) = self.overlay_merged_dir {
                if let Ok(c) = std::ffi::CString::new(merged.as_os_str().as_encoded_bytes()) {
                    unsafe { libc::umount2(c.as_ptr(), libc::MNT_DETACH) };
                }
            }
        }
        if !preserve_overlay {
            if let Some(ref merged) = self.overlay_merged_dir.take() {
                if let Some(parent) = merged.parent() {
                    // Guarded: never remove a path outside pelagos-managed dirs,
                    // even if the overlay base were somehow mis-computed (#347).
                    let _ = crate::paths::guarded_remove_dir_all(parent);
                }
            }
        }
        // Symlink aliases of the lower layers (#612) are only needed until the mount;
        // removing them never touches the layers (remove_dir_all does not follow links).
        if let Some(ref dir) = self.overlay_alias_dir.take() {
            let _ = crate::paths::guarded_remove_dir_all(dir);
        }
        if let Some(ref dir) = self.dns_temp_dir.take() {
            let _ = crate::paths::guarded_remove_dir_all(dir);
        }
        if let Some(ref dir) = self.hosts_temp_dir.take() {
            let _ = crate::paths::guarded_remove_dir_all(dir);
        }
        // Join the user_notif supervisor thread (it exits when the notif_fd is closed,
        // which happens when the child process exits and the kernel drops the fd).
        if let Some(thread) = self.supervisor_thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        match &mut self.inner {
            ChildInner::Process(c) => {
                // Kill the child process if still alive, then reap to avoid zombies.
                let _ = c.kill();
                let _ = c.wait();
            }
            #[cfg(feature = "embedded-wasm")]
            ChildInner::Embedded { handle: h, .. } => {
                // Detach: thread completes on its own (cannot kill a thread safely).
                drop(h.take());
            }
        }
        // Teardown resources that wait() would normally clean up.
        // All fields use take()/drain() so this is safe even if wait() already ran.
        self.teardown_resources(false);
    }
}

/// Exit status of a terminated child process.
#[derive(Debug, Clone)]
pub struct ExitStatus {
    inner: StdExitStatus,
    /// True if the kernel OOM killer terminated a process in the container's
    /// cgroup. Captured in `wait()` from `memory.events` before the cgroup is
    /// torn down, so callers (CRI `OOMKilled` reporting, #343) can distinguish
    /// an out-of-memory kill from an ordinary SIGKILL.
    oom_killed: bool,
}

impl ExitStatus {
    /// Returns true if the process exited successfully (status code 0).
    pub fn success(&self) -> bool {
        self.inner.success()
    }

    /// Returns the exit code if the process terminated normally.
    pub fn code(&self) -> Option<i32> {
        self.inner.code()
    }

    /// Returns the signal that terminated the process, if any.
    pub fn signal(&self) -> Option<i32> {
        self.inner.signal()
    }

    /// Returns true if the container was killed by the kernel OOM killer.
    ///
    /// Detected from the cgroup-v2 `memory.events` `oom_kill` counter at reap
    /// time. Always false for OOM-incapable runs (no cgroup, rootless) or when
    /// the counter could not be read.
    pub fn oom_killed(&self) -> bool {
        self.oom_killed
    }
}

/// Read the cgroup-v2 `memory.events` OOM-kill counters for a relative cgroup
/// path (e.g. `"kubepods/podXXX/cYYY"`). Returns true if the kernel OOM killer
/// has killed at least one process in this cgroup. Best-effort: any missing
/// file or parse failure returns false (the container simply isn't reported as
/// OOM-killed). Must be read before the cgroup directory is removed.
fn cgroup_oom_killed(rel_path: &str) -> bool {
    let path = format!(
        "/sys/fs/cgroup/{}/memory.events",
        rel_path.trim_start_matches('/')
    );
    let Ok(data) = std::fs::read_to_string(&path) else {
        return false;
    };
    for line in data.lines() {
        let mut it = line.split_whitespace();
        if let (Some(key), Some(val)) = (it.next(), it.next()) {
            if (key == "oom_kill" || key == "oom_group_kill") && val.parse::<u64>().unwrap_or(0) > 0
            {
                return true;
            }
        }
    }
    false
}

/// Errors that can occur during container operations.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Failed to unshare namespaces
    #[error("Failed to unshare namespaces: {0}")]
    Unshare(#[source] nix::Error),

    /// Failed to change root directory
    #[error("Failed to chroot to {path}: {source}")]
    Chroot {
        path: String,
        #[source]
        source: nix::Error,
    },

    /// Failed to change directory after chroot
    #[error("Failed to chdir to {path} after chroot: {source}")]
    Chdir {
        path: String,
        #[source]
        source: io::Error,
    },

    /// Failed to execute pre_exec callback
    #[error("Pre-exec callback failed: {0}")]
    PreExec(#[source] io::Error),

    /// Failed to spawn the process
    #[error("Failed to spawn process: {0}")]
    Spawn(#[source] io::Error),

    /// Failed to wait for process completion
    #[error("Failed to wait for process: {0}")]
    Wait(#[source] io::Error),

    /// Failed to setup or apply seccomp filter
    #[error("Seccomp error: {0}")]
    Seccomp(#[source] io::Error),

    /// Generic I/O error
    #[error("{0}")]
    Io(#[from] io::Error),
}

/// UID mapping for user namespaces.
///
/// Maps user IDs from inside the container to outside the container.
/// Allows unprivileged users to appear as root inside the container.
///
/// # Examples
///
/// ```ignore
/// // Map container root (0) to host user 1000
/// UidMap { inside: 0, outside: 1000, count: 1 }
///
/// // Map range of 1000 UIDs
/// UidMap { inside: 0, outside: 100000, count: 1000 }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UidMap {
    /// UID inside the container
    pub inside: u32,
    /// UID outside the container (on the host)
    pub outside: u32,
    /// Number of consecutive UIDs to map
    pub count: u32,
}

/// GID mapping for user namespaces.
///
/// Maps group IDs from inside the container to outside the container.
///
/// # Examples
///
/// ```ignore
/// // Map container root group (0) to host group 1000
/// GidMap { inside: 0, outside: 1000, count: 1 }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GidMap {
    /// GID inside the container
    pub inside: u32,
    /// GID outside the container (on the host)
    pub outside: u32,
    /// Number of consecutive GIDs to map
    pub count: u32,
}

/// Resource limit (rlimit) configuration.
///
/// Controls resource usage for the containerized process.
///
/// # Examples
///
/// ```ignore
/// // Limit open file descriptors to 1024
/// ResourceLimit {
///     resource: libc::RLIMIT_NOFILE,
///     soft: 1024,
///     hard: 1024,
/// }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceLimit {
    /// Resource type (e.g., libc::RLIMIT_NOFILE, libc::RLIMIT_AS)
    pub resource: RlimitResource,
    /// Soft limit (can be increased up to hard limit)
    pub soft: libc::rlim_t,
    /// Hard limit (requires privileges to increase)
    pub hard: libc::rlim_t,
}

/// A device node to create inside the container.
///
/// Used with `with_device()` to create character (`'c'`), block (`'b'`), or
/// FIFO (`'p'`) devices in the container's `/dev`.
#[derive(Debug, Clone)]
pub struct DeviceNode {
    /// Absolute path inside the container (e.g. `/dev/fuse`)
    pub path: PathBuf,
    /// Device type: `'c'` character, `'b'` block, `'p'` FIFO
    pub kind: char,
    /// Major device number
    pub major: u64,
    /// Minor device number
    pub minor: u64,
    /// File mode (permissions), e.g. `0o666`
    pub mode: u32,
    /// Owner UID
    pub uid: u32,
    /// Owner GID
    pub gid: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    // A pre_exec hook that fails with a real syscall errno (e.g. ENOENT when a
    // leaked bind mount leaves a ghost mountpoint on the shared rootfs) must
    // surface that errno to the parent, not let std mask it to EINVAL(22). This
    // is the bug that made an ENOENT DNS bind read as "Invalid argument (os
    // error 22)" and sent a debugging session chasing a phantom kernel problem.
    #[test]
    fn test_pre_exec_err_preserves_real_errno() {
        let e = pre_exec_err("dns bind mount", io::Error::from_raw_os_error(libc::ENOENT));
        assert_eq!(
            e.raw_os_error(),
            Some(libc::ENOENT),
            "pre_exec_err must preserve ENOENT, not mask it to EINVAL"
        );
    }

    // When the source error genuinely has no errno, pre_exec_err keeps the
    // context message (the parent will still see EINVAL, but logs show why).
    #[test]
    fn test_pre_exec_err_keeps_context_when_no_errno() {
        let e = pre_exec_err("some ctx", io::Error::other("boom"));
        assert_eq!(e.raw_os_error(), None);
        assert!(e.to_string().contains("some ctx: boom"));
    }

    #[test]
    fn test_resolve_mount_target_follows_var_run_symlink() {
        // Image rootfs where /var/run is a symlink to /run (Alpine/Debian/Ubuntu).
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("run")).unwrap();
        std::fs::create_dir_all(root.path().join("var")).unwrap();
        std::os::unix::fs::symlink("/run", root.path().join("var/run")).unwrap();

        // The SA-token destination must resolve through the symlink to the real
        // /run/secrets/... path, not land inside the var/run symlink.
        let resolved = resolve_mount_target_in_root(
            root.path(),
            std::path::Path::new("/var/run/secrets/kubernetes.io/serviceaccount"),
        );
        assert_eq!(
            resolved,
            root.path().join("run/secrets/kubernetes.io/serviceaccount")
        );
    }

    #[test]
    fn test_resolve_mount_target_relative_symlink() {
        // A relative symlink resolves against its own parent directory.
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("real")).unwrap();
        std::os::unix::fs::symlink("real", root.path().join("link")).unwrap();

        let resolved =
            resolve_mount_target_in_root(root.path(), std::path::Path::new("/link/data"));
        assert_eq!(resolved, root.path().join("real/data"));
    }

    #[test]
    fn test_resolve_mount_target_no_symlink_passthrough() {
        // Plain directory destinations are unchanged (leading slash stripped).
        let root = tempfile::tempdir().unwrap();
        let resolved = resolve_mount_target_in_root(root.path(), std::path::Path::new("/data/sub"));
        assert_eq!(resolved, root.path().join("data/sub"));
    }

    #[test]
    fn test_resolve_mount_target_parent_clamped_at_root() {
        // `..` components cannot escape the rootfs.
        let root = tempfile::tempdir().unwrap();
        let resolved =
            resolve_mount_target_in_root(root.path(), std::path::Path::new("/../../etc/passwd"));
        assert_eq!(resolved, root.path().join("etc/passwd"));
    }

    #[test]
    fn test_resolve_mount_target_absolute_symlink_cannot_escape_root() {
        // #349: a malicious image ships `/etc` as an ABSOLUTE symlink pointing at a
        // host path (e.g. `/etc -> /` or `/etc -> /var/lib/pelagos`). Before the
        // pre-pivot mount setup routed targets through this helper, an
        // `effective_root.join("etc")` would be a symlink the kernel dereferences to
        // the HOST path during create_dir_all/mount — letting an image redirect
        // /proc, /sys, /dev or /etc writes onto the host filesystem before pivot_root.
        // The helper must re-root the absolute symlink target back inside the rootfs.
        let root = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/var/lib/pelagos", root.path().join("etc")).unwrap();

        let resolved = resolve_mount_target_in_root(root.path(), std::path::Path::new("/etc"));
        // Resolves to root/var/lib/pelagos — INSIDE the rootfs, never the host path.
        assert_eq!(resolved, root.path().join("var/lib/pelagos"));
        assert!(
            resolved.starts_with(root.path()),
            "resolved target {resolved:?} escaped rootfs {:?}",
            root.path()
        );
    }

    #[test]
    fn test_resolve_mount_target_nested_symlink_target_stays_in_root() {
        // #349: `/dev` is an absolute symlink whose target itself contains another
        // absolute symlink. Every hop must be re-rooted; the final path stays inside.
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("real-dev")).unwrap();
        std::os::unix::fs::symlink("/stage1", root.path().join("dev")).unwrap();
        std::os::unix::fs::symlink("/real-dev", root.path().join("stage1")).unwrap();

        let resolved = resolve_mount_target_in_root(root.path(), std::path::Path::new("/dev"));
        assert_eq!(resolved, root.path().join("real-dev"));
        assert!(resolved.starts_with(root.path()));
    }

    #[test]
    fn test_default_rootfs_propagation() {
        // #341: with no propagation mounts, the root stays fully isolated
        // (rprivate); if any mount requests slave/shared propagation, the root
        // becomes a recursive SLAVE instead — a recursive private/slave applied
        // before the binds would sever their sources from the host peer groups.
        let bm = |p: MountPropagation| BindMount {
            source: PathBuf::from("/h"),
            target: PathBuf::from("/c"),
            readonly: false,
            recursive_readonly: false,
            propagation: p,
        };
        assert_eq!(
            default_rootfs_propagation(&[]),
            libc::MS_REC | libc::MS_PRIVATE
        );
        assert_eq!(
            default_rootfs_propagation(&[bm(MountPropagation::Private)]),
            libc::MS_REC | libc::MS_PRIVATE
        );
        assert_eq!(
            default_rootfs_propagation(&[bm(MountPropagation::HostToContainer)]),
            libc::MS_REC | libc::MS_SLAVE
        );
        assert_eq!(
            default_rootfs_propagation(&[bm(MountPropagation::Bidirectional)]),
            libc::MS_REC | libc::MS_SLAVE
        );
        // Mixed: any non-private mount triggers the slave root.
        assert_eq!(
            default_rootfs_propagation(&[
                bm(MountPropagation::Private),
                bm(MountPropagation::HostToContainer)
            ]),
            libc::MS_REC | libc::MS_SLAVE
        );
    }

    #[test]
    fn test_resolve_mount_target_symlink_loop_terminates() {
        // A symlink cycle must not hang; resolution gives up via the link budget.
        let root = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/b", root.path().join("a")).unwrap();
        std::os::unix::fs::symlink("/a", root.path().join("b")).unwrap();
        // Should return without looping forever (exact value unimportant).
        let _ = resolve_mount_target_in_root(root.path(), std::path::Path::new("/a/x"));
    }

    #[test]
    fn test_namespace_bitflags_combination() {
        let ns = Namespace::UTS | Namespace::PID | Namespace::MOUNT;

        assert!(ns.contains(Namespace::UTS));
        assert!(ns.contains(Namespace::PID));
        assert!(ns.contains(Namespace::MOUNT));
        assert!(!ns.contains(Namespace::NET));
    }

    #[test]
    fn test_namespace_empty() {
        let ns = Namespace::empty();

        assert!(!ns.contains(Namespace::UTS));
        assert!(!ns.contains(Namespace::PID));
        assert!(ns.is_empty());
    }

    #[test]
    fn test_namespace_all() {
        let ns = Namespace::all();

        assert!(ns.contains(Namespace::UTS));
        assert!(ns.contains(Namespace::PID));
        assert!(ns.contains(Namespace::MOUNT));
        assert!(ns.contains(Namespace::NET));
        assert!(ns.contains(Namespace::IPC));
        assert!(ns.contains(Namespace::USER));
        assert!(ns.contains(Namespace::CGROUP));
    }

    #[test]
    fn test_namespace_to_clone_flags() {
        let ns = Namespace::UTS | Namespace::PID;
        let flags = ns.to_clone_flags();

        assert!(flags.contains(CloneFlags::CLONE_NEWUTS));
        assert!(flags.contains(CloneFlags::CLONE_NEWPID));
        assert!(!flags.contains(CloneFlags::CLONE_NEWNS));
    }

    #[test]
    fn test_namespace_difference() {
        let ns1 = Namespace::UTS | Namespace::PID | Namespace::MOUNT;
        let ns2 = Namespace::PID | Namespace::NET;

        let diff = ns1 & !ns2; // Items in ns1 but not in ns2

        assert!(diff.contains(Namespace::UTS));
        assert!(diff.contains(Namespace::MOUNT));
        assert!(!diff.contains(Namespace::PID));
        assert!(!diff.contains(Namespace::NET));
    }

    #[test]
    fn test_command_builder_pattern() {
        let cmd = Command::new("/bin/echo")
            .args(["hello", "world"])
            .with_namespaces(Namespace::UTS)
            .stdin(Stdio::Null)
            .stdout(Stdio::Null)
            .stderr(Stdio::Null);

        // Builder pattern works (compiles)
        assert_eq!(cmd.namespaces, Namespace::UTS);
    }

    #[test]
    fn test_command_chaining() {
        // Test that methods can be chained fluently
        let _cmd = Command::new("/bin/true")
            .args(["arg1"])
            .with_chroot("/tmp")
            .with_namespaces(Namespace::PID | Namespace::MOUNT);

        // Compilation success means chaining works
    }

    #[test]
    fn test_stdio_conversion() {
        let _inherit: process::Stdio = Stdio::Inherit.into();
        let _null: process::Stdio = Stdio::Null.into();
        let _piped: process::Stdio = Stdio::Piped.into();

        // Conversion works (compiles)
    }

    #[test]
    fn test_error_display() {
        let err = Error::Spawn(io::Error::new(io::ErrorKind::NotFound, "test"));
        let msg = format!("{}", err);

        assert!(msg.contains("Failed to spawn process"));
    }

    #[test]
    fn test_error_from_io() {
        let io_err = io::Error::new(io::ErrorKind::PermissionDenied, "test");
        let err: Error = io_err.into();

        match err {
            Error::Io(_) => {}
            _ => panic!("Expected Error::Io variant"),
        }
    }

    // Integration-style tests (would need proper setup to run)

    #[test]
    #[ignore] // Ignore by default - requires root/CAP_SYS_ADMIN
    fn test_spawn_simple_command() {
        let mut child = Command::new("/bin/true")
            .spawn()
            .expect("Failed to spawn /bin/true");

        let status = child.wait().expect("Failed to wait");
        assert!(status.success());
    }

    #[test]
    #[ignore] // Ignore by default - requires root
    fn test_spawn_with_namespace() {
        let mut child = Command::new("/bin/true")
            .with_namespaces(Namespace::UTS)
            .spawn()
            .expect("Failed to spawn with namespace");

        let status = child.wait().expect("Failed to wait");
        assert!(status.success());
    }

    // ── #612: overlay option string longer than one page ──────────────────────

    fn fake_layers(root: &std::path::Path, n: usize) -> Vec<PathBuf> {
        // Same shape and length as the real store: <data>/layers/<64 hex>.
        (0..n)
            .map(|i| {
                let d = root
                    .join("var/lib/pelagos/layers")
                    .join(format!("{:064x}", i + 1));
                std::fs::create_dir_all(&d).unwrap();
                std::fs::write(d.join(format!("f{i}")), b"x").unwrap();
                d
            })
            .collect()
    }

    #[test]
    fn overlay_lowers_that_fit_one_page_are_left_alone() {
        let t = tempfile::tempdir().unwrap();
        let lowers = fake_layers(t.path(), 10);
        let up = t.path().join("scratch/overlay-1-0/upper");
        let wk = t.path().join("scratch/overlay-1-0/work");
        let alias = t.path().join("alias");
        assert_eq!(
            alias_long_overlay_lowers(&lowers, &up, &wk, &alias).unwrap(),
            None
        );
        assert!(
            !alias.exists(),
            "no aliases are created when none are needed"
        );
    }

    #[test]
    fn long_overlay_lowers_are_aliased_and_resolve_to_the_layers() {
        let t = tempfile::tempdir().unwrap();
        // 46 layers is where the unfixed code failed on a real store.
        for n in [46usize, 60] {
            let lowers = fake_layers(&t.path().join(format!("s{n}")), n);
            let up = t.path().join("scratch/overlay-12345-6/upper");
            let wk = t.path().join("scratch/overlay-12345-6/work");
            let alias = t.path().join(format!("run/user/1000/pelagos/o12345-{n}"));
            let real_len = lowers
                .iter()
                .map(|p| p.as_os_str().len() + 1)
                .sum::<usize>();
            let joined = alias_long_overlay_lowers(&lowers, &up, &wk, &alias)
                .unwrap()
                .expect("aliases needed");
            let parts: Vec<&str> = joined.split(':').collect();
            assert_eq!(parts.len(), n);
            assert!(
                joined.len() < real_len,
                "aliases are shorter than the real paths"
            );
            assert!(
                joined.len() + up.as_os_str().len() + wk.as_os_str().len() + OVERLAY_OPTIONS_SLACK
                    <= OVERLAY_OPTIONS_MAX
            );
            // Order is preserved and each alias resolves to the right layer.
            for (i, part) in parts.iter().enumerate() {
                assert_eq!(std::fs::read_link(part).unwrap(), lowers[i], "layer {i}");
                assert!(std::path::Path::new(part).join(format!("f{i}")).exists());
            }
        }
    }

    #[test]
    fn aliases_leave_room_for_docker_depth_layers_as_root() {
        // Per-layer cost of an alias: "<runtime dir>/o<pid>-<n>/<index>:".
        // Root's runtime dir is /run/pelagos; Docker's image depth limit is 125.
        let per_layer = "/run/pelagos/o4194304-99/".len() + 3 + 1;
        let budget = OVERLAY_OPTIONS_MAX - OVERLAY_OPTIONS_SLACK - 2 * 80;
        assert!(
            budget / per_layer >= 125,
            "{} layers fit",
            budget / per_layer
        );
        // Rootless: /run/user/1000/pelagos is longer (about 95 layers fit), still far
        // above a typical image; past that the clear "too many layers" error applies.
        let per_layer = "/run/user/1000/pelagos/o4194304-99/".len() + 3 + 1;
        assert!(
            budget / per_layer >= 90,
            "{} layers fit",
            budget / per_layer
        );
    }

    #[test]
    fn overlay_with_too_many_layers_errors_instead_of_truncating() {
        let t = tempfile::tempdir().unwrap();
        let lowers = fake_layers(t.path(), 600);
        let up = t.path().join("u");
        let wk = t.path().join("w");
        let alias = t.path().join("a");
        let err = alias_long_overlay_lowers(&lowers, &up, &wk, &alias).unwrap_err();
        assert!(err.to_string().contains("too many layers"), "{err}");
        assert!(!alias.exists(), "a failed aliasing leaves nothing behind");
    }

    #[test]
    fn overlay_alias_dir_is_a_short_sibling_name_under_the_runtime_dir() {
        let merged = std::path::Path::new("/var/lib/pelagos/scratch/overlay-4242-7/merged");
        let d = overlay_alias_dir_for(merged);
        assert_eq!(d.file_name().unwrap(), "o4242-7");
        assert_eq!(d.parent().unwrap(), crate::paths::runtime_dir());
    }
}
