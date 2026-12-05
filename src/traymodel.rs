//! What the tray icon shows, worked out from the status files, the daemon's answer
//! and the systemd timer. Pure functions, so they are tested without a desktop; the
//! `rbtrfs-tray` binary (feature `tray`) only adds the D-Bus side.

use crate::daemon::proto::DaemonStatus;
use crate::status::{self, Outcome, Overview};

/// Everything the tray knows at one moment.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub overviews: Vec<Overview>,
    /// `None`: no daemon answered.
    pub daemon: Option<DaemonStatus>,
    /// The systemd timer's next run (unix seconds), if one is active.
    pub timer_next: Option<u64>,
    /// A backup older than this many seconds is overdue.
    pub overdue_after: u64,
    pub now: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Health {
    /// Nothing recorded yet.
    Unknown,
    Ok,
    Running,
    /// The last backup saved a snapshot but some files vanished.
    Warning,
    /// The last backup failed or was interrupted, or the last good one is too old.
    Error,
}

impl Health {
    /// Icon names from the freedesktop/Breeze theme.
    pub fn icon(self) -> &'static str {
        match self {
            Health::Unknown => "state-offline",
            Health::Ok => "state-ok",
            Health::Running => "state-sync",
            Health::Warning => "state-warning",
            Health::Error => "state-error",
        }
    }
}

impl Snapshot {
    /// The overdue threshold to use: twice the daemon's interval when it has one.
    pub fn overdue_threshold(daemon: Option<&DaemonStatus>, fallback: u64) -> u64 {
        daemon
            .and_then(|d| d.interval_secs)
            .map_or(fallback, |i| i.saturating_mul(2))
    }

    fn profile_health(&self, o: &Overview) -> Health {
        if o.running.is_some() {
            return Health::Running;
        }
        let Some(last) = &o.last_backup else {
            return Health::Unknown;
        };
        let overdue = o
            .last_success_at
            .is_none_or(|t| self.now.saturating_sub(t) > self.overdue_after);
        match last.outcome {
            Outcome::Failed | Outcome::Interrupted => Health::Error,
            _ if overdue => Health::Error,
            Outcome::Partial => Health::Warning,
            Outcome::Success => Health::Ok,
        }
    }

    /// The icon's state: a running backup wins, then the worst profile.
    pub fn health(&self) -> Health {
        let all: Vec<Health> = self
            .overviews
            .iter()
            .map(|o| self.profile_health(o))
            .collect();
        if all.contains(&Health::Running) {
            return Health::Running;
        }
        all.into_iter().max().unwrap_or(Health::Unknown)
    }

    /// When `profile` is next backed up, and by what.
    pub fn next_run(&self, profile: &str) -> Option<(u64, &'static str)> {
        let from_daemon = self
            .daemon
            .as_ref()
            .and_then(|d| d.profiles.iter().find(|p| p.profile == profile))
            .and_then(|p| p.next_run);
        match (from_daemon, self.timer_next) {
            (Some(t), _) => Some((t, "daemon")),
            (None, Some(t)) => Some((t, "timer")),
            (None, None) => None,
        }
    }

    /// One line per profile, for the tooltip and the menu.
    pub fn lines(&self) -> Vec<String> {
        let many = self.overviews.len() > 1;
        let mut out = Vec::new();
        for o in &self.overviews {
            let prefix = if many {
                format!("{}: ", o.profile)
            } else {
                String::new()
            };
            if let Some(s) = &o.running {
                let what = if s.command == "forget" {
                    format!("forget: {}", status::describe_running(s))
                } else {
                    status::describe_running(s)
                };
                out.push(format!(
                    "{prefix}{what} ({})",
                    status::duration(self.now.saturating_sub(s.started_at))
                ));
            } else {
                match &o.last_backup {
                    Some(r) => out.push(format!(
                        "{prefix}last backup {}",
                        status::describe_record(r, self.now)
                    )),
                    None => out.push(format!("{prefix}no backup recorded yet")),
                }
                if let (Some(t), Some(r)) = (o.last_success_at, &o.last_backup) {
                    if r.finished_at != t {
                        out.push(format!(
                            "{prefix}last good backup {} ago",
                            status::duration(self.now.saturating_sub(t))
                        ));
                    }
                }
            }
            // while a backup runs, the next one is counted from its end
            if let Some((t, by)) = self.next_run(&o.profile).filter(|_| o.running.is_none()) {
                out.push(match t.checked_sub(self.now) {
                    Some(left) if left > 0 => {
                        format!("{prefix}next backup in {} ({by})", status::duration(left))
                    }
                    _ => format!("{prefix}next backup due now ({by})"),
                });
            }
        }
        if out.is_empty() {
            out.push("no backup recorded yet".into());
        }
        out
    }

