//! `sysdoctor gui`: GTK4 window with the full report, fix buttons, ignore, cleanup and copy-report.
use crate::finding::{human, printable, read_only, sh_quote, Finding, Fix, Severity};
use crate::{config, report};
use gtk::{gio, glib};
use gtk4 as gtk;
use std::cell::{Cell, RefCell};
use vte4::prelude::*;
use std::path::PathBuf;
use std::rc::Rc;

type Checks = fn() -> (Vec<Finding>, Vec<Finding>);
type Cleanups = fn() -> Vec<Finding>;

pub const APP_ID: &str = "io.github.sysdoctor";

const CSS: &str = ".crit { color: #e01b24; } .warn { color: #e5a50a; } .ok { color: #2ec27e; } .title { font-weight: bold; } .cmd { font-family: monospace; background: alpha(currentColor, 0.08); border: 1px solid alpha(currentColor, 0.15); border-radius: 6px; padding: 6px 8px; } .copyable { padding-right: 36px; } .copy { min-height: 0; min-width: 0; padding: 3px; margin: 3px 4px; } .ignored { opacity: 0.6; } checkbutton check:not(:checked) { outline: 1px solid alpha(currentColor, 0.55); outline-offset: -2px; border-radius: 3px; } .caption { font-size: smaller; font-weight: bold; opacity: 0.7; }";

#[derive(Clone)]
struct Ui {
    window: gtk::ApplicationWindow,
    stack: gtk::Stack,
    health: gtk::Box,
    clean: gtk::Box,
    history: gtk::Box,
    clean_bar: gtk::Box,
    status: gtk::Label,
    spinner: gtk::Spinner,
    refresh: gtk::Button,
    report: Rc<RefCell<String>>,
    term: vte4::Terminal,
    term_pane: gtk::Box,
    running: Rc<Cell<bool>>,
    /// Ticks the user changed, by "id title", kept across refreshes.
    picked: Rc<RefCell<std::collections::HashMap<String, bool>>>,
    checks: Checks,
    cleanups: Cleanups,
}

/// GApplication makes it single-instance: a second launch raises the existing window.
pub fn run(checks: Checks, cleanups: Cleanups) -> i32 {
    let app = gtk::Application::builder().application_id(APP_ID).build();
    app.connect_activate(move |app| match app.active_window() {
        Some(w) => w.present(),
        None => build(app, checks, cleanups),
    });
    app.run_with_args(&["sysdoctor"]).value() // clap already parsed argv
}

fn label(text: &str) -> gtk::Label {
    gtk::Label::builder().label(text).xalign(0.0).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).selectable(true).build()
}

fn vbox(spacing: i32, margin: i32) -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Vertical, spacing);
    b.set_margin_top(margin);
    b.set_margin_bottom(margin);
    b.set_margin_start(margin);
    b.set_margin_end(margin);
    b
}

fn clear(b: &gtk::Box) {
    while let Some(c) = b.first_child() {
        b.remove(&c);
    }
}

fn sev_class(f: &Finding) -> (&'static str, &'static str) {
    if f.is_skipped() {
        return ("dialog-information-symbolic", "dim-label");
    }
    match f.severity {
        Severity::Crit => ("dialog-error-symbolic", "crit"),
        Severity::Warn => ("dialog-warning-symbolic", "warn"),
        Severity::Ok => ("emblem-ok-symbolic", "ok"),
    }
}

