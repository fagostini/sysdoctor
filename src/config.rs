//! Thresholds from $XDG_CONFIG_HOME/sysdoctor/config.toml, the ignore list in .../ignore, and
//! findings hidden until they happen again ($XDG_STATE_HOME/sysdoctor/dismissed).
use crate::finding::{xdg, Finding};
use crate::watch::key;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::OnceLock;

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Filesystem usage % that warns / is critical
    pub disk_warn: f64,
    pub disk_crit: f64,
    /// Battery health % below which to warn / go critical
    pub battery_warn: f64,
    pub battery_crit: f64,
    /// Projects untouched this many days count as stale for target/ and node_modules
    pub stale_days: u64,
    /// ~/.cache subfolders untouched this many days are listed
    pub cache_stale_days: u64,
    /// Journal size above this is reclaimable
    pub journal_max_mb: u64,
    /// Warn when the newest backup is older than this
    pub backup_max_days: u64,
    /// Warn about keys/certs expiring within this many days
    pub expiry_warn_days: u64,
    /// Extra PEM certificates to watch for expiry
    pub cert_paths: Vec<PathBuf>,
    /// Predict when filesystems fill up from the daily growth history
    pub disk_forecast: bool,
    /// Warn when a filesystem is predicted full within this many days
    pub disk_forecast_days: u64,
    /// restic repository, for when $RESTIC_REPOSITORY isn't set (the timer, tray and app menu don't see shell rc files)
    pub restic_repo: Option<String>,
    /// borg repository, for when $BORG_REPO isn't set
    pub borg_repo: Option<String>,
    /// Installers and archives in ~/Downloads untouched this many days are listed
    pub downloads_days: u64,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            disk_warn: 90.0,
            disk_crit: 97.0,
            battery_warn: 80.0,
            battery_crit: 60.0,
            stale_days: 30,
            cache_stale_days: 90,
            journal_max_mb: 500,
            backup_max_days: 7,
            expiry_warn_days: 30,
            cert_paths: vec![],
            disk_forecast: true,
            disk_forecast_days: 30,
            restic_repo: None,
            borg_repo: None,
            downloads_days: 60,
        }
    }
}

fn dir() -> Option<PathBuf> {
    xdg("XDG_CONFIG_HOME", ".config").map(|d| d.join("sysdoctor"))
}

pub fn path() -> Option<PathBuf> {
    dir().map(|d| d.join("config.toml"))
}

/// Loaded once. A broken config is reported on stderr and defaults are used: never block a health check.
pub fn get() -> &'static Config {
    static C: OnceLock<Config> = OnceLock::new();
    C.get_or_init(|| {
        let Some(text) = path().and_then(|p| fs::read_to_string(p).ok()) else { return Config::default() };
        toml::from_str(&text).unwrap_or_else(|e| {
            eprintln!("sysdoctor: ignoring invalid config.toml: {e}");
            Config::default()
        })
    })
}

// ---- ignore list, one pattern per line: "id:<id>" matches that id exactly, anything else is a
// case-insensitive substring of "id title" ----

fn ignore_path() -> Option<PathBuf> {
    dir().map(|d| d.join("ignore"))
}

pub fn ignores() -> Vec<String> {
    ignore_path()
        .and_then(|p| fs::read_to_string(p).ok())
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_lowercase)
        .collect()
}

pub fn is_ignored(f: &Finding, patterns: &[String]) -> bool {
    let hay = format!("{} {}", f.id, f.title).to_lowercase();
    patterns.iter().any(|p| match p.strip_prefix("id:") {
        Some(id) => f.id == id.trim(),
        None => hay.contains(p.as_str()),
    })
}

/// (kept, ignored). Dismissed findings count as ignored while they last.
pub fn split_ignored(findings: Vec<Finding>) -> (Vec<Finding>, Vec<Finding>) {
    let pats = ignores();
    let all = dismissed();
    let live = live_dismissals(&all, &findings);
    if live.len() != all.len() {
        let _ = save_dismissed(&live);
    }
    let hidden: HashSet<&str> = live.iter().map(|(k, _)| k.as_str()).filter(|k| !k.starts_with(JOURNAL)).collect();
    findings.into_iter().partition(|f| !is_ignored(f, &pats) && !hidden.contains(key(f).as_str()))
}

/// Remove every ignore pattern and dismissal that matches this finding; returns how many.
#[cfg(feature = "gui")]
pub fn unignore(f: &Finding) -> io::Result<usize> {
    let mut n = undismiss(f)? as usize;
    for p in ignores().iter().filter(|p| is_ignored(f, std::slice::from_ref(p))) {
        n += remove_ignore(p)? as usize;
    }
    Ok(n)
}

/// Drop ignored findings; returns how many were dropped.
pub fn apply_ignores(findings: &mut Vec<Finding>) -> usize {
    let pats = ignores();
    let before = findings.len();
    findings.retain(|f| !is_ignored(f, &pats));
    before - findings.len()
}

pub fn add_ignore(pattern: &str) -> io::Result<()> {
    let p = ignore_path().ok_or(io::ErrorKind::NotFound)?;
    fs::create_dir_all(p.parent().unwrap())?;
    let mut f = fs::OpenOptions::new().create(true).append(true).open(&p)?;
    writeln!(f, "{}", pattern.trim())
}

