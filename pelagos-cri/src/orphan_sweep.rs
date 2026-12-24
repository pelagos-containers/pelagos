//! Opt-in sweep of orphan sandbox pause units (#692).
//!
//! Earlier versions reaped a sandbox record without releasing its pause unit,
//! network namespace and CNI endpoint. This finds `pelagos-sbx-<id>.service`
//! units that no sandbox record owns and that have been active for at least
//! `min_age`, and releases them in `StopPodSandbox` order. Off unless
//! `--orphan-sweep-min-age-mins` is set; `--orphan-sweep-dry-run` only logs.

use std::collections::HashSet;
use std::time::Duration;

const UNIT_PREFIX: &str = "pelagos-sbx-";
const UNIT_SUFFIX: &str = ".service";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Orphan {
    pub id: String,
    pub unit: String,
    pub age: Duration,
}

/// Sandbox ids of the `pelagos-sbx-<id>.service` units in `systemctl list-units
/// --plain --no-legend` output. The id is the sanitized form used in the unit
/// name, which for generated (hex) ids is the id itself.
pub fn parse_sbx_units(list_output: &str) -> Vec<(String, String)> {
    list_output
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .filter_map(|u| {
            let id = u.strip_prefix(UNIT_PREFIX)?.strip_suffix(UNIT_SUFFIX)?;
            (!id.is_empty()).then(|| (u.to_string(), id.to_string()))
        })
        .collect()
}

/// Age of a unit from systemd's `ActiveEnterTimestampMonotonic` (microseconds
/// since boot) and the current uptime. `None` when the unit never entered
/// active (value 0) or the clock reads are inconsistent.
pub fn unit_age(active_enter_us: u64, uptime_us: u64) -> Option<Duration> {
    if active_enter_us == 0 || active_enter_us > uptime_us {
        return None;
    }
    Some(Duration::from_micros(uptime_us - active_enter_us))
}

/// Units with no owning sandbox record that are at least `min_age` old.
/// `known_units` are the unit names the live sandbox records own.
pub fn select_orphans(
    units: &[(String, String, Option<Duration>)],
    known_units: &HashSet<String>,
    min_age: Duration,
) -> Vec<Orphan> {
    units
        .iter()
        .filter(|(unit, _, _)| !known_units.contains(unit))
        .filter_map(|(unit, id, age)| {
            let age = (*age)?;
            (age >= min_age).then(|| Orphan {
                id: id.clone(),
                unit: unit.clone(),
                age,
            })
        })
        .collect()
}

fn uptime_us() -> Option<u64> {
    let s = std::fs::read_to_string("/proc/uptime").ok()?;
    let secs: f64 = s.split_whitespace().next()?.parse().ok()?;
    Some((secs * 1_000_000.0) as u64)
}

async fn active_enter_us(unit: &str) -> u64 {
    let mut cmd = tokio::process::Command::new("systemctl");
    cmd.args([
        "show",
        "-p",
        "ActiveEnterTimestampMonotonic",
        "--value",
        unit,
    ]);
    match crate::invoke::output_bounded(
        cmd,
        crate::invoke::call_timeout(30),
        "systemctl show ActiveEnterTimestampMonotonic",
    )
    .await
    {
        Some(Ok(out)) => String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse()
            .unwrap_or(0),
        _ => 0,
    }
}

/// Active orphan-candidate units on this host with their ages.
async fn list_units() -> Vec<(String, String, Option<Duration>)> {
    let mut cmd = tokio::process::Command::new("systemctl");
    cmd.args([
        "list-units",
        "--plain",
        "--no-legend",
        "--state=active",
        "--type=service",
        "pelagos-sbx-*.service",
    ]);
    let Some(Ok(out)) = crate::invoke::output_bounded(
        cmd,
        crate::invoke::call_timeout(30),
        "systemctl list-units pelagos-sbx",
    )
    .await
    else {
        return vec![];
    };
    let up = uptime_us().unwrap_or(0);
    let mut v = vec![];
    for (unit, id) in parse_sbx_units(&String::from_utf8_lossy(&out.stdout)) {
        let age = unit_age(active_enter_us(&unit).await, up);
        v.push((unit, id, age));
    }
    v
}

/// One sweep pass. Returns the orphans found (released unless `dry_run`).
pub async fn sweep(
    state: &crate::state::AppState,
    min_age: Duration,
    dry_run: bool,
    already_logged: &mut HashSet<String>,
) -> Vec<Orphan> {
    if !crate::scope::systemd_available() {
        return vec![];
    }
    let units = list_units().await;
    // Snapshot the owned unit names AFTER listing: a sandbox created while we
    // were listing is then known, and its unit is also younger than `min_age`.
    let known: HashSet<String> = {
        let st = state.inner.lock().await;
        st.sandboxes
            .keys()
            .map(|id| crate::scope::sandbox_unit(id))
            .collect()
    };
    let orphans = select_orphans(&units, &known, min_age);
    for o in &orphans {
        let netns = crate::podnet::orphan_netns_name(&o.id);
        let netns_present = std::path::Path::new(&format!("/run/netns/{netns}")).exists();
        if dry_run {
            if already_logged.insert(o.id.clone()) {
                log::info!(
                    "orphan sweep (dry-run): would release unit {} (active {}s) netns {} {}",
                    o.unit,
                    o.age.as_secs(),
                    netns,
                    if netns_present { "present" } else { "absent" }
                );
            }
            continue;
        }
        log::warn!(
            "orphan sweep: releasing unit {} (active {}s, no sandbox record), netns {} {}",
            o.unit,
            o.age.as_secs(),
            netns,
            if netns_present { "present" } else { "absent" }
        );
        crate::podnet::release_orphan(&o.id, netns_present).await;
    }
    orphans
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_pelagos_sbx_service_units() {
        let out = "pelagos-sbx-abc123.service loaded active running [systemd-run] x\n\
                   pelagos-ctr-pcri-x.scope loaded active running y\n\
                   pelagos-sbx-.service loaded active running z\n\
                   k3s.service loaded active running k\n";
        assert_eq!(
            parse_sbx_units(out),
            vec![(
                "pelagos-sbx-abc123.service".to_string(),
                "abc123".to_string()
            )]
        );
    }

    #[test]
    fn age_is_none_for_never_active_or_inconsistent_clocks() {
        assert_eq!(unit_age(0, 10_000_000), None);
        assert_eq!(unit_age(20_000_000, 10_000_000), None);
        assert_eq!(
            unit_age(4_000_000, 10_000_000),
            Some(Duration::from_secs(6))
        );
    }

    #[test]
    fn selects_only_old_unowned_units() {
        let h = |s: u64| Some(Duration::from_secs(s));
        let units = vec![
            ("pelagos-sbx-live.service".into(), "live".into(), h(99_999)),
            ("pelagos-sbx-old.service".into(), "old".into(), h(7_200)),
            ("pelagos-sbx-new.service".into(), "new".into(), h(30)),
            ("pelagos-sbx-noage.service".into(), "noage".into(), None),
        ];
        let known: HashSet<String> = ["pelagos-sbx-live.service".to_string()].into();
        let got = select_orphans(&units, &known, Duration::from_secs(1_800));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, "old");
    }
}