fn build(app: &gtk::Application, checks: Checks, cleanups: Cleanups) {
    let css = gtk::CssProvider::new();
    css.load_from_string(CSS);
    if let Some(d) = gtk::gdk::Display::default() {
        gtk::style_context_add_provider_for_display(&d, &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    }
    let window = gtk::ApplicationWindow::builder().application(app).title("sysdoctor").default_width(780).default_height(680).build();
    // The deb ships the heart as hicolor "sysdoctor"; a bare `cargo install` has no icon files.
    let themed = gtk::gdk::Display::default().is_some_and(|d| gtk::IconTheme::for_display(&d).has_icon("sysdoctor"));
    window.set_icon_name(Some(if themed { "sysdoctor" } else { "utilities-system-monitor" }));

    let refresh = gtk::Button::from_icon_name("view-refresh-symbolic");
    refresh.set_tooltip_text(Some("Check again"));
    let copy = gtk::Button::from_icon_name("edit-copy-symbolic");
    copy.set_tooltip_text(Some("Copy privacy-scrubbed report (Markdown)"));
    let spinner = gtk::Spinner::new();
    let stack = gtk::Stack::new();
    let header = gtk::HeaderBar::new();
    header.pack_start(&refresh);
    header.pack_start(&spinner);
    header.pack_end(&copy);
    header.set_title_widget(Some(&gtk::StackSwitcher::builder().stack(&stack).build()));
    window.set_titlebar(Some(&header));

    // header: stays put above the scrolling list
    let page = |name: &str, title: &str, header: &gtk::Box| {
        let b = vbox(10, 14);
        let sc = gtk::ScrolledWindow::builder().child(&b).vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).build();
        let outer = gtk::Box::new(gtk::Orientation::Vertical, 0);
        outer.append(header);
        outer.append(&sc);
        stack.add_titled(&outer, Some(name), title);
        b
    };
    let clean_bar = gtk::Box::new(gtk::Orientation::Vertical, 0);
    clean_bar.set_margin_start(14);
    clean_bar.set_margin_end(14);
    clean_bar.set_margin_top(10);
    let (health, clean) = (page("health", "Health", &gtk::Box::new(gtk::Orientation::Vertical, 0)), page("clean", "Cleanup", &clean_bar));
    let history = page("history", "History", &gtk::Box::new(gtk::Orientation::Vertical, 0));
    let status = gtk::Label::builder().xalign(0.0).margin_start(14).margin_end(14).margin_top(6).margin_bottom(6).build();
    status.add_css_class("dim-label");
    status.set_hexpand(true);
    let version = gtk::Label::builder().label(format!("sysdoctor {}", crate::finding::VERSION)).margin_end(14).build();
    version.add_css_class("dim-label");
    version.set_selectable(true);
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    footer.append(&status);
    footer.append(&version);
    let term = vte4::Terminal::builder().vexpand(true).scrollback_lines(5000).build();
    term.set_size_request(-1, 160);
    let term_pane = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let term_bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let term_title = gtk::Label::builder().label("Terminal").xalign(0.0).hexpand(true).margin_start(10).build();
    term_title.add_css_class("caption");
    let hide = gtk::Button::from_icon_name("window-close-symbolic");
    hide.add_css_class("flat");
    hide.set_tooltip_text(Some("Hide terminal"));
    term_bar.append(&term_title);
    term_bar.append(&hide);
    term_pane.append(&term_bar);
    term_pane.append(&term);
    term_pane.set_visible(false);
    let paned = gtk::Paned::builder().orientation(gtk::Orientation::Vertical).start_child(&stack).end_child(&term_pane).vexpand(true).build();
    paned.set_resize_end_child(false);
    paned.set_position(400);
    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    root.append(&paned);
    root.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    root.append(&footer);
    window.set_child(Some(&root));

    let ui = Ui { window, stack, health, clean, history, clean_bar, status, spinner, refresh, report: Rc::default(), term, term_pane, running: Rc::default(), picked: Rc::default(), checks, cleanups };
    let u = ui.clone();
    hide.connect_clicked(move |_| u.term_pane.set_visible(u.running.get()));
    let u = ui.clone();
    ui.term.connect_child_exited(move |t, code| {
        u.running.set(false);
        let msg = if code == 0 { "\r\n\x1b[32m✔ done\x1b[0m\r\n" } else { "\r\n\x1b[31m✖ failed\x1b[0m\r\n" };
        t.feed(msg.as_bytes());
        u.reload();
    });
    let u = ui.clone();
    ui.refresh.connect_clicked(move |_| u.reload());
    let u = ui.clone();
    copy.connect_clicked(move |_| {
        u.window.clipboard().set_text(&u.report.borrow());
        u.status.set_text("Report copied to clipboard");
    });
    let refresh_action = gio::SimpleAction::new("refresh", None);
    let u = ui.clone();
    refresh_action.connect_activate(move |_, _| {
        if u.refresh.is_sensitive() {
            u.reload();
        }
    });
    ui.window.add_action(&refresh_action);
    app.set_accels_for_action("win.refresh", &["<Control>r", "F5"]);
    app.set_accels_for_action("window.close", &["<Control>w", "<Control>q"]);
    ui.window.present();
    ui.reload();
}

