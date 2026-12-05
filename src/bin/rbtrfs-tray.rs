//! `rbtrfs-tray`: a tray icon (StatusNotifierItem) that shows whether a backup is
//! running, its progress, and how the last ones went, and can start or cancel one.
//!
//! It runs as the desktop user and needs no privileges. It reads the world-readable
//! status files that every `rbtrfs backup` writes, asks `rbtrfs daemon` over its
//! socket (if one runs), and reads the systemd timer's next run time (if one is
//! active). "Back up now" goes through the daemon, or, without one, through
//! `systemctl start` of the backup service (polkit asks for permission).
//!
//! Built only with `--features tray`.

use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use ksni::blocking::TrayMethods as _;
use ksni::menu::{StandardItem, SubMenu};
use ksni::{Category, MenuItem, Status, ToolTip, Tray};
use zbus::blocking::Connection;

use rbtrfs::daemon::proto::{self, Request};
use rbtrfs::status::{self, Overview};
use rbtrfs::traymodel::{self, Control, Health, Notice, Snapshot};

#[derive(Parser, Debug, Clone)]
#[command(
    name = "rbtrfs-tray",
    version,
    about = "Tray icon for rbtrfs backups: status, progress, back up now"
)]
struct Args {
    /// Profiles to show (repeatable). By default every profile that has run, and
    /// the ones the daemon runs.
    #[arg(long = "profile")]
    profiles: Vec<String>,
    /// Also notify when a backup succeeds (failures always notify).
    #[arg(long)]
    notify_success: bool,
    /// Show the icon as overdue when the last good backup is older than this,
    /// unless the daemon's interval says otherwise (then twice the interval).
    #[arg(long, default_value = "1d", value_parser = parse_secs)]
    overdue: u64,
    /// The systemd service that runs a backup, for "Back up now" without a daemon.
    #[arg(long, default_value = "rbtrfs.service")]
    service: String,
    /// The systemd timer that schedules backups, for "next backup".
    #[arg(long, default_value = "rbtrfs.timer")]
    timer: String,
    /// The daemon's systemd unit, for "Show log".
    #[arg(long, default_value = "rbtrfs-daemon.service")]
    daemon_unit: String,
    /// Write the icons as PNG files into this directory and exit.
    #[arg(long, value_name = "DIR")]
    export_icons: Option<std::path::PathBuf>,
}

fn parse_secs(s: &str) -> Result<u64, String> {
    rbtrfs::config::parse_duration(s)
        .map(|d| d.as_secs())
        .map_err(|e| format!("{e:#}"))
}

struct RbtrfsTray {
    snap: Snapshot,
    args: Args,
    session: Option<Connection>,
}

impl RbtrfsTray {
    /// Run `f` off the D-Bus thread, so a slow action never freezes the menu.
    fn background(&self, f: impl FnOnce(&Args, Option<&Connection>) + Send + 'static) {
        let args = self.args.clone();
        let session = self.session.clone();
        std::thread::spawn(move || f(&args, session.as_ref()));
    }

    fn profile_names(&self) -> Vec<String> {
        self.snap
            .overviews
            .iter()
            .map(|o| o.profile.clone())
            .collect()
    }
}

impl Tray for RbtrfsTray {
    fn id(&self) -> String {
        "rbtrfs".into()
    }

    fn title(&self) -> String {
        "rbtrfs backups".into()
    }

    fn category(&self) -> Category {
        Category::SystemServices
    }

    /// Empty: the drawn cheese and butter ([`Tray::icon_pixmap`]) are the icon.
    fn icon_name(&self) -> String {
        String::new()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        pixmaps(self.snap.health(), self.snap.progress())
    }

