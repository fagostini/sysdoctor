//! Backups, journal error digest, hardware (throttling, memory pressure, firmware).
use crate::config;
use crate::finding::{run, run_any, Finding, Severity};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Parse any date `date -d` understands into a Unix timestamp.
pub fn epoch(s: &str) -> Option<u64> {
    run("date", &["-d", s.trim(), "+%s"])?.trim().parse().ok()
}

fn mtime(p: &Path) -> Option<u64> {
    fs::metadata(p).ok()?.modified().ok()?.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs())
}

/// Where a filesystem with this UUID is mounted, if it is.
pub fn mount_of_uuid(uuid: &str) -> Option<PathBuf> {
    let dev = fs::canonicalize(format!("/dev/disk/by-uuid/{uuid}")).ok()?;
    let mounts = fs::read_to_string("/proc/self/mounts").ok()?;
    mounts.lines().find_map(|l| {
        let mut f = l.split_whitespace();
        let d = f.next()?;
        let mp = f.next()?;
        (fs::canonicalize(d).ok()? == dev).then(|| PathBuf::from(mp.replace("\\040", " ")))
    })
}

/// Note prefix for a tool sysdoctor can't read unattended by design (no stored password):
/// reported as skipped, not as a missing backup.
const SKIP: &str = "skipped: ";

/// (tool, newest backup timestamp, note) for each backup tool found.
fn backups() -> Vec<(&'static str, Option<u64>, String)> {
    let mut out = vec![];
    // Timeshift: snapshot dirs on the configured device (rsync or btrfs mode).
    if let Ok(cfg) = fs::read_to_string("/etc/timeshift/timeshift.json") {
        let v: serde_json::Value = serde_json::from_str(&cfg).unwrap_or_default();
        let uuid = v["backup_device_uuid"].as_str().unwrap_or("");
        let btrfs = v["btrfs_mode"].as_str() == Some("true");
        match (!uuid.is_empty()).then(|| mount_of_uuid(uuid)).flatten() {
            Some(mp) => {
                let dir = mp.join(if btrfs { "timeshift-btrfs/snapshots" } else { "timeshift/snapshots" });
                let newest = fs::read_dir(&dir).into_iter().flatten().flatten().filter_map(|e| mtime(&e.path())).max();
                let root_dev = fs::metadata("/").ok().map(|m| std::os::unix::fs::MetadataExt::dev(&m));
                let same_disk = fs::metadata(&mp).ok().map(|m| std::os::unix::fs::MetadataExt::dev(&m)) == root_dev;
                let note = if same_disk { "snapshots are on the system disk: they won't survive a disk failure".into() } else { String::new() };
                out.push(("Timeshift", newest, note));
            }
            // Device not mounted (normal for rsync mode): fall back to Timeshift's own run logs.
            None if !uuid.is_empty() => out.push(("Timeshift", timeshift_last_log(), "backup device not mounted; using last Timeshift run log".into())),
            None => {}
        }
    }
    // Kopia (CLI or the KopiaUI bundle): newest snapshot end time across all sources.
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let kcfg = home.join(".config/kopia/repository.config");
    if kcfg.exists() {
        let bin = ["kopia", "/opt/KopiaUI/resources/server/kopia"]
            .into_iter()
            .find(|b| run(b, &["--version"]).is_some());
        // timeout: a remote repository on a slow or absent network must not stall the check
        let res = bin.and_then(|b| {
            std::process::Command::new("timeout")
                .args(["30", b, "snapshot", "list", "--all", "--json", "--config-file", &kcfg.to_string_lossy()])
                .output()
                .ok()
        });
        // kopia's own reason ("host is down", "invalid password") beats a guess
        let why = res.as_ref().and_then(|o| String::from_utf8_lossy(&o.stderr).lines().rev().find(|l| !l.trim().is_empty()).map(|l| l.trim().to_string()));
        let list = res.filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
        match list {
            Some(j) => {
                let v: serde_json::Value = serde_json::from_str(&j).unwrap_or_default();
                let newest = v.as_array().into_iter().flatten().filter_map(|s| s["endTime"].as_str()).max().and_then(epoch);
                out.push(("Kopia", newest, String::new()));
            }
            // kopia keeps the password next to its config unless told not to (or it's in a keyring)
            None if !home.join(".config/kopia/repository.config.kopia-password").exists() => out.push((
                "Kopia",
                None,
                format!("{SKIP}password not stored, so snapshots can't be listed unattended. Reconnect without --persist-credentials=false, or `sysdoctor ignore \"kopia\"`"),
            )),
            None => out.push(("Kopia", None, format!("repository not reachable: {}", why.unwrap_or_else(|| "no output".into())))),
        }
    }
    out.extend(restic());
    out.extend(borg(&home));
    out.extend(snapper());
    // Déjà Dup records its last run in gsettings.
    if let Some(s) = run("gsettings", &["get", "org.gnome.DejaDup", "last-backup"]) {
        let s = s.trim().trim_matches('\'');
        if !s.is_empty() {
            out.push(("Déjà Dup", epoch(s), String::new()));
        }
    }
    out
}