/// Ignore pattern for one finding: the longest digit-free stretch of its title, so "/ is 91% full"
/// still matches tomorrow at 92%. Patterns are substrings of "id title", see config::is_ignored.
// ponytail: falls back to the whole title when no stretch is long enough to be specific
fn ignore_one(f: &Finding) -> String {
    let t = f.title.to_lowercase();
    let best = t.split(|c: char| c.is_ascii_digit()).map(str::trim).max_by_key(|s| s.len()).unwrap_or("");
    if best.len() >= 12 { best.to_string() } else { t }
}

/// Line chart of one series, scaled to its own min..max so slow growth is visible.
fn sparkline(points: Vec<(f64, f64)>) -> gtk::DrawingArea {
    let area = gtk::DrawingArea::builder().content_height(48).hexpand(true).build();
    area.set_draw_func(move |_, cr, w, h| {
        let (x0, x1) = (points[0].0, points[points.len() - 1].0);
        let (lo, hi) = points.iter().fold((f64::MAX, f64::MIN), |(lo, hi), p| (lo.min(p.1), hi.max(p.1)));
        let (w, h) = (w as f64, h as f64 - 4.0);
        let x = |t: f64| if x1 > x0 { (t - x0) / (x1 - x0) * w } else { w / 2.0 };
        let y = |v: f64| if hi > lo { 2.0 + h - (v - lo) / (hi - lo) * h } else { 2.0 + h / 2.0 };
        cr.set_source_rgb(0.21, 0.52, 0.89);
        cr.set_line_width(2.0);
        for (i, p) in points.iter().enumerate() {
            if i == 0 { cr.move_to(x(p.0), y(p.1)) } else { cr.line_to(x(p.0), y(p.1)) }
        }
        let _ = cr.stroke();
    });
    area
}

impl Ui {
    fn busy(&self, msg: &str) {
        self.refresh.set_sensitive(false);
        self.spinner.start();
        self.status.set_text(msg);
    }

    fn reload(&self) {
        self.busy("Checking…");
        // drop the old cleanup list right away: its items may be gone already
        clear(&self.clean_bar);
        clear(&self.clean);
        let wait = label("Scanning for reclaimable space…");
        wait.set_selectable(false);
        wait.add_css_class("dim-label");
        self.clean.append(&wait);
        let ui = self.clone();
        glib::spawn_future_local(async move {
            // both start now; cleanup walks $HOME and is slower, so health shows first
            let (health, clean) = (gio::spawn_blocking(ui.checks), gio::spawn_blocking(ui.cleanups));
            let (f, ignored) = health.await.unwrap_or_default();
            *ui.report.borrow_mut() = report::report(&f);
            let n = ui.render_health(f, ignored);
            ui.status.set_text("Scanning for reclaimable space…");
            ui.render_history();
            ui.render_clean(clean.await.unwrap_or_default());
            let when = glib::DateTime::now_local().and_then(|t| t.format("%H:%M")).map(|s| s.to_string()).unwrap_or_default();
            let probs = match n {
                0 => "No problems".to_string(),
                1 => "1 problem".to_string(),
                n => format!("{n} problems"),
            };
            ui.status.set_text(&format!("{probs} · last checked {when}"));
            ui.spinner.stop();
            ui.refresh.set_sensitive(true);
        });
    }