    fn status(&self) -> Status {
        match self.snap.health() {
            Health::Error => Status::NeedsAttention,
            _ => Status::Active,
        }
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: "rbtrfs".into(),
            description: self.snap.lines().join("\n"),
            icon_pixmap: pixmaps(self.snap.health(), self.snap.progress()),
            ..Default::default()
        }
    }

    /// A left click shows the status as a notification.
    fn activate(&mut self, _x: i32, _y: i32) {
        let notice = Notice {
            summary: "rbtrfs".into(),
            body: self.snap.lines().join("\n"),
            urgent: false,
        };
        let icon = self.snap.health().icon();
        self.background(move |_, session| notify(session, &notice, icon));
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut items: Vec<MenuItem<Self>> = self
            .snap
            .lines()
            .into_iter()
            .map(|l| {
                StandardItem {
                    label: l.replace('_', "__"),
                    enabled: false,
                    ..Default::default()
                }
                .into()
            })
            .collect();
        items.push(MenuItem::Separator);

        let control = self.snap.control();
        let running = self.snap.is_running();
        let backup_label = match control {
            Control::NotAllowed => "Back up now (not allowed: see control_group)",
            _ => "Back up now",
        };
        let profiles = self.profile_names();
        let backup_item = |profile: Option<String>, label: String| -> MenuItem<Self> {
            StandardItem {
                label,
                icon_name: "backup".into(),
                enabled: control != Control::NotAllowed && !running,
                activate: Box::new(move |t: &mut Self| {
                    let profile = profile.clone();
                    let control = t.snap.control();
                    t.background(move |args, session| backup_now(args, session, control, profile));
                }),
                ..Default::default()
            }
            .into()
        };
        if profiles.len() > 1 && control == Control::Daemon {
            items.push(
                SubMenu {
                    label: backup_label.into(),
                    icon_name: "backup".into(),
                    submenu: std::iter::once(backup_item(None, "All profiles".into()))
                        .chain(
                            profiles
                                .iter()
                                .map(|p| backup_item(Some(p.clone()), p.clone())),
                        )
                        .collect(),
                    ..Default::default()
                }
                .into(),
            );
        } else {
            items.push(backup_item(None, backup_label.into()));
        }
        items.push(
            StandardItem {
                label: "Cancel running backup".into(),
                icon_name: "process-stop".into(),
                enabled: running && control != Control::NotAllowed,
                activate: Box::new(|t: &mut Self| {
                    let control = t.snap.control();
                    t.background(move |args, session| cancel(args, session, control));
                }),
                ..Default::default()
            }
            .into(),
        );

        let recent: Vec<MenuItem<Self>> = self
            .snap
            .overviews
            .iter()
            .flat_map(|o| o.recent.iter().map(move |r| (o, r)))
            .take(10)
            .map(|(o, r)| {
                let who = if profiles.len() > 1 {
                    format!("{} ", o.profile)
                } else {
                    String::new()
                };
                StandardItem {
                    label: format!(
                        "{who}{} {}",
                        r.command,
                        status::describe_record(r, self.snap.now)
                    )
                    .replace('_', "__"),
                    enabled: false,
                    ..Default::default()
                }
                .into()
            })
            .collect();
        if !recent.is_empty() {
            items.push(
                SubMenu {
                    label: "Recent runs".into(),
                    submenu: recent,
                    ..Default::default()
                }
                .into(),
            );
        }
        items.push(
            StandardItem {
                label: "Show log".into(),
                icon_name: "text-x-log".into(),
                activate: Box::new(|t: &mut Self| {
                    let unit = if t.snap.daemon.is_some() {
                        t.args.daemon_unit.clone()
                    } else {
                        t.args.service.clone()
                    };
                    t.background(move |_, session| show_log(&unit, session));
                }),
                ..Default::default()
            }
            .into(),
        );
        items.push(MenuItem::Separator);
        items.push(
            StandardItem {
                label: "Quit".into(),
                icon_name: "application-exit".into(),
                activate: Box::new(|_| std::process::exit(0)),
                ..Default::default()
            }
            .into(),
        );
        items
    }
}

fn backup_now(
    args: &Args,
    session: Option<&Connection>,
    control: Control,
    profile: Option<String>,
) {
    let result = match control {
        Control::Daemon => daemon_action(Request::BackupNow { profile }),
        Control::Systemctl => systemctl(&["start", "--no-block", &args.service]),
        Control::NotAllowed => return,
    };
    if let Err(e) = result {
        let n = Notice {
            summary: "Could not start a backup".into(),
            body: format!("{e:#}"),
            urgent: true,
        };
        notify(session, &n, "state-error");
    }
}

fn cancel(args: &Args, session: Option<&Connection>, control: Control) {
    let result = match control {
        Control::Daemon => daemon_action(Request::Cancel),
        // stopping the service signals rbtrfs, which still runs its post hooks
        Control::Systemctl => systemctl(&["stop", "--no-block", &args.service]),
        Control::NotAllowed => return,
    };
    if let Err(e) = result {
        let n = Notice {
            summary: "Could not cancel the backup".into(),
            body: format!("{e:#}"),
            urgent: true,
        };
        notify(session, &n, "state-error");
    }
}