/// Largest string value under `key` anywhere in a JSON tree (restic "time", borg "time", snapper "date").
/// ponytail: string max assumes one UTC offset across snapshots; parse each if mixed offsets ever matter.
pub fn newest(v: &serde_json::Value, key: &str) -> Option<String> {
    use serde_json::Value;
    match v {
        Value::Array(a) => a.iter().filter_map(|x| newest(x, key)).max(),
        Value::Object(o) => {
            let own = o.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from);
            o.values().filter_map(|x| newest(x, key)).chain(own).max()
        }
        _ => None,
    }
}

/// Newest mtime of the entries directly in `dir`.
fn newest_mtime(dir: &Path) -> Option<u64> {
    fs::read_dir(dir).ok()?.flatten().filter_map(|e| mtime(&e.path())).max()
}

/// Local repo path from a restic/borg repository string, if it is local.
fn local_repo(repo: &str) -> Option<PathBuf> {
    let p = repo.strip_prefix("local:").or_else(|| repo.strip_prefix("file://")).unwrap_or(repo);
    p.starts_with('/').then(|| PathBuf::from(p))
}

/// restic via $RESTIC_REPOSITORY(_FILE) or restic_repo in config. Local repos: newest file in snapshots/ (no password needed).
fn restic() -> Option<(&'static str, Option<u64>, String)> {
    let repo = std::env::var("RESTIC_REPOSITORY")
        .ok()
        .or_else(|| config::get().restic_repo.clone())
        .or_else(|| fs::read_to_string(std::env::var_os("RESTIC_REPOSITORY_FILE")?).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())?;
    if let Some(dir) = local_repo(&repo) {
        return Some(("restic", newest_mtime(&dir.join("snapshots")), String::new()));
    }
    let has_pw = ["RESTIC_PASSWORD", "RESTIC_PASSWORD_FILE", "RESTIC_PASSWORD_COMMAND"].iter().any(|k| std::env::var_os(k).is_some());
    if !has_pw {
        return Some(("restic", None, format!("{SKIP}remote repository needs RESTIC_PASSWORD_FILE or RESTIC_PASSWORD_COMMAND in the environment")));
    }
    Some(match run("timeout", &["30", "restic", "-r", &repo, "snapshots", "--json", "--no-lock"]) {
        Some(j) => ("restic", newest(&serde_json::from_str(&j).unwrap_or_default(), "time").and_then(|t| epoch(&t)), String::new()),
        None => ("restic", None, "repository not reachable (offline?)".into()),
    })
}