    /// One finding as a framed card. `pick`: cleanup checkbox in place of the severity icon.
    /// `perm`: "delete permanently" tick under a trash list. `ignored`: dimmed, with "Stop ignoring" instead of Run/Ignore.
    fn card(&self, f: &Finding, pick: Option<&gtk::CheckButton>, perm: Option<&gtk::CheckButton>, ignored: bool) -> gtk::Frame {
        let body = vbox(6, 10);
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        match pick {
            Some(c) => top.append(c),
            None => {
                let (icon, class) = sev_class(f);
                let img = gtk::Image::from_icon_name(icon);
                img.add_css_class(class);
                top.append(&img);
            }
        }
        if let Some(b) = f.bytes {
            let size = gtk::Label::new(Some(&human(b)));
            size.set_width_chars(7);
            size.set_xalign(1.0);
            size.add_css_class("title");
            top.append(&size);
        }
        let title = label(&f.title);
        title.set_selectable(false); // selectable text grabs focus on reload and shows up all-selected
        title.set_hexpand(true);
        title.add_css_class("title");
        top.append(&title);
        if ignored {
            let b = gtk::Button::with_label("Stop ignoring");
            b.set_valign(gtk::Align::Center);
            let (ui, f) = (self.clone(), f.clone());
            b.connect_clicked(move |_| match config::unignore(&f) {
                Ok(_) => ui.reload(),
                Err(e) => ui.status.set_text(&format!("unignore failed: {e}")),
            });
            top.append(&b);
        } else if pick.is_none() {
            if matches!(f.id, "disk-full" | "disk-forecast") {
                // the fix is the cleanup list: it's one tab away
                let b = gtk::Button::with_label("Clean up…");
                b.add_css_class("suggested-action");
                b.set_valign(gtk::Align::Center);
                let ui = self.clone();
                b.connect_clicked(move |_| ui.stack.set_visible_child_name("clean"));
                top.append(&b);
            } else if let Some(Fix::Command(c)) = &f.fix {
                let show = read_only(c);
                let b = gtk::Button::with_label(if show { "Show" } else { "Run…" });
                if !show {
                    b.add_css_class("suggested-action");
                }
                b.set_valign(gtk::Align::Center);
                let (ui, f) = (self.clone(), f.clone());
                b.connect_clicked(move |_| {
                    let (ui, f) = (ui.clone(), f.clone());
                    glib::spawn_future_local(async move { ui.apply(vec![(f, false)]).await });
                });
                top.append(&b);
            }
            if !f.is_skipped() {
                top.append(&self.ignore_button(f));
            }
        }
        body.append(&top);
        if !f.detail.is_empty() {
            let d = label(&f.detail);
            d.add_css_class("dim-label");
            if f.detail.lines().count() > 3 {
                body.append(&gtk::Expander::builder().label("Details").child(&d).build());
            } else {
                body.append(&d);
            }
        }
        let (caption, code) = match &f.fix {
            Some(Fix::Command(c)) => ("Runs", c.clone()),
            Some(Fix::Trash(p)) => {
                let mut list: Vec<String> = p.iter().take(5).map(|p| p.display().to_string()).collect();
                if p.len() > 5 {
                    list.push(format!("…and {} more", p.len() - 5));
                }
                ("Moves to trash", list.join("\n"))
            }
            None => ("", String::new()),
        };
        if !code.is_empty() {
            let cap = label(caption);
            cap.add_css_class("caption");
            let l = label(&code);
            l.add_css_class("cmd");
            l.set_lines(6);
            l.set_ellipsize(gtk::pango::EllipsizeMode::End);
            l.set_tooltip_text(Some(&code));
            body.append(&cap);
            if let Some(Fix::Command(c)) = &f.fix {
                // copy button in the box's corner so the command can be run by hand in a terminal
                let copy = gtk::Button::from_icon_name("edit-copy-symbolic");
                copy.add_css_class("flat");
                copy.add_css_class("copy");
                copy.set_tooltip_text(Some("Copy command"));
                copy.set_halign(gtk::Align::End);
                copy.set_valign(gtk::Align::Start);
                let (c, status) = (c.clone(), self.status.clone());
                copy.connect_clicked(move |b| {
                    b.clipboard().set_text(&c);
                    status.set_text("Command copied to clipboard");
                });
                l.add_css_class("copyable");
                let o = gtk::Overlay::builder().child(&l).build();
                o.add_overlay(&copy);
                body.append(&o);
            } else {
                body.append(&l);
            }
            if let Some(p) = perm {
                let set = move |p: &gtk::CheckButton| cap.set_text(if p.is_active() { "Deletes permanently" } else { "Moves to trash" });
                set(p);
                p.connect_toggled(set);
                body.append(p);
            }
        }
        let frame = gtk::Frame::builder().child(&body).build();
        if ignored {
            frame.add_css_class("ignored");
        }
        frame
    }