fn daemon_action(req: Request) -> Result<()> {
    let r = proto::request(&req).context("asking the rbtrfs daemon")?;
    if !r.ok {
        anyhow::bail!(r.message.unwrap_or_else(|| "the daemon refused".into()));
    }
    Ok(())
}

fn systemctl(args: &[&str]) -> Result<()> {
    let out = Command::new("systemctl")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .context("running systemctl")?;
    if !out.status.success() {
        anyhow::bail!(
            "systemctl {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Open a terminal following the unit's journal.
fn show_log(unit: &str, session: Option<&Connection>) {
    let journal = ["journalctl", "--no-hostname", "-e", "-f", "-u", unit];
    let terminals: Vec<(String, Vec<&str>)> = std::env::var("TERMINAL")
        .ok()
        .map(|t| (t, vec!["-e"]))
        .into_iter()
        .chain([
            ("konsole".to_string(), vec!["-e"]),
            ("xdg-terminal-exec".to_string(), vec![]),
            ("gnome-terminal".to_string(), vec!["--"]),
            ("xterm".to_string(), vec!["-e"]),
        ])
        .collect();
    for (term, sep) in terminals {
        let started = Command::new(&term)
            .args(&sep)
            .args(journal)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if started.is_ok() {
            return;
        }
    }
    let n = Notice {
        summary: "No terminal found".into(),
        body: format!("Run: {}", journal.join(" ")),
        urgent: false,
    };
    notify(session, &n, "dialog-information");
}

/// Show a desktop notification (org.freedesktop.Notifications).
fn notify(session: Option<&Connection>, n: &Notice, icon: &str) {
    let Some(conn) = session else {
        eprintln!("rbtrfs-tray: {}: {}", n.summary, n.body);
        return;
    };
    let mut hints: HashMap<&str, zbus::zvariant::Value> = HashMap::new();
    hints.insert(
        "urgency",
        zbus::zvariant::Value::U8(if n.urgent { 2 } else { 1 }),
    );
    hints.insert("desktop-entry", zbus::zvariant::Value::from("rbtrfs-tray"));
    let actions: Vec<&str> = Vec::new();
    let timeout: i32 = if n.urgent { 0 } else { -1 }; // 0: until dismissed
    let r = conn.call_method(
        Some("org.freedesktop.Notifications"),
        "/org/freedesktop/Notifications",
        Some("org.freedesktop.Notifications"),
        "Notify",
        &(
            "rbtrfs",
            0u32,
            icon,
            n.summary.as_str(),
            n.body.as_str(),
            actions,
            hints,
            timeout,
        ),
    );
    if let Err(e) = r {
        eprintln!(
            "rbtrfs-tray: notification failed ({e}): {}: {}",
            n.summary, n.body
        );
    }
}

fn pixmaps(health: Health, progress: Option<f32>) -> Vec<ksni::Icon> {
    // whole percents, so the picture changes only when the bar visibly moves
    let progress = progress.map(|p| (p * 100.0).floor() / 100.0);
    rbtrfs::trayicons::SIZES
        .iter()
        .map(|&n| ksni::Icon {
            width: n as i32,
            height: n as i32,
            data: rbtrfs::trayicons::icon(health, progress, n),
        })
        .collect()
}

fn export_icons(dir: &std::path::Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let states = [
        ("ok", Health::Ok, None),
        ("unknown", Health::Unknown, None),
        ("running", Health::Running, None),
        ("running-40", Health::Running, Some(0.4)),
        ("warning", Health::Warning, None),
        ("error", Health::Error, None),
    ];
    for (name, health, progress) in states {
        for n in [22u32, 64, 256] {
            let path = dir.join(format!("rbtrfs-{name}-{n}.png"));
            let img = rbtrfs::trayicons::icon(health, progress, n);
            std::fs::write(&path, rbtrfs::trayicons::png(&img, n))
                .with_context(|| format!("writing {}", path.display()))?;
        }
    }
    println!("wrote icons to {}", dir.display());
    Ok(())
}

/// systemd's escaping of a unit name in an object path: `rbtrfs.timer` ->
/// `rbtrfs_2etimer`.
fn unit_path(unit: &str) -> String {
    let mut out = String::from("/org/freedesktop/systemd1/unit/");
    for b in unit.bytes() {
        if b.is_ascii_alphanumeric() {
            out.push(b as char);
        } else {
            out.push_str(&format!("_{b:02x}"));
        }
    }
    out
}

/// The timer's next run (unix seconds), if it is loaded and active.
fn timer_next(system: Option<&Connection>, timer: &str) -> Option<u64> {
    let conn = system?;
    let get = |iface: &str, prop: &str| -> Option<zbus::zvariant::OwnedValue> {
        let reply = conn
            .call_method(
                Some("org.freedesktop.systemd1"),
                unit_path(timer).as_str(),
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(iface, prop),
            )
            .ok()?;
        reply
            .body()
            .deserialize::<zbus::zvariant::OwnedValue>()
            .ok()
    };
    let state: String = get("org.freedesktop.systemd1.Unit", "ActiveState")?
        .try_into()
        .ok()?;
    if state != "active" {
        return None;
    }
    let usec: u64 = get("org.freedesktop.systemd1.Timer", "NextElapseUSecRealtime")?
        .try_into()
        .ok()?;
    (usec > 0).then_some(usec / 1_000_000)
}

fn gather(args: &Args, system: Option<&Connection>) -> Snapshot {
    let daemon = proto::request(&Request::Status).ok().and_then(|r| r.daemon);
    let mut profiles = args.profiles.clone();
    if profiles.is_empty() {
        profiles = status::known_profiles();
        for p in daemon.iter().flat_map(|d| d.profiles.iter()) {
            if !profiles.contains(&p.profile) {
                profiles.push(p.profile.clone());
            }
        }
        profiles.sort();
    }
    let overviews: Vec<Overview> = profiles
        .iter()
        .map(|p| {
            Overview::load(p).unwrap_or_else(|e| {
                eprintln!("rbtrfs-tray: {p}: {e:#}");
                Overview {
                    profile: p.clone(),
                    ..Overview::default()
                }
            })
        })
        .collect();
    // The timer matters only when the daemon does not schedule.
    let timer_next = match daemon.as_ref().and_then(|d| d.interval_secs) {
        Some(_) => None,
        None => timer_next(system, &args.timer),
    };
    Snapshot {
        overdue_after: Snapshot::overdue_threshold(daemon.as_ref(), args.overdue),
        overviews,
        daemon,
        timer_next,
        now: rbtrfs::runid::now_unix(),
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    if let Some(dir) = &args.export_icons {
        return export_icons(dir);
    }
    let session = Connection::session()
        .map_err(|e| eprintln!("rbtrfs-tray: no session bus, notifications are off: {e}"))
        .ok();
    let system = Connection::system()
        .map_err(|e| eprintln!("rbtrfs-tray: no system bus, the timer is not shown: {e}"))
        .ok();

    let mut prev = Snapshot::default();
    let first = gather(&args, system.as_ref());
    let tray = RbtrfsTray {
        snap: first.clone(),
        args: args.clone(),
        session: session.clone(),
    };
    let handle = tray
        .spawn()
        .context("starting the tray icon (is a StatusNotifierItem host running?)")?;
    let mut cur = first;
    loop {
        for n in traymodel::notices(&prev, &cur, args.notify_success) {
            let icon = if n.urgent {
                "dialog-error"
            } else {
                "dialog-information"
            };
            notify(session.as_ref(), &n, icon);
        }
        prev = cur;
        // fast while a backup runs, to show its progress
        std::thread::sleep(if prev.is_running() {
            Duration::from_secs(1)
        } else {
            Duration::from_secs(5)
        });
        cur = gather(&args, system.as_ref());
        let snap = cur.clone();
        if handle.update(move |t| t.snap = snap).is_none() {
            return Ok(()); // the tray service has shut down
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn unit_names_are_escaped_like_systemd() {
        assert_eq!(
            super::unit_path("rbtrfs.timer"),
            "/org/freedesktop/systemd1/unit/rbtrfs_2etimer"
        );
        assert_eq!(
            super::unit_path("rbtrfs-daemon.service"),
            "/org/freedesktop/systemd1/unit/rbtrfs_2ddaemon_2eservice"
        );
    }
}