/// borg via borgmatic config or $BORG_REPO. Local repos: borg rewrites index.* on every commit.
fn borg(home: &Path) -> Option<(&'static str, Option<u64>, String)> {
    let borgmatic = [home.join(".config/borgmatic/config.yaml"), PathBuf::from("/etc/borgmatic/config.yaml")].into_iter().any(|p| p.exists());
    if borgmatic {
        let j = run("timeout", &["60", "borgmatic", "list", "--last", "1", "--json"]);
        let t = j.and_then(|j| newest(&serde_json::from_str(&j).ok()?, "time")).and_then(|t| epoch(&t));
        let note = if t.is_none() { "borgmatic list failed (repository offline, or config needs root)" } else { "" };
        return Some(("borgmatic", t, note.into()));
    }
    let repo = std::env::var("BORG_REPO").ok().or_else(|| config::get().borg_repo.clone()).filter(|s| !s.is_empty())?;
    if let Some(dir) = local_repo(&repo) {
        let t = fs::read_dir(&dir).ok().map(|d| d.flatten().filter(|e| e.file_name().to_string_lossy().starts_with("index.")).filter_map(|e| mtime(&e.path())).max());
        return Some(("borg", t.flatten(), String::new()));
    }
    let j = run("timeout", &["30", "borg", "list", "--last", "1", "--json", &repo]);
    Some(match j.and_then(|j| newest(&serde_json::from_str(&j).ok()?, "time")).and_then(|t| epoch(&t)) {
        Some(t) => ("borg", Some(t), String::new()),
        None => ("borg", None, "repository not reachable (offline, or no passphrase in the environment)".into()),
    })
}

/// snapper: newest snapshot across configs. These live on the same filesystem.
fn snapper() -> Vec<(&'static str, Option<u64>, String)> {
    let configs: Vec<String> = fs::read_dir("/etc/snapper/configs").into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    configs
        .into_iter()
        .map(|c| match run("snapper", &["--jsonout", "-c", &c, "list"]) {
            Some(j) => {
                let t = newest(&serde_json::from_str(&j).unwrap_or_default(), "date").and_then(|t| epoch(&t));
                ("snapper", t, format!("config {c}; snapshots are on the same disk: they won't survive a disk failure"))
            }
            None => ("snapper", None, format!("can't list config {c}: add your user to ALLOW_USERS in /etc/snapper/configs/{c}")),
        })
        .collect()
}

/// Newest /var/log/timeshift/YYYY-MM-DD_HH-MM-SS_backup.log, as a timestamp.
fn timeshift_last_log() -> Option<u64> {
    let newest = fs::read_dir("/var/log/timeshift")
        .ok()?
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_suffix("_backup.log").map(String::from))
        .max()?;
    let (d, t) = newest.split_once('_')?;
    epoch(&format!("{d} {}", t.replace('-', ":")))
}

pub fn backup() -> Vec<Finding> {
    let max = config::get().backup_max_days;
    let found = backups();
    if found.is_empty() {
        return vec![Finding::new("backup", Severity::Warn, "No backups detected")
            .detail("Checked Timeshift, Kopia, restic ($RESTIC_REPOSITORY or restic_repo in config.toml), borg ($BORG_REPO, borg_repo or borgmatic), snapper and Déjà Dup. Something else? Add a checks.d plugin, then `sysdoctor ignore \"no backups\"`.")];
    }
    found
        .into_iter()
        .map(|(tool, ts, note)| match ts {
            Some(t) => {
                let days = now().saturating_sub(t) as f64 / 86400.0;
                let f = if days > max as f64 {
                    Finding::new("backup", Severity::Warn, format!("{tool}: last backup {days:.0} days ago"))
                } else {
                    Finding::ok("backup", format!("{tool}: last backup {days:.1} days ago"))
                };
                f.detail(note)
            }
            None => match note.strip_prefix(SKIP) {
                Some(why) => Finding::skipped("backup", format!("{tool}: {why}")),
                None => Finding::new("backup", Severity::Warn, format!("{tool}: no snapshot found")).detail(note),
            },
        })
        .collect()
}

// ---- journal digest ----

/// Collapse variable parts so repeats of the same error group together.
fn normalize(msg: &str) -> String {
    msg.split_whitespace()
        .map(|t| if t.chars().any(|c| c.is_ascii_digit()) { "#" } else { t })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Error-priority journal entries for a boot (optionally only after a unix time), grouped: pattern -> count.
fn error_patterns(boot: &str, since: Option<u64>) -> Option<HashMap<String, usize>> {
    let since = since.map(|t| format!("--since=@{t}"));
    let mut args = vec!["-b", boot, "-p", "err", "-n", "5000", "--no-pager", "-o", "json", "--output-fields=MESSAGE,SYSLOG_IDENTIFIER"];
    args.extend(since.as_deref());
    let out = run("journalctl", &args)?;
    let mut m = HashMap::new();
    for l in out.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(l) else { continue };
        let Some(msg) = v["MESSAGE"].as_str() else { continue }; // binary messages come as arrays
        let ident = v["SYSLOG_IDENTIFIER"].as_str().unwrap_or("?");
        *m.entry(format!("{ident}: {}", normalize(msg))).or_insert(0) += 1;
    }
    Some(m)
}