    /// "Ignore" with a choice: just this finding, or every finding of its kind.
    fn ignore_button(&self, f: &Finding) -> gtk::MenuButton {
        let pick = vbox(4, 6);
        let pop = gtk::Popover::builder().child(&pick).build();
        for (label, pattern) in [("Ignore this one".to_string(), ignore_one(f)), (format!("Ignore all \"{}\" findings", f.id), format!("id:{}", f.id))] {
            let b = gtk::Button::with_label(&label);
            b.add_css_class("flat");
            b.set_tooltip_text(Some(&format!("Undo: Stop ignoring, or sysdoctor ignore --remove {}", sh_quote(&pattern))));
            let (ui, pop) = (self.clone(), pop.clone());
            b.connect_clicked(move |_| {
                pop.popdown();
                match config::add_ignore(&pattern) {
                    Ok(()) => ui.reload(),
                    Err(e) => ui.status.set_text(&format!("ignore failed: {e}")),
                }
            });
            pick.append(&b);
        }
        let b = gtk::Button::with_label("Hide until it happens again");
        b.add_css_class("flat");
        b.set_tooltip_text(Some(if f.id == "journal-digest" { "Only errors logged from now on will count" } else { "Shows again once it clears and comes back, or gets worse" }));
        let (ui, p, f) = (self.clone(), pop.clone(), f.clone());
        b.connect_clicked(move |_| {
            p.popdown();
            match config::dismiss(&f) {
                Ok(()) => ui.reload(),
                Err(e) => ui.status.set_text(&format!("hide failed: {e}")),
            }
        });
        pick.append(&b);
        gtk::MenuButton::builder().label("Ignore").popover(&pop).valign(gtk::Align::Center).build()
    }

    fn render_history(&self) {
        clear(&self.history);
        let snaps = crate::watch::history();
        let (Some(first), Some(cur)) = (snaps.first(), snaps.last()) else { return self.history.append(&label("No history yet. The timer (sysdoctor watch --install) records one snapshot a day.")) };
        if std::ptr::eq(first, cur) {
            return self.history.append(&label("One snapshot so far. The timer (sysdoctor watch --install) records one a day; check back tomorrow."));
        }
        let days = (cur.ts - first.ts) as f64 / 86400.0;
        let cap = label(&format!("Disk usage over {days:.0} days"));
        cap.add_css_class("caption");
        self.history.append(&cap);
        for (k, used) in cur.sizes.iter().filter(|(k, _)| k.starts_with("mount ")) {
            let points: Vec<(f64, f64)> = snaps.iter().filter_map(|s| Some((s.ts as f64, *s.sizes.get(k)? as f64))).collect();
            let (lo, hi) = points.iter().fold((f64::MAX, f64::MIN), |(lo, hi), p| (lo.min(p.1), hi.max(p.1)));
            self.history.append(&label(&format!("{}  ·  {} used  (range {} – {})", &k[6..], human(*used), human(lo as u64), human(hi as u64))));
            if points.len() >= 2 {
                self.history.append(&sparkline(points));
            }
        }
        // what grew in home over the last week (or since the first snapshot)
        let base = snaps.iter().rev().find(|s| s.ts + 7 * 86400 <= cur.ts).unwrap_or(first);
        let grew: Vec<String> = crate::watch::deltas(&base.sizes, &cur.sizes)
            .into_iter()
            .filter(|(k, b)| !k.starts_with("mount ") && b.unsigned_abs() >= 1 << 20)
            .take(10)
            .map(|(k, b)| format!("{}{:>9}  {k}", if b > 0 { "+" } else { "-" }, human(b.unsigned_abs())))
            .collect();
        let cap = label(&format!("Changes in your home over {:.0} days", (cur.ts - base.ts) as f64 / 86400.0));
        cap.add_css_class("caption");
        cap.set_margin_top(12);
        self.history.append(&cap);
        let list = label(if grew.is_empty() { "No changes over 1M." } else { "" });
        if !grew.is_empty() {
            list.set_text(&grew.join("\n"));
            list.add_css_class("cmd");
        }
        self.history.append(&list);
    }

