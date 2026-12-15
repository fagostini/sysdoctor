use crate::check::mounts;
use crate::clean::du;
use crate::finding::{human, run, xdg, Finding, Severity};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn state_dir() -> io::Result<PathBuf> {
    let d = xdg("XDG_STATE_HOME", ".local/state").ok_or(io::ErrorKind::NotFound)?.join("sysdoctor");
    fs::create_dir_all(&d)?;
    Ok(d)
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Identity of a problem across runs. Measurements (words starting with a digit, like "91%",
/// "71°C", "26") lose their digits, so "91% full" -> "92% full" isn't "new". Digits inside names
/// stay: /mnt/disk2 and /mnt/disk3, BAT0 and BAT1 are different problems. Severity is kept so
/// warn -> crit re-notifies.
pub fn key(f: &Finding) -> String {
    let t: Vec<String> = f
        .title
        .split(' ')
        .map(|w| {
            let measure = w.trim_start_matches(['~', '(', '+', '-']).starts_with(|c: char| c.is_ascii_digit());
            if measure { w.chars().filter(|c| !c.is_ascii_digit()).collect() } else { w.to_string() }
        })
        .collect();
    format!("{}|{:?}|{}", f.id, f.severity, t.join(" "))
}

pub fn new_problems<'a>(prev: &HashSet<String>, findings: &'a [Finding]) -> Vec<&'a Finding> {
    findings.iter().filter(|f| f.severity != Severity::Ok && !prev.contains(&key(f))).collect()
}

/// One grouped notification for a batch of new problems: (urgency, title, body).
pub fn summary(new: &[&Finding]) -> (&'static str, String, String) {
    let crit = new.iter().any(|f| f.severity == Severity::Crit);
    let urgency = if crit { "critical" } else { "normal" };
    match new {
        [f] => (urgency, format!("sysdoctor: {}", f.title), f.detail.clone()),
        _ => (
            urgency,
            format!("sysdoctor: {} new problems", new.len()),
            new.iter().map(|f| format!("• {}", f.title)).collect::<Vec<_>>().join("\n"),
        ),
    }
}

fn notify(new: &[&Finding]) {
    if new.is_empty() {
        return;
    }
    let (urgency, title, body) = summary(new);
    // notification servers render body markup; titles and details carry log text and file names
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let (title, body) = (esc(&title), esc(&body));
    // Waiting for a button click must outlive this process: the timer's oneshot cgroup is killed
    // when `watch` exits, so the waiter runs in its own transient user unit.
    let launched = crate::finding::exe().is_ok_and(|exe| {
        Command::new("systemd-run")
            .args(["--user", "--collect", "--quiet"])
            .arg(exe)
            .args(["notify", "--urgency", urgency, &title, &body])
            .status()
            .is_ok_and(|s| s.success())
    });
    if !launched && run("notify-send", &["-a", "sysdoctor", "-u", urgency, &title, &body]).is_none() {
        println!("{title}\n{body}"); // lands in the journal when run from the timer
    }
}

/// Show a notification with buttons and act on the click. Blocks until clicked or dismissed.
pub fn notify_interactive(urgency: &str, title: &str, body: &str) {
    let out = Command::new("notify-send")
        .args(["-a", "sysdoctor", "-u", urgency, "--action=report=Show report", "--action=snooze=Snooze 24h", title, body])
        .output();
    match out.as_ref().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).as_deref() {
        Ok("report") => open_report(),
        Ok("snooze") => {
            let _ = snooze(24);
        }
        _ => {}
    }
}

fn open_report() {
    open_gui_or_terminal("check");
}

/// The report window when this binary has it, else `sysdoctor <args>` in a terminal. Decided at
/// run time: the binary now at our path may be a rebuild without `gui`, whose `gui` exits 2.
/// Blocks until the window or terminal closes.
pub fn open_gui_or_terminal(args: &str) {
    let gui = crate::finding::exe().and_then(|exe| Command::new(exe).arg("gui").status());
    if !gui.is_ok_and(|s| s.success()) {
        open_in_terminal(args);
    }
}

/// Run `sysdoctor <args>` in a new terminal window, which waits for Enter before closing.
pub fn open_in_terminal(args: &str) {
    let Ok(exe) = crate::finding::exe() else { return };
    run_in_terminal(&format!("{} {args}", crate::finding::sh_quote(&exe.to_string_lossy())));
}

