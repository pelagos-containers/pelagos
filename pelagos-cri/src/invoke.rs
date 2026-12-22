//! Async subprocess helpers for invoking the pelagos CLI.

use tokio::process::Command;

pub struct CmdOutput {
    pub stdout: String,
    pub stderr: String,
    pub success: bool,
}

pub async fn run_pelagos(bin: &str, args: &[&str]) -> std::io::Result<CmdOutput> {
    let out = Command::new(bin).args(args).output().await?;
    Ok(CmdOutput {
        stdout: String::from_utf8_lossy(&out.stdout).trim().to_string(),
        stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        success: out.status.success(),
    })
}

/// Run a pelagos command and return stdout on success, Err on non-zero exit.
#[allow(dead_code)]
pub async fn run_pelagos_capture(bin: &str, args: &[&str]) -> std::io::Result<String> {
    let out = Command::new(bin).args(args).output().await?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(std::io::Error::other(msg))
    }
}

/// Bound for one external call in the stop path (`systemctl`, CNI plugin,
/// `pelagos stop` beyond its own grace). `PELAGOS_CRI_CALL_TIMEOUT_SECS`
/// overrides `default_secs` (#673).
pub fn call_timeout(default_secs: u64) -> std::time::Duration {
    let secs = std::env::var("PELAGOS_CRI_CALL_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(default_secs);
    std::time::Duration::from_secs(secs)
}

/// Run a command to completion, killing it and returning `None` if it exceeds
/// `limit`. Logs a warning naming `what` when the limit fires.
pub async fn output_bounded(
    mut cmd: Command,
    limit: std::time::Duration,
    what: &str,
) -> Option<std::io::Result<std::process::Output>> {
    cmd.kill_on_drop(true);
    match tokio::time::timeout(limit, cmd.output()).await {
        Ok(r) => Some(r),
        Err(_) => {
            log::warn!(
                "{} did not finish within {}s; killed it",
                what,
                limit.as_secs()
            );
            None
        }
    }
}

/// Record the duration of one StopPodSandbox/StopContainer step (#673).
pub fn record_step(step: &'static str, started: std::time::Instant) {
    metrics::histogram!("pelagos_cri_stop_step_duration_seconds", "step" => step)
        .record(started.elapsed().as_secs_f64());
}

/// Like [`run_pelagos`] but bounded: `pelagos stop` gets its grace plus slack.
pub async fn run_pelagos_bounded(
    bin: &str,
    args: &[&str],
    limit: std::time::Duration,
) -> std::io::Result<CmdOutput> {
    let mut cmd = Command::new(bin);
    cmd.args(args);
    match output_bounded(cmd, limit, &format!("pelagos {}", args.join(" "))).await {
        Some(Ok(out)) => Ok(CmdOutput {
            stdout: String::from_utf8_lossy(&out.stdout).trim().to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            success: out.status.success(),
        }),
        Some(Err(e)) => Err(e),
        None => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "timed out",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn call_timeout_uses_default_without_env() {
        // Not set in the test environment; env override is read per call.
        if std::env::var("PELAGOS_CRI_CALL_TIMEOUT_SECS").is_err() {
            assert_eq!(call_timeout(30).as_secs(), 30);
        }
    }

    #[tokio::test]
    async fn bounded_command_is_killed_at_limit() {
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let t = std::time::Instant::now();
        let r = output_bounded(cmd, std::time::Duration::from_millis(200), "sleep").await;
        assert!(r.is_none());
        assert!(t.elapsed().as_secs() < 5);
    }

    #[tokio::test]
    async fn bounded_command_returns_output_within_limit() {
        let mut cmd = Command::new("echo");
        cmd.arg("hi");
        let r = output_bounded(cmd, std::time::Duration::from_secs(5), "echo").await;
        let out = r.unwrap().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hi");
    }
}