/// Remove lines equal (case-insensitive) to pattern; returns whether anything was removed.
pub fn remove_ignore(pattern: &str) -> io::Result<bool> {
    let p = ignore_path().ok_or(io::ErrorKind::NotFound)?;
    let text = fs::read_to_string(&p).unwrap_or_default();
    let keep: Vec<&str> = text.lines().filter(|l| !l.trim().eq_ignore_ascii_case(pattern.trim())).collect();
    let removed = keep.len() != text.lines().count();
    if removed {
        fs::write(&p, keep.join("\n") + "\n")?;
    }
    Ok(removed)
}

// ---- dismissed: hidden until the problem clears and comes back. One "key\tunix-time" per line,
// key as in watch::key. The journal digest is never hidden by key: it counts only errors logged
// after its dismissal (health::journal_digest), so a repeat of a dismissed error shows again. ----

const JOURNAL: &str = "journal-digest|";

fn dismissed_path() -> Option<PathBuf> {
    crate::watch::state_dir().ok().map(|d| d.join("dismissed"))
}

fn dismissed() -> Vec<(String, u64)> {
    let text = dismissed_path().and_then(|p| fs::read_to_string(p).ok()).unwrap_or_default();
    text.lines().filter_map(|l| l.rsplit_once('\t').and_then(|(k, t)| Some((k.to_string(), t.parse().ok()?)))).collect()
}

fn save_dismissed(d: &[(String, u64)]) -> io::Result<()> {
    let p = dismissed_path().ok_or(io::ErrorKind::NotFound)?;
    fs::write(p, d.iter().map(|(k, t)| format!("{k}\t{t}\n")).collect::<String>())
}

/// Dismissals whose problem is still there: one that cleared is forgotten, so it shows when it comes back.
fn live_dismissals(all: &[(String, u64)], findings: &[Finding]) -> Vec<(String, u64)> {
    let present: HashSet<String> = findings.iter().map(key).collect();
    all.iter().filter(|(k, _)| k.starts_with(JOURNAL) || present.contains(k)).cloned().collect()
}

fn same(f: &Finding, k: &str) -> bool {
    if f.id == "journal-digest" { k.starts_with(JOURNAL) } else { k == key(f) }
}

/// Hide this finding until it clears and comes back (journal digest: until new errors are logged).
pub fn dismiss(f: &Finding) -> io::Result<()> {
    let mut d = dismissed();
    d.retain(|(k, _)| !same(f, k));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    d.push((key(f), now));
    save_dismissed(&d)
}

/// Returns whether this finding was dismissed.
#[cfg(feature = "gui")]
pub fn undismiss(f: &Finding) -> io::Result<bool> {
    let mut d = dismissed();
    let before = d.len();
    d.retain(|(k, _)| !same(f, k));
    if d.len() != before {
        save_dismissed(&d)?;
    }
    Ok(d.len() != before)
}

/// When the journal digest was last dismissed (unix time).
pub fn journal_dismissed_at() -> Option<u64> {
    dismissed().into_iter().filter(|(k, _)| k.starts_with(JOURNAL)).map(|(_, t)| t).max()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::finding::Severity;

    #[test]
    fn ignore_matching() {
        let f = Finding::new("failed-unit", Severity::Warn, "system unit casper-md5check.service failed");
        assert!(is_ignored(&f, &["casper-md5check".into()]));
        assert!(is_ignored(&f, &["failed-unit".into()]));
        assert!(!is_ignored(&f, &["battery".into()]));
        assert!(is_ignored(&f, std::slice::from_ref(&"casper".to_string())));
        // "id:" is exact: muting the ssh-password warning must not hide a private-key finding
        let key = Finding::new("permissions", Severity::Crit, "Private key ~/.ssh/id_rsa readable by others");
        assert!(!is_ignored(&key, &["id:ssh".into()]));
        assert!(is_ignored(&Finding::new("ssh", Severity::Warn, "SSH accepts password logins"), &["id:ssh".into()]));
        assert!(!is_ignored(&Finding::new("old-kernels", Severity::Ok, "3 old kernels"), &["id:kernel".into()]));
    }

    #[test]
    fn dismissals_last_while_the_problem_does() {
        let unit = Finding::new("failed-unit", Severity::Warn, "system unit foo.service failed");
        let disk = Finding::new("disk-full", Severity::Warn, "/ is 91% full");
        let d = vec![(key(&unit), 1), (key(&disk), 2), ("journal-digest|Warn|x".to_string(), 3)];
        // disk at 92% is the same problem; the unit recovered, so its dismissal is dropped; journal stays
        let now = [Finding::new("disk-full", Severity::Warn, "/ is 92% full")];
        assert_eq!(live_dismissals(&d, &now), vec![d[1].clone(), d[2].clone()]);
        // worse (warn -> crit) is a different key: shows again
        assert!(live_dismissals(&d, &[Finding::new("disk-full", Severity::Crit, "/ is 98% full")]).iter().all(|(k, _)| !k.starts_with("disk")));
    }

    #[test]
    fn config_partial_and_unknown() {
        let c: Config = toml::from_str("disk_warn = 85\n").unwrap();
        assert_eq!((c.disk_warn, c.disk_crit), (85.0, 97.0));
        assert!(toml::from_str::<Config>("disk_wrn = 85\n").is_err()); // typos are reported, not silently ignored
    }
}