pub fn journal_digest() -> Vec<Finding> {
    // "Hide until it happens again": only errors logged after that count (a dismissal before this boot changes nothing)
    let since = config::journal_dismissed_at();
    let Some(mut cur) = error_patterns("0", since) else { return vec![Finding::skipped("journal-digest", "journalctl unavailable")] };
    // "journal:<text>" in the ignore list mutes one noisy error pattern, not the whole check
    let muted: Vec<String> = config::ignores().iter().filter_map(|p| p.strip_prefix("journal:").map(|t| t.trim().to_string())).collect();
    cur.retain(|k, _| !muted.iter().any(|m| k.to_lowercase().contains(m.as_str())));
    if cur.is_empty() {
        return vec![Finding::ok("journal-digest", if since.is_some() { "No new errors logged since they were hidden" } else { "No errors logged this boot" })];
    }
    let prev: Option<HashSet<String>> = error_patterns("-1", None).map(|m| m.into_keys().collect());
    let is_new = |k: &String| prev.as_ref().is_some_and(|p| !p.contains(k));
    let new = cur.keys().filter(|k| is_new(k)).count();
    let mut top: Vec<(&String, &usize)> = cur.iter().collect();
    // new patterns first, then by count
    top.sort_by_key(|(k, n)| (!is_new(k), std::cmp::Reverse(**n)));
    let detail = top
        .iter()
        .take(6)
        .map(|(k, n)| {
            let tag = if is_new(k) { "  (new)" } else { "" };
            let k: String = k.chars().take(110).collect();
            format!("{n:>5}x  {k}{tag}")
        })
        .collect::<Vec<_>>()
        .join("\n");
    let title = match &prev {
        Some(_) => format!("{} error patterns this boot, {new} new since last boot", cur.len()),
        None => format!("{} error patterns this boot", cur.len()),
    };
    let sev = if new > 0 { Severity::Warn } else { Severity::Ok };
    let detail = format!("{detail}\nMute one pattern: sysdoctor ignore \"journal:<part of the message>\"");
    vec![Finding::new("journal-digest", sev, title).detail(detail).cmd("journalctl -b -p err")]
}

// ---- hardware ----

/// Share of time (%) the CPUs spent thermally throttled since boot: summed per-CPU throttle
/// time over (CPUs x uptime). Event counts aren't comparable: some laptops log millions of
/// sub-millisecond events under normal load.
fn throttle_share(total_ms: u64, cpus: u64, uptime_s: f64) -> f64 {
    if cpus == 0 || uptime_s <= 0.0 { 0.0 } else { total_ms as f64 / 1000.0 / (cpus as f64 * uptime_s) * 100.0 }
}

/// Needs core_throttle_total_time_ms (Linux 5.18+); silent on older kernels.
pub fn throttling() -> Vec<Finding> {
    let times: Vec<u64> = fs::read_dir("/sys/devices/system/cpu")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| fs::read_to_string(e.path().join("thermal_throttle/core_throttle_total_time_ms")).ok())
        .filter_map(|s| s.trim().parse().ok())
        .collect();
    let uptime: f64 = fs::read_to_string("/proc/uptime").ok().and_then(|s| s.split_whitespace().next()?.parse().ok()).unwrap_or(0.0);
    let share = throttle_share(times.iter().sum(), times.len() as u64, uptime);
    // ponytail: averaged since boot, so a hot hour after days idle barely shows; a rolling window would need state
    if share >= 5.0 {
        vec![Finding::new("throttle", Severity::Warn, format!("CPU thermally throttled {share:.0}% of the time since boot"))
            .detail("The CPU slows itself down to cool off. Check fans, dust, and thermal paste. `sensors` shows temperatures.")]
    } else {
        vec![]
    }
}