/// Run a shell command in a new terminal window, which waits for Enter before closing.
/// Tries the first terminal that exists. Waits for it: when called from the notification's
/// transient unit, exiting early would kill the terminal.
fn run_in_terminal(script: &str) {
    let script = format!("{script}; printf '\\nPress Enter to close'; read _");
    // (terminal, arguments before the command, command as one string): x-terminal-emulator may be
    // terminator, which wants one string after -e; the rest take the command as separate arguments.
    const TERMS: &[(&str, &[&str], bool)] = &[
        ("xdg-terminal-exec", &[], false),
        ("x-terminal-emulator", &["-e"], true),
        ("gnome-terminal", &["--wait", "--"], false),
        ("konsole", &["-e"], false),
        ("xfce4-terminal", &["-x"], false),
        ("kitty", &[], false),
        ("alacritty", &["-e"], false),
        ("xterm", &["-e"], false),
    ];
    for (bin, pre, one_string) in TERMS {
        let mut c = Command::new(bin);
        c.args(*pre);
        if *one_string {
            c.arg(format!("sh -c {}", crate::finding::sh_quote(&script)));
        } else {
            c.args(["sh", "-c", &script]);
        }
        match c.status() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            _ => return,
        }
    }
    eprintln!("sysdoctor: no terminal emulator found");
}

/// Silence notifications for `hours` (0 = unsnooze).
pub fn snooze(hours: u64) -> io::Result<()> {
    fs::write(state_dir()?.join("snooze-until"), (now() + hours * 3600).to_string())
}

/// End of the current snooze (Unix seconds), if one is active.
pub fn snoozed_until() -> Option<u64> {
    state_dir()
        .ok()
        .and_then(|d| fs::read_to_string(d.join("snooze-until")).ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|t| *t > now())
}

/// Last `watch` result, for the tray: it can show this instead of running every check itself.
#[derive(Serialize, Deserialize)]
pub struct Status {
    pub ts: u64,
    /// (severity, title, key) of each problem
    pub problems: Vec<(Severity, String, String)>,
    pub ignored: usize,
}

/// The status `watch` saved, if it is at most `max_age` seconds old.
pub fn recent_status(max_age: u64) -> Option<Status> {
    let s: Status = serde_json::from_str(&fs::read_to_string(state_dir().ok()?.join("status.json")).ok()?).ok()?;
    (now().saturating_sub(s.ts) <= max_age).then_some(s)
}

/// Notify about problems not present last run, then save current state.
/// While snoozed only critical problems notify. The others are left out of the saved state, so
/// they count as new, and notify, once the snooze ends.
pub fn watch(findings: &[Finding], ignored: usize) -> io::Result<()> {
    let dir = state_dir()?;
    let path = dir.join("last.json");
    let prev: HashSet<String> = fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    let snoozed = snoozed_until().is_some();
    let (shown, held): (Vec<&Finding>, Vec<&Finding>) = new_problems(&prev, findings).into_iter().partition(|f| !snoozed || f.severity == Severity::Crit);
    notify(&shown);
    let held: HashSet<String> = held.into_iter().map(key).collect();
    let cur: Vec<String> = findings.iter().filter(|f| f.severity != Severity::Ok).map(key).filter(|k| !held.contains(k)).collect();
    fs::write(&path, serde_json::to_string(&cur)?)?;
    let problems = findings.iter().filter(|f| f.severity != Severity::Ok).map(|f| (f.severity, f.title.clone(), key(f))).collect();
    fs::write(dir.join("status.json"), serde_json::to_string(&Status { ts: now(), problems, ignored })?)
}

/// One ExecStart= word: double-quoted, with systemd's specifier (%) and variable ($) expansion escaped.
fn systemd_quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%").replace('$', "$$"))
}