    /// Returns the number of problems shown.
    fn render_health(&self, mut f: Vec<Finding>, ignored: Vec<Finding>) -> usize {
        clear(&self.health);
        f.sort_by_key(|f| std::cmp::Reverse(f.severity));
        // skipped checks that can be enabled get a card too, so their install command has a button
        let (problems, ok): (Vec<_>, Vec<_>) = f.into_iter().partition(|f| f.actionable());
        let count = problems.iter().filter(|f| f.severity != Severity::Ok).count();
        if count == 0 {
            let l = gtk::Label::new(Some("All checks passed"));
            l.add_css_class("title");
            l.add_css_class("ok");
            l.set_margin_top(20);
            self.health.append(&l);
        }
        for p in &problems {
            self.health.append(&self.card(p, None, None, false));
        }
        let passing = vbox(2, 6);
        for o in &ok {
            passing.append(&label(&format!("✓  {}", o.title)));
        }
        let title = format!("Passing checks ({})", ok.len());
        self.health.append(&gtk::Expander::builder().label(title).child(&passing).margin_top(8).build());
        if !ignored.is_empty() {
            let list = vbox(8, 6);
            for i in &ignored {
                list.append(&self.card(i, None, None, true));
            }
            let title = format!("Ignored ({})", ignored.len());
            self.health.append(&gtk::Expander::builder().label(title).child(&list).expanded(true).build());
        }
        count
    }

    fn render_clean(&self, mut items: Vec<Finding>) {
        clear(&self.clean);
        items.sort_by_key(|f| std::cmp::Reverse(f.bytes.unwrap_or(0)));
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        let all: u64 = items.iter().filter_map(|f| f.bytes).sum();
        let total = label("");
        total.set_selectable(false);
        total.set_hexpand(true);
        let go = gtk::Button::with_label("Clean selected…");
        go.add_css_class("suggested-action");
        bar.append(&total);
        bar.append(&go);
        clear(&self.clean_bar);
        self.clean_bar.append(&bar);
        let mut picks = vec![];
        for f in items {
            // regenerable (Ok) pre-ticked; "review" (Warn) items are opt-in
            let key = format!("{} {}", f.id, f.title);
            // trash items can skip the trash; never pre-ticked
            let perm = matches!(f.fix, Some(Fix::Trash(_))).then(|| {
                let key = format!("delete {key}");
                let on = self.picked.borrow().get(&key).copied().unwrap_or(false);
                let p = gtk::CheckButton::builder().label("Delete permanently instead (can't be undone)").active(on).build();
                let picked = self.picked.clone();
                p.connect_toggled(move |p| {
                    picked.borrow_mut().insert(key.clone(), p.is_active());
                });
                p
            });
            let on = self.picked.borrow().get(&key).copied().unwrap_or(f.severity == Severity::Ok);
            let c = gtk::CheckButton::builder().active(on).valign(gtk::Align::Center).build();
            let picked = self.picked.clone();
            c.connect_toggled(move |c| {
                picked.borrow_mut().insert(key.clone(), c.is_active());
            });
            self.clean.append(&self.card(&f, Some(&c), perm.as_ref(), false));
            picks.push((c, perm, f));
        }
        let picks = Rc::new(picks);
        let update = {
            let (picks, total, go) = (picks.clone(), total.clone(), go.clone());
            move || {
                let sel: u64 = picks.iter().filter(|(c, _, _)| c.is_active()).filter_map(|(_, _, f)| f.bytes).sum();
                total.set_markup(&format!("Selected: <b>{}</b> of {} reclaimable. Unticked items need review first.", human(sel), human(all)));
                go.set_sensitive(picks.iter().any(|(c, _, _)| c.is_active()));
            }
        };
        update();
        for (c, _, _) in picks.iter() {
            let update = update.clone();
            c.connect_toggled(move |_| update());
        }
        let ui = self.clone();
        go.connect_clicked(move |_| {
            let sel: Vec<(Finding, bool)> = picks
                .iter()
                .filter(|(c, _, _)| c.is_active())
                .map(|(_, p, f)| (f.clone(), p.as_ref().is_some_and(|p| p.is_active())))
                .collect();
            let ui = ui.clone();
            glib::spawn_future_local(async move { ui.apply(sel).await });
        });
    }