/// (some avg300, full avg300) from a /proc/pressure/memory text.
fn psi(text: &str) -> Option<(f64, f64)> {
    let get = |kind: &str| -> Option<f64> {
        let line = text.lines().find(|l| l.starts_with(kind))?;
        line.split_whitespace().find_map(|t| t.strip_prefix("avg300="))?.parse().ok()
    };
    Some((get("some")?, get("full")?))
}

pub fn memory_pressure() -> Vec<Finding> {
    let Some((some, full)) = fs::read_to_string("/proc/pressure/memory").ok().as_deref().and_then(psi) else { return vec![] };
    if full >= 5.0 || some >= 20.0 {
        vec![Finding::new("memory-pressure", Severity::Warn, format!("Memory pressure high: tasks stalled {some:.0}% of the last 5 min"))
            .detail("Not enough RAM for the workload. Close apps, add swap/zram, or add RAM.")
            .cmd("ps -eo pid,rss,comm --sort=-rss | head")]
    } else {
        vec![Finding::ok("memory-pressure", "Memory pressure low")]
    }
}

/// Firmware files that failed to load for a device that never loaded any firmware. Drivers like
/// iwlwifi try several versions newest first, so a failure followed by success is normal.
fn missing_firmware(log: &str) -> Vec<&str> {
    const MARK: &str = "Direct firmware load for ";
    let device = |l: &'_ str| l.split(MARK).next().unwrap_or("").trim().to_string();
    let loaded: std::collections::HashSet<String> = log
        .lines()
        .filter(|l| !l.contains(MARK) && !l.contains("failed") && !l.to_lowercase().contains("error"))
        .map(|l| l.split(": ").take(2).collect::<Vec<_>>().join(": "))
        .collect();
    let mut missing: Vec<&str> = log
        .lines()
        .filter(|l| {
            let d = device(l);
            d.is_empty() || !loaded.iter().any(|ok| ok.starts_with(d.trim_end_matches(':')))
        })
        .filter_map(|l| l.split(MARK).nth(1)?.split(" failed").next())
        .collect();
    missing.sort();
    missing.dedup();
    missing
}

/// kB value of a /proc/meminfo field.
pub fn meminfo(key: &str) -> Option<u64> {
    let text = fs::read_to_string("/proc/meminfo").ok()?;
    text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix(':')?.split_whitespace().next()?.parse().ok())
}

pub fn swap() -> Vec<Finding> {
    let (Some(total), Some(free)) = (meminfo("SwapTotal"), meminfo("SwapFree")) else { return vec![] };
    if total == 0 {
        return vec![Finding::ok("swap", "No swap configured")];
    }
    let used = (total - free) as f64 * 100.0 / total as f64;
    if used >= 80.0 {
        vec![Finding::new("swap", Severity::Warn, format!("Swap {used:.0}% used"))
            .detail(format!("{} of {} in use. The system slows down and the OOM killer is close.", crate::finding::human((total - free) << 10), crate::finding::human(total << 10)))
            .cmd("ps -eo pid,rss,comm --sort=-rss | head")]
    } else {
        vec![Finding::ok("swap", format!("Swap {used:.0}% used"))]
    }
}

pub fn firmware() -> Vec<Finding> {
    let Some(log) = run_any("journalctl", &["-k", "-b", "-o", "cat", "--no-pager", "-g", "firmware"]) else { return vec![] };
    let missing = missing_firmware(&log);
    if missing.is_empty() {
        return vec![];
    }
    vec![Finding::new("firmware", Severity::Warn, format!("{} firmware file(s) failed to load", missing.len()))
        .detail(missing.join("\n"))
        .cmd(crate::pkg::install("linux-firmware"))]
}

/// (exe, crashes) for programs that crashed more than once, most crashes first.
fn crash_counts(json: &str) -> Vec<(String, usize)> {
    let v: Vec<serde_json::Value> = serde_json::from_str(json).unwrap_or_default();
    let mut n: HashMap<String, usize> = HashMap::new();
    for e in &v {
        if let Some(exe) = e["exe"].as_str() {
            *n.entry(exe.to_string()).or_default() += 1;
        }
    }
    let mut out: Vec<(String, usize)> = n.into_iter().filter(|(_, c)| *c >= 2).collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out
}

