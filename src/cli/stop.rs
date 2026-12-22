//! `pelagos stop` — graceful shutdown with cgroup kill as the authoritative termination.
//!
//! Kill order (#459, #671):
//!   1. SIGTERM (or container-configured stop signal) — courtesy, allows graceful shutdown.
//!      Skipped when `--time 0` is passed (immediate kill path).
//!      The signal goes to the **container's init** (the process that is pid 1 in the
//!      container's own pid namespace), found below `state.pid` (#671). `state.pid` is
//!      the pelagos process that created that namespace, not the workload: signalling it
//!      ended the grace wait at once and the cgroup kill below then SIGKILLed the
//!      application without it ever seeing the signal. If no namespace init is found
//!      (e.g. a container sharing the host pid namespace) `state.pid` is used as before.
//!   2. Cgroup kill — unconditional after the grace period.  Kills the entire cgroup
//!      subtree: main pid, forked descendants, setsid'd processes, reparented orphans.
//!      Port release happens here: sockets are closed when the process exits (transitions
//!      to zombie), not when the zombie is reaped.
//!   3. Direct SIGKILL to the recorded PID — belt-and-suspenders for the rare case where
//!      cgroup_name is absent from state.json.
//!   4. Wait up to 5 s for `is_live_process` to return false.  Unlike `kill(pid, 0)`,
//!      `is_live_process` reads `/proc/{pid}/status` and returns false for zombies,
//!      so we do not spin against a process that has already released its ports.

use super::{check_liveness, read_state, write_state, ContainerStatus};