    /// Confirm, trash or delete paths in-process, run commands in one terminal window (sudo prompts there), then re-check.
    /// `items`: (finding, delete its trash paths permanently instead).
    async fn apply(&self, items: Vec<(Finding, bool)>) {
        if self.running.get() {
            self.status.set_text("A command is still running in the terminal");
            return;
        }
        let (mut to_trash, mut to_delete): (Vec<PathBuf>, Vec<PathBuf>) = (vec![], vec![]);
        for (f, perm) in &items {
            if let Some(Fix::Trash(p)) = &f.fix {
                if *perm { &mut to_delete } else { &mut to_trash }.extend(p.iter().cloned());
            }
        }
        let cmds: Vec<&str> = items.iter().filter_map(|(f, _)| if let Some(Fix::Command(c)) = &f.fix { Some(c.as_str()) } else { None }).collect();
        if to_trash.is_empty() && to_delete.is_empty() && cmds.is_empty() {
            self.status.set_text("Nothing selected");
            return;
        }
        let mut detail = String::new();
        if !to_trash.is_empty() {
            detail += "Move to trash:\n";
            to_trash.iter().take(8).for_each(|p| detail += &format!("  {}\n", p.display()));
            if to_trash.len() > 8 {
                detail += &format!("  …and {} more\n", to_trash.len() - 8);
            }
        }
        if !to_delete.is_empty() {
            // in full, like commands: nothing to restore afterwards
            detail += "\nDelete permanently (can't be undone):\n";
            to_delete.iter().for_each(|p| detail += &format!("  {}\n", p.display()));
        }
        if !cmds.is_empty() {
            detail += "\nRun:\n";
            // in full: what is confirmed must be exactly what runs
            cmds.iter().for_each(|c| detail += &format!("  {}\n", printable(c)));
        }
        let bytes: u64 = items.iter().filter_map(|(f, _)| f.bytes).sum();
        let message = if bytes > 0 { format!("Apply fix? Frees about {}", human(bytes)) } else { "Apply fix?".to_string() };
        // commands that only show information run without asking
        let show_only = to_trash.is_empty() && to_delete.is_empty() && cmds.iter().all(|c| read_only(c));
        let ask = gtk::AlertDialog::builder()
            .modal(true)
            .message(message)
            .detail(detail.trim_end())
            .buttons(["Cancel", "Apply"])
            .cancel_button(0)
            .default_button(1)
            .build();
        if !show_only && ask.choose_future(Some(&self.window)).await != Ok(1) {
            return;
        }
        self.busy("Applying…");
        let mut done = vec![];
        if !to_trash.is_empty() {
            let n = to_trash.len();
            match gio::spawn_blocking(move || trash::delete_all(&to_trash).map_err(|e| e.to_string())).await {
                Ok(Ok(())) => done.push(format!("Trashed {n} paths. Empty the trash to free the space.")),
                Ok(Err(e)) => done.push(format!("trash failed: {e}")),
                Err(_) => {}
            }
        }
        if !to_delete.is_empty() {
            let n = to_delete.len();
            match gio::spawn_blocking(move || crate::clean::delete_all(&to_delete)).await {
                Ok(Ok(())) => done.push(format!("Deleted {n} paths.")),
                Ok(Err(e)) => done.push(format!("delete failed: {e}")),
                Err(_) => {}
            }
        }
        if !done.is_empty() {
            self.status.set_text(&done.join(" "));
        }
        if cmds.is_empty() {
            self.reload();
            return;
        }
        // echo each command, stop at the first failure; child-exited re-checks
        let script = cmds.iter().map(|c| format!("printf '\\033[1;36m$ %s\\033[0m\\n' {} && {c}", sh_quote(&printable(c)))).collect::<Vec<_>>().join(" && ");
        self.term_pane.set_visible(true);
        self.running.set(true);
        self.status.set_text("Running in terminal below…");
        let ui = self.clone();
        self.term.spawn_async(
            vte4::PtyFlags::DEFAULT,
            None,
            &["/bin/sh", "-c", &script],
            &["PAGER=cat", "SYSTEMD_PAGER=cat"], // output into scrollback, no "press q"
            glib::SpawnFlags::DEFAULT,
            || {},
            -1,
            gio::Cancellable::NONE,
            move |r| {
                if let Err(e) = r {
                    ui.running.set(false);
                    ui.status.set_text(&format!("could not start: {e}"));
                    ui.reload();
                }
            },
        );
        self.term.grab_focus();
    }
}