pub fn coredumps() -> Vec<Finding> {
    // exits 1 with no output when there are no crashes
    let Some(j) = run_any("coredumpctl", &["list", "--since=-7d", "--json=short", "--no-pager"]) else { return vec![] };
    let c = crash_counts(&j);
    if c.is_empty() {
        return vec![];
    }
    let detail: Vec<String> = c.iter().map(|(exe, n)| format!("{exe} ×{n}")).collect();
    vec![Finding::new("coredumps", Severity::Warn, format!("{} program(s) crashed repeatedly this week", c.len()))
        .detail(detail.join("\n"))
        .cmd("coredumpctl list --since=-7d")]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_json() {
        let restic: serde_json::Value = serde_json::from_str(r#"[{"time":"2024-05-01T10:00:00Z"},{"time":"2024-06-02T09:00:00Z"}]"#).unwrap();
        assert_eq!(newest(&restic, "time").as_deref(), Some("2024-06-02T09:00:00Z"));
        let borgmatic: serde_json::Value = serde_json::from_str(r#"[{"repository":{"last_modified":"x"},"archives":[{"name":"a","time":"2024-07-01T03:00:00.000000"}]}]"#).unwrap();
        assert_eq!(newest(&borgmatic, "time").as_deref(), Some("2024-07-01T03:00:00.000000"));
        let snapper: serde_json::Value = serde_json::from_str(r#"{"root":[{"number":0,"date":""},{"number":5,"date":"2024-08-01 12:00:00"}]}"#).unwrap();
        assert_eq!(newest(&snapper, "date").as_deref(), Some("2024-08-01 12:00:00"));
        assert_eq!(local_repo("local:/mnt/b"), Some(PathBuf::from("/mnt/b")));
        assert_eq!(local_repo("sftp:host:/b"), None);
        assert_eq!(local_repo("ssh://u@h/./repo"), None);
    }

    #[test]
    fn normalize_groups_variants() {
        assert_eq!(normalize("usb 1-2: device descriptor read/64, error -71"), "usb # device descriptor # error #");
        assert_eq!(normalize("usb 3-4: device descriptor read/64, error -110"), normalize("usb 1-2: device descriptor read/64, error -71"));
    }

    #[test]
    fn firmware_retries_are_not_missing() {
        let log = "iwlwifi 0000:00:14.3: Direct firmware load for iwlwifi-so-a0-gf-a0-89.ucode failed with error -2\n\
                   iwlwifi 0000:00:14.3: loaded firmware version 86.fb5c9aeb.0 so-a0-gf-a0-86.ucode op_mode iwlmvm\n\
                   bluetooth hci0: Direct firmware load for qca/rampatch.bin failed with error -2\n";
        assert_eq!(missing_firmware(log), ["qca/rampatch.bin"]);
    }

    #[test]
    fn crash_grouping() {
        let j = r#"[{"exe":"/usr/bin/a","sig":11},{"exe":"/usr/bin/b"},{"exe":"/usr/bin/a"},{"pid":1}]"#;
        assert_eq!(crash_counts(j), vec![("/usr/bin/a".to_string(), 2)]);
        assert!(crash_counts("").is_empty());
    }

    #[test]
    fn throttle_math() {
        // 16 CPUs, ~139h up, 1558s throttled each: 0.3%, not a problem
        assert!((throttle_share(1_558_187 * 16, 16, 501_862.0) - 0.31).abs() < 0.01);
        assert_eq!(throttle_share(5_000, 2, 100.0), 2.5);
        assert_eq!(throttle_share(1, 0, 100.0), 0.0);
    }

    #[test]
    fn psi_parse() {
        let t = "some avg10=0.00 avg60=1.50 avg300=12.25 total=1\nfull avg10=0.00 avg60=0.00 avg300=3.00 total=2\n";
        assert_eq!(psi(t), Some((12.25, 3.0)));
        assert_eq!(psi("garbage"), None);
    }
}