pub fn cmd_stop(name: &str, time: u64) -> Result<(), Box<dyn std::error::Error>> {
    let mut state = read_state(name).map_err(|_| format!("no container named '{}'", name))?;

    if state.status != ContainerStatus::Running {
        return Ok(());
    }

    // In detached mode there is a brief window where pid==0: the watcher has
    // written state.json but hasn't yet spawned the container process.  Poll
    // until the real PID appears so we send the stop signal to the right process.
    if state.pid == 0 && check_liveness(state.watcher_pid) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while state.pid == 0
            && state.status == ContainerStatus::Running
            && check_liveness(state.watcher_pid)
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(50));
            if let Ok(s) = read_state(name) {
                state = s;
            }
        }
    }

    let pid = state.pid;

    // Phase 1: Graceful shutdown via SIGTERM (or image-configured stop signal).
    // Skipped when time=0 (caller wants an immediate kill).
    //
    // Target the container's init, not `state.pid` (#671): see the module comment.
    let target = find_container_init(pid, state.cgroup_name.as_deref()).unwrap_or(pid);
    if time > 0 && target > 1 {
        let stop_sig = state
            .spawn_config
            .as_ref()
            .and_then(|sc| sc.stop_signal.as_deref())
            .map(parse_signal)
            .unwrap_or(libc::SIGTERM);
        unsafe { libc::kill(target, stop_sig) };

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(time);
        while is_live_process(target) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    // Phase 2: Cgroup kill — the authoritative termination (#459).
    // Kills the full cgroup subtree regardless of what the PID poll above found.
    // Done unconditionally: even if SIGTERM appeared to work, we want to catch
    // any descendants that outlived the main process.
    if let Some(ref cg) = state.cgroup_name {
        pelagos::cgroup::kill_cgroup(cg);
    }

    // Phase 3: Direct SIGKILL to the recorded PID.
    // Belt-and-suspenders for containers whose state.json has no cgroup_name
    // (older containers, non-cgroup builds, edge cases).
    if pid > 1 {
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }

    // Phase 4: Wait for confirmed death.
    // `is_live_process` checks /proc/{pid}/status and returns false for zombies,
    // so this loop exits as soon as the process has truly exited — not just when
    // the zombie entry is reaped.  5 s is ample; cgroup.kill is near-instantaneous.
    let kill_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while is_live_process(pid) && std::time::Instant::now() < kill_deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    // The detached watcher records the real exit status when it reaps the
    // container. Give it a moment, then take its record instead of overwriting it
    // with the stale copy read at the top of this function (#686): that overwrite
    // left `exit_code` unset after a force-kill, and the CRI turned "unset" into 0.
    if state.watcher_pid > 1 {
        let watcher_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while is_live_process(state.watcher_pid) && std::time::Instant::now() < watcher_deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    let fresh = read_state(name).unwrap_or(state);
    let final_state = finalize_stopped_state(fresh);
    write_state(&final_state)?;

    Ok(())
}

/// Exit code recorded for a container we killed ourselves and for which the
/// watcher left no status: 128 + SIGKILL, what containerd reports.
const FORCE_KILLED_EXIT_CODE: i32 = 137;

/// State to persist once `stop` has killed the container. A status the watcher
/// already recorded (real `exit_code`, `finished_at_ns`) is kept; only gaps are
/// filled, so a clean exit during the grace period is never rewritten (#686).
fn finalize_stopped_state(mut st: super::ContainerState) -> super::ContainerState {
    st.status = ContainerStatus::Exited;
    st.exit_code.get_or_insert(FORCE_KILLED_EXIT_CODE);
    st.finished_at_ns.get_or_insert_with(super::now_epoch_ns);
    st
}

/// Host pid of the container's init: the process that is pid 1 in its own pid
/// namespace (#671).
///
/// `state.pid` is the pelagos process that created that namespace; the workload's
/// init is its descendant, so the process tree below `state.pid` is searched first
/// (standalone containers have no `cgroup_name` in their state, so the cgroup cannot
/// be relied on). If nothing is found there, the container's cgroup subtree is
/// scanned (`cgroup_name` is relative to `/sys/fs/cgroup`). Returns `None` when no
/// namespace init exists (e.g. a shared host pid namespace) so the caller falls back
/// to `state.pid`.
fn find_container_init(state_pid: i32, cgroup_name: Option<&str>) -> Option<i32> {
    if state_pid > 1 {
        let children = proc_children_map();
        if let Some(pid) = shallowest_ns_init(state_pid, &children, &|p| {
            std::fs::read_to_string(format!("/proc/{}/status", p))
                .map(|s| parse_nspid(&s))
                .unwrap_or_default()
        }) {
            return Some(pid);
        }
    }
    let cg = cgroup_name?.trim_start_matches('/');
    if cg.is_empty() {
        return None; // never scan the root cgroup
    }
    let dir = std::path::Path::new("/sys/fs/cgroup").join(cg);
    let mut best: Option<(usize, i32)> = None;
    scan_cgroup_for_ns_init(&dir, 0, &mut best);
    best.map(|(_, pid)| pid)
}

/// ppid -> children for every process, from one pass over `/proc/*/stat`.
fn proc_children_map() -> std::collections::HashMap<i32, Vec<i32>> {
    let mut map: std::collections::HashMap<i32, Vec<i32>> = std::collections::HashMap::new();
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return map;
    };
    for e in rd.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else {
            continue;
        };
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{}/stat", pid)) {
            // "pid (comm) S ppid ..." — comm may contain spaces and parens, so split after the last ')'.
            if let Some(rest) = stat.rsplit_once(')').map(|(_, r)| r) {
                if let Some(ppid) = rest
                    .split_whitespace()
                    .nth(1)
                    .and_then(|t| t.parse::<i32>().ok())
                {
                    map.entry(ppid).or_default().push(pid);
                }
            }
        }
    }
    map
}

/// Breadth-first search below `root` (not including it) for the shallowest process
/// that is a pid-namespace init according to `nspid_of`. At most four levels deep.
fn shallowest_ns_init(
    root: i32,
    children: &std::collections::HashMap<i32, Vec<i32>>,
    nspid_of: &dyn Fn(i32) -> Vec<i32>,
) -> Option<i32> {
    let mut level = vec![root];
    for _ in 0..4 {
        let mut next = Vec::new();
        for p in &level {
            next.extend(children.get(p).into_iter().flatten().copied());
        }
        let mut found: Vec<i32> = next
            .iter()
            .copied()
            .filter(|&c| is_ns_init(&nspid_of(c)))
            .collect();
        if !found.is_empty() {
            found.sort_unstable();
            return found.first().copied();
        }
        if next.is_empty() {
            return None;
        }
        level = next;
    }
    None
}