/// Disable the timer and delete its units.
pub fn uninstall() -> io::Result<()> {
    let dir = xdg("XDG_CONFIG_HOME", ".config").ok_or(io::ErrorKind::NotFound)?.join("systemd/user");
    // fails harmlessly when the timer was never enabled
    let _ = run("systemctl", &["--user", "disable", "--now", "sysdoctor.timer"]);
    for f in ["sysdoctor.timer", "sysdoctor.service"] {
        match fs::remove_file(dir.join(f)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    let _ = run("systemctl", &["--user", "daemon-reload"]);
    println!("Removed the hourly timer. History in {} is kept; delete it if you like.", state_dir()?.display());
    Ok(())
}

pub fn install() -> io::Result<()> {
    let exe = crate::finding::exe()?;
    if exe.components().any(|c| c.as_os_str() == "target") {
        eprintln!("warning: {} is a build artifact; run `cargo install --path .` and install from there", exe.display());
    }
    let dir = xdg("XDG_CONFIG_HOME", ".config").ok_or(io::ErrorKind::NotFound)?.join("systemd/user");
    fs::create_dir_all(&dir)?;
    fs::write(
        dir.join("sysdoctor.service"),
        format!("[Unit]\nDescription=sysdoctor health watch\n\n[Service]\nType=oneshot\nNice=19\nIOSchedulingClass=idle\nExecStart={} watch\n", systemd_quote(&exe.to_string_lossy())),
    )?;
    fs::write(
        dir.join("sysdoctor.timer"),
        "[Unit]\nDescription=Run sysdoctor watch hourly\n\n[Timer]\nOnCalendar=hourly\nPersistent=true\nRandomizedDelaySec=5m\n\n[Install]\nWantedBy=timers.target\n",
    )?;
    run("systemctl", &["--user", "daemon-reload"]).ok_or(io::Error::other("systemctl --user daemon-reload failed"))?;
    run("systemctl", &["--user", "enable", "--now", "sysdoctor.timer"]).ok_or(io::Error::other("enabling timer failed"))?;
    println!("Installed {}/sysdoctor.{{service,timer}}; runs hourly.", dir.display());
    Ok(())
}

// ---- trends: slow-moving health metrics, one sample per day ----

#[derive(Serialize, Deserialize)]
pub struct Metrics {
    pub ts: u64,
    pub values: BTreeMap<String, f64>,
}

fn metrics() -> BTreeMap<String, f64> {
    let mut m: BTreeMap<String, f64> =
        crate::check::battery_levels().into_iter().map(|(n, r)| (format!("{n} battery health %"), r)).collect();
    // SMART attributes need root; as a user this silently records nothing.
    for d in crate::check::block_disks() {
        let Some(j) = crate::finding::run_any("smartctl", &["-j", "-A", &format!("/dev/{d}")]) else { continue };
        let v: serde_json::Value = serde_json::from_str(&j).unwrap_or_default();
        if let Some(w) = v["nvme_smart_health_information_log"]["percentage_used"].as_f64() {
            m.insert(format!("{d} wear %"), w);
        }
        let realloc = v["ata_smart_attributes"]["table"].as_array().and_then(|t| t.iter().find(|a| a["id"] == 5));
        if let Some(r) = realloc.and_then(|a| a["raw"]["value"].as_f64()) {
            m.insert(format!("{d} reallocated sectors"), r);
        }
    }
    m
}

/// Append today's metrics unless already recorded in the last 20h.
pub fn record_metrics() -> io::Result<()> {
    let path = state_dir()?.join("trends.jsonl");
    let last = load_jsonl::<Metrics>(&path).pop();
    if last.is_some_and(|s| now().saturating_sub(s.ts) < 20 * 3600) {
        return Ok(());
    }
    let values = metrics();
    if values.is_empty() {
        return Ok(());
    }
    let mut f = fs::OpenOptions::new().create(true).append(true).open(&path)?;
    writeln!(f, "{}", serde_json::to_string(&Metrics { ts: now(), values })?)
}

/// Per metric: (first value, first ts, last value, last ts).
fn trend_table(samples: &[Metrics]) -> BTreeMap<String, (f64, u64, f64, u64)> {
    let mut t: BTreeMap<String, (f64, u64, f64, u64)> = BTreeMap::new();
    for s in samples {
        for (k, v) in &s.values {
            t.entry(k.clone()).and_modify(|e| (e.2, e.3) = (*v, s.ts)).or_insert((*v, s.ts, *v, s.ts));
        }
    }
    t
}

pub fn trends(json: bool) -> io::Result<()> {
    record_metrics()?;
    let samples = load_jsonl::<Metrics>(&state_dir()?.join("trends.jsonl"));
    if json {
        let t: BTreeMap<String, serde_json::Value> = trend_table(&samples)
            .into_iter()
            .map(|(k, (v0, t0, v1, t1))| (k, serde_json::json!({ "first": v0, "first_ts": t0, "last": v1, "last_ts": t1 })))
            .collect();
        println!("{}", serde_json::to_string_pretty(&t)?);
        return Ok(());
    }
    if samples.len() < 2 {
        println!("Not enough history yet ({} sample). The timer (`sysdoctor watch --install`) records one daily.", samples.len());
        // smartctl needs root and the timer runs as you, so wear is only tracked if the history was recorded as root
        if !crate::finding::is_root() {
            match crate::finding::run("smartctl", &["--version"]) {
                None => println!("Disk wear is not tracked: install smartmontools ({}).", crate::pkg::install("smartmontools")),
                Some(_) => println!("Disk wear is not tracked: smartctl needs root, and the timer runs as your user."),
            }
        }
        return Ok(());
    }
    for (k, (v0, t0, v1, t1)) in trend_table(&samples) {
        let days = (t1 - t0) as f64 / 86400.0;
        let rate = if days >= 1.0 { format!("  ({:+.2} per 30 days)", (v1 - v0) / days * 30.0) } else { String::new() };
        println!("{k:<34} {v0:>7.1} -> {v1:>7.1} over {days:.0} days{rate}");
    }
    Ok(())
}

fn load_jsonl<T: serde::de::DeserializeOwned>(path: &Path) -> Vec<T> {
    fs::File::open(path)
        .map(|f| io::BufReader::new(f).lines().map_while(Result::ok).filter_map(|l| serde_json::from_str(&l).ok()).collect())
        .unwrap_or_default()
}

// ---- growth tracking ----

#[derive(Serialize, Deserialize)]
pub struct Snap {
    pub ts: u64,
    pub sizes: BTreeMap<String, u64>,
}

/// Each top-level entry of $HOME (hidden included) + used bytes per mount.
/// Slow on big homes (minutes cold), so it runs at most daily from the timer.
fn measure(home: &Path) -> BTreeMap<String, u64> {
    let paths: Vec<PathBuf> = fs::read_dir(home).into_iter().flatten().flatten().map(|e| e.path()).collect();
    // ponytail: one thread per top-level entry; a pool if homes with thousands of entries show up.
    let mut m: BTreeMap<String, u64> = std::thread::scope(|s| {
        let hs: Vec<_> = paths.iter().map(|p| s.spawn(move || du(p))).collect();
        paths
            .iter()
            .zip(hs)
            .map(|(p, h)| (format!("~/{}", p.file_name().unwrap_or_default().to_string_lossy()), h.join().unwrap_or(0)))
            .collect()
    });
    for (_, mp) in mounts() {
        if let Ok(s) = nix::sys::statvfs::statvfs(mp.as_str()) {
            m.insert(format!("mount {mp}"), (s.blocks() - s.blocks_free()) * s.fragment_size());
        }
    }
    m
}

/// Daily growth snapshots recorded so far (read only).
#[cfg(feature = "gui")]
pub fn history() -> Vec<Snap> {
    state_dir().map(|d| load(&d.join("growth.jsonl"))).unwrap_or_default()
}

fn load(path: &Path) -> Vec<Snap> {
    fs::File::open(path)
        .map(|f| io::BufReader::new(f).lines().map_while(Result::ok).filter_map(|l| serde_json::from_str(&l).ok()).collect())
        .unwrap_or_default()
}

/// Measure and append a snapshot unless one was taken in the last 20h (checked before measuring).
pub fn snapshot(home: &Path) -> io::Result<Vec<Snap>> {
    let path = state_dir()?.join("growth.jsonl");
    let mut snaps = load(&path);
    if snaps.last().is_some_and(|s| now().saturating_sub(s.ts) < 20 * 3600) {
        return Ok(snaps);
    }
    let cur = Snap { ts: now(), sizes: measure(home) };
    let mut f = fs::OpenOptions::new().create(true).append(true).open(&path)?;
    writeln!(f, "{}", serde_json::to_string(&cur)?)?;
    snaps.push(cur);
    Ok(snaps)
}

/// Growth in bytes/day: least-squares slope through (timestamp, used) samples, so one big
/// download or deletion doesn't swing the forecast like a first-vs-last difference would.
/// None if fewer than two distinct timestamps.
fn growth_per_day(points: &[(u64, u64)]) -> Option<f64> {
    let n = points.len() as f64;
    let (mx, my) = points.iter().fold((0.0, 0.0), |(x, y), p| (x + p.0 as f64 / n, y + p.1 as f64 / n));
    let (cov, var) = points.iter().fold((0.0, 0.0), |(c, v), p| {
        let dx = p.0 as f64 - mx;
        (c + dx * (p.1 as f64 - my), v + dx * dx)
    });
    (var > 0.0).then(|| cov / var * 86400.0)
}

/// Days until `free` bytes are used up at `per_day`. None if not growing.
fn days_until_full(per_day: f64, free: u64) -> Option<f64> {
    (per_day > 0.0).then(|| free as f64 / per_day)
}

/// "/ full in ~N days" from the daily growth history (read only: the timer does the measuring).
/// Fits the last 30 days of samples, once they span at least 7 days.
pub fn disk_forecast() -> Vec<Finding> {
    let cfg = crate::config::get();
    if !cfg.disk_forecast {
        return vec![];
    }
    let Ok(dir) = state_dir() else { return vec![] };
    let snaps = load(&dir.join("growth.jsonl"));
    let Some(cur) = snaps.last() else { return vec![] };
    if !snaps.iter().any(|s| s.ts + 7 * 86400 <= cur.ts) {
        return vec![];
    }
    let recent: Vec<&Snap> = snaps.iter().filter(|s| s.ts + 30 * 86400 >= cur.ts).collect();
    let mut out = vec![];
    for k in cur.sizes.keys() {
        let Some(mp) = k.strip_prefix("mount ") else { continue };
        let points: Vec<(u64, u64)> = recent.iter().filter_map(|s| Some((s.ts, *s.sizes.get(k)?))).collect();
        let Some(per_day) = growth_per_day(&points) else { continue };
        let Ok(st) = nix::sys::statvfs::statvfs(mp) else { continue };
        let free = st.blocks_available() * st.fragment_size();
        let Some(days) = days_until_full(per_day, free) else { continue };
        if days <= cfg.disk_forecast_days as f64 {
            out.push(
                Finding::new("disk-forecast", Severity::Warn, format!("{mp} full in ~{:.0} days", days.max(1.0)))
                    .detail(format!("growing {}/day, {} free", human(per_day as u64), human(free)))
                    .cmd(crate::finding::self_cmd("clean")),
            );
        }
    }
    out
}

/// Size change per key, biggest growth first. Keys missing on one side count as 0.
pub fn deltas(old: &BTreeMap<String, u64>, new: &BTreeMap<String, u64>) -> Vec<(String, i64)> {
    let keys: HashSet<&String> = old.keys().chain(new.keys()).collect();
    let mut v: Vec<(String, i64)> = keys
        .into_iter()
        .map(|k| (k.clone(), *new.get(k).unwrap_or(&0) as i64 - *old.get(k).unwrap_or(&0) as i64))
        .filter(|(_, d)| *d != 0)
        .collect();
    v.sort_by_key(|(_, d)| std::cmp::Reverse(*d));
    v
}

/// Compare the latest snapshot to one at least `days` older. Measures only if no snapshot today.
pub fn growth(home: &Path, days: u64, json: bool) -> io::Result<()> {
    let path = state_dir()?.join("growth.jsonl");
    if load(&path).last().is_none_or(|s| now().saturating_sub(s.ts) >= 20 * 3600) {
        eprintln!("Measuring {} (can take minutes on a cold cache)...", home.display());
    }
    let snaps = snapshot(home)?;
    let cur = snaps.last().expect("snapshot appends when empty");
    let cutoff = cur.ts.saturating_sub(days * 86400);
    // newest snapshot at least `days` older, else the oldest we have
    let base = snaps.iter().rev().find(|s| s.ts <= cutoff).unwrap_or(&snaps[0]);
    let age = (cur.ts - base.ts) as f64 / 86400.0;
    let d = deltas(&base.sizes, &cur.sizes);
    if json {
        let changes: Vec<_> = d.iter().map(|(k, b)| serde_json::json!({ "path": k, "bytes": b })).collect();
        println!("{}", serde_json::to_string_pretty(&serde_json::json!({ "days": age, "changes": changes }))?);
        return Ok(());
    }
    if std::ptr::eq(base, cur) {
        println!("Only one snapshot so far. The timer (`sysdoctor watch --install`) records one daily.");
        return Ok(());
    }
    println!("Changes over the last {age:.1} days:");
    for (k, b) in d.iter().filter(|(_, b)| b.unsigned_abs() >= 1 << 20).take(15) {
        let sign = if *b > 0 { "+" } else { "-" };
        println!("  {sign}{:>8}  {k}", human(b.unsigned_abs()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forecast_math() {
        let d = 86400;
        let g = 1u64 << 30;
        // steady 1G/day, 10G free -> 10 days
        let steady: Vec<(u64, u64)> = (0..10).map(|i| (i * d, i * g)).collect();
        let per_day = growth_per_day(&steady).unwrap();
        assert!((per_day - g as f64).abs() < 1.0);
        assert_eq!(days_until_full(per_day, 10 * g).map(f64::round), Some(10.0));
        // flat for 10 days, then one 5G download on the last day: the fit is well below 5G/day
        let burst: Vec<(u64, u64)> = (0..11).map(|i| (i * d, if i == 10 { 5 * g } else { 0 })).collect();
        assert!(growth_per_day(&burst).unwrap() < g as f64);
        assert_eq!(days_until_full(0.0, 100), None); // flat
        assert_eq!(days_until_full(-5.0, 100), None); // shrinking
        assert_eq!(growth_per_day(&[(d, 0), (d, 5)]), None); // same timestamp
    }

    #[test]
    fn new_problem_detection() {
        let f = |id, sev, t: &str| Finding::new(id, sev, t);
        let old = [f("disk-full", Severity::Warn, "/ is 91% full")];
        let prev: HashSet<String> = old.iter().map(key).collect();
        let cur = [
            f("disk-full", Severity::Warn, "/ is 92% full"), // same problem, number moved
            f("battery", Severity::Ok, "BAT0 health 95%"),   // ok never notifies
            f("ntp", Severity::Warn, "Clock not NTP-synced"), // new
        ];
        let got: Vec<&str> = new_problems(&prev, &cur).iter().map(|f| f.id).collect();
        assert_eq!(got, ["ntp"]);
        let esc = [f("disk-full", Severity::Crit, "/ is 98% full")]; // escalation re-notifies
        assert_eq!(new_problems(&prev, &esc).len(), 1);
        // digits in names are identity, digits in measurements aren't
        let k = |t: &str| key(&f("x", Severity::Warn, t));
        assert_ne!(k("/mnt/disk2 is 91% full"), k("/mnt/disk3 is 91% full"));
        assert_ne!(k("BAT0 health 70%"), k("BAT1 health 70%"));
        assert_eq!(k("/dev/nvme0n1 running hot: 71°C"), k("/dev/nvme0n1 running hot: 68°C"));
        assert_eq!(k("26 error patterns this boot, 5 new"), k("31 error patterns this boot, 2 new"));
        assert_eq!(k("/ full in ~12 days"), k("/ full in ~9 days"));
    }

    #[test]
    fn grouped_summary() {
        let a = Finding::new("ntp", Severity::Warn, "Clock not NTP-synced").detail("d");
        let b = Finding::new("smart", Severity::Crit, "/dev/sda SMART health FAILED");
        assert_eq!(summary(&[&a]), ("normal", "sysdoctor: Clock not NTP-synced".into(), "d".into()));
        let (u, t, body) = summary(&[&a, &b]);
        assert_eq!((u, t.as_str()), ("critical", "sysdoctor: 2 new problems"));
        assert_eq!(body, "• Clock not NTP-synced\n• /dev/sda SMART health FAILED");
    }

    #[test]
    fn trend_first_last() {
        let s = |ts, v: f64| Metrics { ts, values: [("BAT1 battery health %".to_string(), v)].into() };
        let t = trend_table(&[s(0, 85.0), s(86400, 84.0), s(30 * 86400, 82.0)]);
        assert_eq!(t["BAT1 battery health %"], (85.0, 0, 82.0, 30 * 86400));
    }

    #[test]
    fn growth_deltas() {
        let m = |v: &[(&str, u64)]| v.iter().map(|(k, b)| (k.to_string(), *b)).collect::<BTreeMap<_, _>>();
        let old = m(&[("a", 100), ("b", 50), ("gone", 10)]);
        let new = m(&[("a", 300), ("b", 50), ("fresh", 20)]);
        assert_eq!(deltas(&old, &new), [("a".into(), 200), ("fresh".into(), 20), ("gone".into(), -10)]);
    }
}