    /// May "Back up now" and "Cancel" be offered?
    pub fn control(&self) -> Control {
        match &self.daemon {
            Some(d) if d.may_control => Control::Daemon,
            Some(_) => Control::NotAllowed,
            None => Control::Systemctl,
        }
    }

    /// How far the running backup is (0..1), when its size is known.
    pub fn progress(&self) -> Option<f32> {
        let t = self
            .overviews
            .iter()
            .find_map(|o| o.running.as_ref()?.task.as_ref())?;
        let total = t.total.filter(|&n| n > 0)?;
        (t.kind == status::TaskKind::Bytes).then(|| t.done.min(total) as f32 / total as f32)
    }

    pub fn is_running(&self) -> bool {
        self.overviews.iter().any(|o| o.running.is_some())
    }
}

/// How the tray starts and cancels backups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    /// Through the daemon's socket.
    Daemon,
    /// A daemon runs but this user is not in its `control_group`.
    NotAllowed,
    /// No daemon: `systemctl start` the backup service (polkit asks).
    Systemctl,
}

/// A desktop notification to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub summary: String,
    pub body: String,
    pub urgent: bool,
}

/// Runs that finished between `prev` and `cur` and deserve a notification:
/// failures and partial backups always, successes if `notify_success`.
pub fn notices(prev: &Snapshot, cur: &Snapshot, notify_success: bool) -> Vec<Notice> {
    let mut out = Vec::new();
    for o in &cur.overviews {
        let seen = prev
            .overviews
            .iter()
            .find(|p| p.profile == o.profile)
            .and_then(|p| p.recent.first())
            .map(|r| (r.finished_at, r.started_at));
        // newest first; stop at the newest one seen before
        for r in &o.recent {
            if Some((r.finished_at, r.started_at)) == seen {
                break;
            }
            if seen.is_none() && prev.overviews.is_empty() {
                break; // the first look: old runs are not news
            }
            let (summary, urgent) = match r.outcome {
                Outcome::Success if notify_success => ("Backup finished", false),
                Outcome::Success => continue,
                Outcome::Partial => ("Backup finished with warnings", false),
                Outcome::Failed => ("Backup failed", true),
                Outcome::Interrupted => ("Backup interrupted", true),
            };
            let summary = if r.command == "forget" {
                summary.replace("Backup", "Forget")
            } else {
                summary.to_string()
            };
            out.push(Notice {
                summary: format!("{summary} ({})", o.profile),
                body: status::describe_record(r, cur.now),
                urgent,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::proto::ProfileSchedule;
    use crate::status::{Record, Status};

    const H: u64 = 3600;

    fn rec(command: &str, outcome: Outcome, finished_at: u64) -> Record {
        Record {
            version: 1,
            profile: "default".into(),
            command: command.into(),
            run_id: None,
            started_at: finished_at - 40,
            finished_at,
            outcome,
            exit_code: None,
            error: None,
            warnings: 0,
            summary: None,
            started_by: None,
        }
    }

    fn snap(history: Vec<Record>, running: bool, now: u64) -> Snapshot {
        let status = running.then(|| Status {
            pid: 1,
            command: "backup".into(),
            started_at: now - 30,
            ..Status::default()
        });
        Snapshot {
            overviews: vec![Overview::from_parts("default", status, history, |_| true)],
            daemon: None,
            timer_next: None,
            overdue_after: 2 * H,
            now,
        }
    }

    #[test]
    fn health_follows_the_last_backup() {
        let now = 100 * H;
        assert_eq!(snap(vec![], false, now).health(), Health::Unknown);
        assert_eq!(
            snap(vec![rec("backup", Outcome::Success, now - 60)], false, now).health(),
            Health::Ok
        );
        assert_eq!(
            snap(vec![rec("backup", Outcome::Partial, now - 60)], false, now).health(),
            Health::Warning
        );
        assert_eq!(
            snap(vec![rec("backup", Outcome::Failed, now - 60)], false, now).health(),
            Health::Error
        );
        // a failed forget does not make the backup look bad
        assert_eq!(
            snap(
                vec![
                    rec("backup", Outcome::Success, now - 60),
                    rec("forget", Outcome::Failed, now - 30)
                ],
                false,
                now
            )
            .health(),
            Health::Ok
        );
        assert_eq!(
            snap(vec![rec("backup", Outcome::Failed, now - 60)], true, now).health(),
            Health::Running
        );
    }

    #[test]
    fn an_old_backup_is_overdue() {
        let now = 100 * H;
        let s = snap(
            vec![rec("backup", Outcome::Success, now - 3 * H)],
            false,
            now,
        );
        assert_eq!(s.health(), Health::Error);
    }

    #[test]
    fn the_overdue_threshold_is_twice_the_daemon_interval() {
        let d = DaemonStatus {
            interval_secs: Some(H),
            ..DaemonStatus::default()
        };
        assert_eq!(Snapshot::overdue_threshold(Some(&d), 86400), 2 * H);
        assert_eq!(Snapshot::overdue_threshold(None, 86400), 86400);
    }

    #[test]
    fn lines_describe_the_last_and_next_backup() {
        let now = 100 * H;
        let mut s = snap(vec![rec("backup", Outcome::Success, now - 840)], false, now);
        s.timer_next = Some(now + 42 * 60);
        assert_eq!(
            s.lines(),
            [
                "last backup succeeded 14m 0s ago (took 40s)",
                "next backup in 42m 0s (timer)"
            ]
        );
        // the daemon's schedule wins over the timer
        s.daemon = Some(DaemonStatus {
            profiles: vec![ProfileSchedule {
                profile: "default".into(),
                next_run: Some(now + 60),
            }],
            ..DaemonStatus::default()
        });
        assert_eq!(s.lines()[1], "next backup in 1m 0s (daemon)");
    }

    #[test]
    fn no_next_backup_is_shown_while_one_runs() {
        let now = 100 * H;
        let mut s = snap(vec![], true, now);
        s.timer_next = Some(now);
        assert!(
            s.lines().iter().all(|l| !l.contains("next backup")),
            "{:?}",
            s.lines()
        );
    }

    #[test]
    fn control_depends_on_the_daemon() {
        let mut s = snap(vec![], false, 0);
        assert_eq!(s.control(), Control::Systemctl);
        s.daemon = Some(DaemonStatus::default());
        assert_eq!(s.control(), Control::NotAllowed);
        s.daemon.as_mut().unwrap().may_control = true;
        assert_eq!(s.control(), Control::Daemon);
    }

    #[test]
    fn only_new_finished_runs_are_announced() {
        let now = 100 * H;
        let old = vec![rec("backup", Outcome::Failed, now - H)];
        // first look: history is not news
        let first = snap(old.clone(), false, now);
        assert!(notices(&Snapshot::default(), &first, true).is_empty());

        // a new success: quiet unless asked for
        let mut h = old.clone();
        h.push(rec("backup", Outcome::Success, now - 10));
        let next = snap(h.clone(), false, now);
        assert!(notices(&first, &next, false).is_empty());
        assert_eq!(notices(&first, &next, true).len(), 1);

        // a new failure is always announced, once
        h.push(rec("backup", Outcome::Failed, now - 5));
        let failed = snap(h, false, now);
        let n = notices(&next, &failed, false);
        assert_eq!(n.len(), 1);
        assert!(n[0].urgent);
        assert_eq!(n[0].summary, "Backup failed (default)");
        assert!(notices(&failed, &failed, false).is_empty());
    }
}