fn scan_cgroup_for_ns_init(dir: &std::path::Path, depth: u32, best: &mut Option<(usize, i32)>) {
    if depth > 4 {
        return;
    }
    if let Ok(procs) = std::fs::read_to_string(dir.join("cgroup.procs")) {
        for pid in procs.lines().filter_map(|l| l.trim().parse::<i32>().ok()) {
            let Ok(status) = std::fs::read_to_string(format!("/proc/{}/status", pid)) else {
                continue;
            };
            let ns = parse_nspid(&status);
            if is_ns_init(&ns) && best.map_or(true, |(len, _)| ns.len() < len) {
                *best = Some((ns.len(), pid));
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                scan_cgroup_for_ns_init(&e.path(), depth + 1, best);
            }
        }
    }
}

/// The `NSpid:` line of `/proc/<pid>/status` as numbers (outermost namespace first).
fn parse_nspid(status: &str) -> Vec<i32> {
    status
        .lines()
        .find(|l| l.starts_with("NSpid:"))
        .map(|l| {
            l.split_whitespace()
                .skip(1)
                .filter_map(|t| t.parse::<i32>().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// True when `ns` (an `NSpid` list) describes a pid-namespace init: seen from at
/// least two namespaces and pid 1 in the innermost.
fn is_ns_init(ns: &[i32]) -> bool {
    ns.len() >= 2 && ns.last() == Some(&1)
}

/// True only if the process exists AND is not a zombie.
///
/// Reads `/proc/{pid}/status` and checks the `State:` field.  Returns false
/// for zombies ('Z') and for any process whose /proc entry has disappeared.
/// This avoids the false-positive from `kill(pid, 0)`, which returns 0 for
/// zombies (they have not yet been reaped but have already released all their
/// resources including sockets and port bindings).
fn is_live_process(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    match std::fs::read_to_string(format!("/proc/{}/status", pid)) {
        Err(_) => false,
        Ok(s) => s
            .lines()
            .find(|l| l.starts_with("State:"))
            .and_then(|l| l.split_whitespace().nth(1))
            .map(|c| !c.starts_with('Z'))
            .unwrap_or(false),
    }
}

/// Parse a signal name ("SIGTERM", "TERM", "15") into a libc signal number.
/// Unknown signals fall back to SIGTERM.
fn parse_signal(s: &str) -> libc::c_int {
    let upper = s.trim().to_uppercase();
    let name = upper.strip_prefix("SIG").unwrap_or(&upper);
    match name {
        "HUP" => libc::SIGHUP,
        "INT" => libc::SIGINT,
        "QUIT" => libc::SIGQUIT,
        "ILL" => libc::SIGILL,
        "TRAP" => libc::SIGTRAP,
        "ABRT" | "IOT" => libc::SIGABRT,
        "BUS" => libc::SIGBUS,
        "FPE" => libc::SIGFPE,
        "KILL" => libc::SIGKILL,
        "USR1" => libc::SIGUSR1,
        "SEGV" => libc::SIGSEGV,
        "USR2" => libc::SIGUSR2,
        "PIPE" => libc::SIGPIPE,
        "ALRM" => libc::SIGALRM,
        "TERM" => libc::SIGTERM,
        "CHLD" => libc::SIGCHLD,
        "CONT" => libc::SIGCONT,
        "STOP" => libc::SIGSTOP,
        "TSTP" => libc::SIGTSTP,
        "TTIN" => libc::SIGTTIN,
        "TTOU" => libc::SIGTTOU,
        "URG" => libc::SIGURG,
        "XCPU" => libc::SIGXCPU,
        "XFSZ" => libc::SIGXFSZ,
        "WINCH" => libc::SIGWINCH,
        _ => s.parse::<libc::c_int>().unwrap_or(libc::SIGTERM),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn running_state() -> crate::cli::ContainerState {
        crate::cli::ContainerState {
            name: "c".into(),
            rootfs: "r".into(),
            status: ContainerStatus::Running,
            pid: 10,
            watcher_pid: 9,
            started_at: "2026-01-01T00:00:00Z".into(),
            exit_code: None,
            oom_killed: false,
            finished_at_ns: None,
            command: vec![],
            stdout_log: None,
            stderr_log: None,
            bridge_ip: None,
            network_ips: Default::default(),
            health: None,
            health_config: None,
            spawn_config: None,
            labels: Default::default(),
            mnt_ns_inode: None,
            upper_dir: None,
            network_ns_name: None,
            cgroup_name: None,
        }
    }

    /// #686: a force-killed container with no recorded status gets 137, not "unset"
    /// (which the CRI used to report as exit 0), and a finish time.
    #[test]
    fn force_killed_container_without_a_record_gets_137() {
        let st = finalize_stopped_state(running_state());
        assert_eq!(st.status, ContainerStatus::Exited);
        assert_eq!(st.exit_code, Some(137));
        assert!(st.finished_at_ns.is_some());
    }

    /// #686: what the watcher recorded wins: a clean exit during the grace period
    /// keeps its code and time.
    #[test]
    fn recorded_exit_status_is_never_overwritten() {
        let mut st = running_state();
        st.exit_code = Some(3);
        st.finished_at_ns = Some(123);
        let st = finalize_stopped_state(st);
        assert_eq!(st.exit_code, Some(3));
        assert_eq!(st.finished_at_ns, Some(123));
    }

    #[test]
    fn nspid_of_a_namespace_init_is_detected() {
        let st = "Name:\tsh\nNSpid:\t18053\t1\nThreads:\t1\n";
        assert_eq!(parse_nspid(st), vec![18053, 1]);
        assert!(is_ns_init(&parse_nspid(st)));
    }

    #[test]
    fn host_namespace_process_is_not_a_namespace_init() {
        // A process in the host pid namespace has a single NSpid entry, even for pid 1.
        assert!(!is_ns_init(&parse_nspid("NSpid:\t1\n")));
        assert!(!is_ns_init(&parse_nspid("NSpid:\t4242\n")));
    }

    #[test]
    fn a_child_inside_the_namespace_is_not_its_init() {
        // pid 73 in the container, 18073 on the host: seen twice, but not pid 1 inside.
        assert!(!is_ns_init(&parse_nspid("NSpid:\t18073\t73\n")));
    }

    #[test]
    fn nested_init_has_more_entries_than_the_container_init() {
        let outer = parse_nspid("NSpid:\t18053\t1\n");
        let nested = parse_nspid("NSpid:\t19000\t80\t1\n");
        assert!(is_ns_init(&outer) && is_ns_init(&nested));
        assert!(
            outer.len() < nested.len(),
            "the shallowest init is the container's"
        );
    }

    #[test]
    fn missing_or_garbled_nspid_is_not_an_init() {
        assert!(!is_ns_init(&parse_nspid("Name:\tsh\n")));
        assert!(!is_ns_init(&parse_nspid("NSpid:\n")));
    }

    fn tree(edges: &[(i32, i32)]) -> std::collections::HashMap<i32, Vec<i32>> {
        let mut m: std::collections::HashMap<i32, Vec<i32>> = std::collections::HashMap::new();
        for (p, c) in edges {
            m.entry(*p).or_default().push(*c);
        }
        m
    }

    #[test]
    fn init_is_the_namespace_init_below_state_pid() {
        // 100 = state.pid (pelagos run), 101 = workload init [101,1], 102 = its child [102,7]
        let t = tree(&[(100, 101), (101, 102)]);
        let nspid = |p: i32| match p {
            101 => vec![101, 1],
            102 => vec![102, 7],
            _ => vec![p],
        };
        assert_eq!(shallowest_ns_init(100, &t, &nspid), Some(101));
    }

    #[test]
    fn no_namespace_init_below_state_pid_means_fall_back() {
        // shared host pid namespace: every descendant has a single NSpid entry
        let t = tree(&[(100, 101), (101, 102)]);
        assert_eq!(shallowest_ns_init(100, &t, &|p| vec![p]), None);
    }

    #[test]
    fn shallowest_init_wins_over_a_nested_one() {
        let t = tree(&[(100, 101), (101, 102)]);
        let nspid = |p: i32| match p {
            101 => vec![101, 1],
            102 => vec![102, 5, 1],
            _ => vec![p],
        };
        assert_eq!(shallowest_ns_init(100, &t, &nspid), Some(101));
    }
}
