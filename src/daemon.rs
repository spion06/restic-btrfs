//! `rbtrfs daemon`: a long-running root service that starts backups and answers the
//! tray icon.
//!
//! The daemon never backs up by itself. It starts `rbtrfs backup` (and then
//! `rbtrfs forget --prune`) as child processes, which take exactly the path a run
//! from a shell or a systemd timer takes: mount namespace, priority, deferred
//! signals, run lock, exit codes, and the status files of [`crate::status`]. The
//! daemon holds no lock and keeps no state of its own. When the next backup is due,
//! and whether a `forget` still has to follow a backup, comes from the run history,
//! so a backup started from a shell or a timer also counts, and a restart loses
//! nothing.
//!
//! Crashes: under systemd each run gets a transient scope of its own
//! (`rbtrfs-backup-<profile>.scope`), outside the daemon's cgroup, so a daemon that
//! crashes or is restarted does not take a running backup down with it. The next
//! daemon finds the run through its status file, reports it as running, waits for
//! it (or cancels it on request) and then runs the forget it owes. A run that died
//! meanwhile is recorded as interrupted and retried after `retry_after`.
//!
//! The schedule is optional. Without `interval` the daemon only serves its socket,
//! and a systemd timer can keep scheduling.
//!
//! The control socket (`/run/rbtrfs-status/control.sock`) takes one JSON request
//! per connection and answers with one JSON line ([`proto`]). Anyone may ask for
//! the status. Starting and cancelling backups is for root and the members of
//! `control_group`, checked with the peer's credentials (`SO_PEERCRED`).

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Read as _, Write as _};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result};
use nix::sys::signal::{sigaction, SaFlags, SigAction, SigHandler, SigSet, Signal};

use crate::config::{Config, DaemonConfig};
use crate::runid::now_unix;
use crate::status::{self, Outcome, Record};

/// The wire format of the control socket, shared with the tray.
pub mod proto {
    use std::io::{BufRead, BufReader, Write as _};
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::time::Duration;

    use anyhow::{bail, Context, Result};
    use serde::{Deserialize, Serialize};

    pub fn socket_path() -> PathBuf {
        crate::status::status_dir().join("control.sock")
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(tag = "cmd", rename_all = "snake_case")]
    pub enum Request {
        /// Anyone may ask.
        Status,
        /// Back up one profile, or every profile the daemon runs.
        BackupNow {
            #[serde(default)]
            profile: Option<String>,
        },
        /// Stop the running backup or forget (its post-hooks still run).
        Cancel,
    }

    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Response {
        pub ok: bool,
        #[serde(default)]
        pub message: Option<String>,
        #[serde(default)]
        pub daemon: Option<DaemonStatus>,
    }

    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
    pub struct DaemonStatus {
        pub version: String,
        pub pid: u32,
        /// Seconds between backups; `None` when the daemon does not schedule.
        pub interval_secs: Option<u64>,
        pub profiles: Vec<ProfileSchedule>,
        /// The child the daemon is running, if any.
        pub running: Option<ChildInfo>,
        /// Profiles waiting for their turn.
        pub queued: Vec<String>,
        /// May the asking user start and cancel backups?
        pub may_control: bool,
    }

    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ProfileSchedule {
        pub profile: String,
        /// Unix seconds; `None` when the daemon does not schedule.
        pub next_run: Option<u64>,
    }

    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ChildInfo {
        pub profile: String,
        /// `backup` or `forget`.
        pub command: String,
        pub pid: u32,
        pub started_at: u64,
        /// Not started by this daemon: a run from a timer or a shell, or one a
        /// previous daemon started before it crashed or was restarted.
        #[serde(default)]
        pub external: bool,
    }

    /// Send one request to the daemon. An error means it is not running (or not
    /// answering).
    pub fn request(req: &Request) -> Result<Response> {
        let path = socket_path();
        let mut stream = UnixStream::connect(&path)
            .with_context(|| format!("connecting to {}", path.display()))?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        let mut line = serde_json::to_string(req)?;
        line.push('\n');
        stream.write_all(line.as_bytes())?;
        let mut answer = String::new();
        BufReader::new(stream).read_line(&mut answer)?;
        if answer.is_empty() {
            bail!("the daemon closed the connection without answering");
        }
        serde_json::from_str(&answer).context("parsing the daemon's answer")
    }
}

use proto::{ChildInfo, DaemonStatus, ProfileSchedule, Request, Response};

/// When `profile` is next due: `interval` after its last backup finished, or
/// `retry` (if sooner) after one that failed; never before `not_before`. A profile
/// with no recorded backup is due at `not_before`.
pub fn next_due(last: Option<&Record>, interval: u64, retry: u64, not_before: u64) -> u64 {
    let due = match last {
        None => 0,
        Some(r) => {
            let wait = match r.outcome {
                Outcome::Success | Outcome::Partial => interval,
                Outcome::Failed | Outcome::Interrupted => retry.min(interval),
            };
            r.finished_at.saturating_add(wait)
        }
    };
    due.max(not_before)
}

/// Does `profile` still need the `forget --prune` that follows a daemon backup? Yes
/// when the newest run in its history is a backup the daemon started that saved a
/// snapshot, after the last `cancel`. Worked out from the history rather than kept
/// in memory, so a daemon that crashed or was restarted between the two still runs
/// it.
pub fn forget_owed(history: &[Record], cancelled_at: u64) -> bool {
    history.last().is_some_and(|r| {
        r.command == "backup"
            && r.started_by.as_deref() == Some(STARTED_BY)
            && matches!(r.outcome, Outcome::Success | Outcome::Partial)
            && r.finished_at > cancelled_at
    })
}

/// Recorded as `started_by` on runs the daemon starts (`RBTRFS_STARTED_BY`).
const STARTED_BY: &str = "daemon";

/// A systemd unit name for a run: `rbtrfs-backup-home.scope`.
fn scope_name(command: &str, profile: &str) -> String {
    let safe: String = profile
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("rbtrfs-{command}-{safe}.scope")
}

/// Can runs go into scopes of their own? Needs systemd and root.
fn scopes_available() -> bool {
    crate::is_root() && Path::new("/run/systemd/system").exists()
}

/// May a peer with these credentials start and cancel backups?
pub fn may_control(uid: u32, gid: u32, group: Option<&str>) -> bool {
    if uid == 0 {
        return true;
    }
    let Some(group) = group else { return false };
    let Ok(Some(g)) = nix::unistd::Group::from_name(group) else {
        return false;
    };
    let name = nix::unistd::User::from_uid(uid.into())
        .ok()
        .flatten()
        .map(|u| u.name);
    is_member(gid, name.as_deref(), g.gid.as_raw(), &g.mem)
}

/// Is a user (primary group `gid`, login `name`) in group `group_gid` with
/// secondary `members`?
fn is_member(gid: u32, name: Option<&str>, group_gid: u32, members: &[String]) -> bool {
    gid == group_gid || name.is_some_and(|n| members.iter().any(|m| m == n))
}

static STOP: AtomicBool = AtomicBool::new(false);
static RELOAD: AtomicBool = AtomicBool::new(false);

extern "C" fn on_stop(_: i32) {
    STOP.store(true, Ordering::SeqCst);
}
extern "C" fn on_reload(_: i32) {
    RELOAD.store(true, Ordering::SeqCst);
}

fn install_signals() -> Result<()> {
    for (sig, handler) in [
        (Signal::SIGTERM, on_stop as extern "C" fn(i32)),
        (Signal::SIGINT, on_stop),
        (Signal::SIGHUP, on_reload),
    ] {
        let action = SigAction::new(
            SigHandler::Handler(handler),
            SaFlags::SA_RESTART,
            SigSet::empty(),
        );
        // SAFETY: the handlers only store to atomics, which is async-signal-safe.
        unsafe { sigaction(sig, &action) }.with_context(|| format!("installing {sig} handler"))?;
    }
    Ok(())
}

macro_rules! log {
    ($($arg:tt)*) => { println!("rbtrfs daemon: {}", format!($($arg)*)) };
}

/// What the main loop gets from the socket thread.
struct Msg {
    req: Request,
    peer: Option<(u32, u32)>,
    reply: mpsc::Sender<Response>,
}

struct Running {
    info: ChildInfo,
    child: Child,
}

/// Settings checked once, at start and on reload.
struct Settings {
    cfg: Config,
    daemon: DaemonConfig,
    interval: Option<u64>,
    retry: u64,
}

impl Settings {
    fn load(path: &Path) -> Result<Self> {
        let cfg = Config::load(path)?;
        let daemon = cfg.daemon.clone().unwrap_or_default();
        // profiles named by default must exist too
        for p in &daemon.profiles {
            cfg.profile(p).context("[daemon] profiles")?;
        }
        Ok(Self {
            interval: daemon.interval()?.map(|d| d.as_secs()),
            retry: daemon.retry_after()?.as_secs(),
            daemon,
            cfg,
        })
    }
}

struct Daemon {
    config_path: PathBuf,
    exe: PathBuf,
    settings: Settings,
    /// No scheduled run before this (start-up delay).
    not_before: u64,
    /// Per profile: the run lock was busy, try again after this.
    busy_until: BTreeMap<String, u64>,
    queue: VecDeque<String>,
    /// A `cancel` also drops the forget owed for backups that finished before it.
    cancelled_at: u64,
    running: Option<Running>,
    /// Profiles whose leftover run was already reported, so it is logged once.
    adopted: Vec<(String, u32)>,
}

/// The program to start for runs: this one. After an upgrade replaced the file,
/// `/proc/self/exe` ends in " (deleted)"; the new file at the same path is meant.
fn own_exe() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("finding the rbtrfs executable")?;
    let s = exe.to_string_lossy();
    Ok(match s.strip_suffix(" (deleted)") {
        Some(p) => PathBuf::from(p),
        None => exe,
    })
}

pub fn run(config_path: &Path) -> Result<()> {
    let settings = Settings::load(config_path)?;
    install_signals()?;

    let dir = status::status_dir();
    std::fs::DirBuilder::new()
        .recursive(true)
        .create(&dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))
        .with_context(|| format!("setting the mode of {}", dir.display()))?;
    let sock = proto::socket_path();
    if UnixStream::connect(&sock).is_ok() {
        anyhow::bail!("another rbtrfs daemon is answering on {}", sock.display());
    }
    let _ = std::fs::remove_file(&sock);
    let listener =
        UnixListener::bind(&sock).with_context(|| format!("listening on {}", sock.display()))?;
    // Anyone may connect; what they may do is checked per request.
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o666))?;

    let (tx, rx) = mpsc::channel::<Msg>();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            serve(stream, &tx);
        }
    });

    let now = now_unix();
    let mut d = Daemon {
        config_path: config_path.to_path_buf(),
        exe: own_exe()?,
        not_before: now + settings.daemon.startup_delay()?.as_secs(),
        settings,
        busy_until: BTreeMap::new(),
        queue: VecDeque::new(),
        cancelled_at: 0,
        running: None,
        adopted: Vec::new(),
    };
    d.announce();

    let result = d.main_loop(&rx);
    let _ = std::fs::remove_file(&sock);
    result
}

/// Read one request from a connection, hand it to the main loop, write the answer.
fn serve(stream: UnixStream, tx: &mpsc::Sender<Msg>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let peer = nix::sys::socket::getsockopt(&stream, nix::sys::socket::sockopt::PeerCredentials)
        .ok()
        .map(|c| (c.uid(), c.gid()));
    let mut line = String::new();
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    if BufReader::new((&stream).take(64 * 1024))
        .read_line(&mut line)
        .is_err()
    {
        return;
    }
    let answer = match serde_json::from_str::<Request>(&line) {
        Ok(req) => {
            let (reply, answer) = mpsc::channel();
            if tx.send(Msg { req, peer, reply }).is_err() {
                return;
            }
            answer
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or(Response {
                    ok: false,
                    message: Some("the daemon did not answer in time".into()),
                    daemon: None,
                })
        }
        Err(e) => Response {
            ok: false,
            message: Some(format!("bad request: {e}")),
            daemon: None,
        },
    };
    if let Ok(mut s) = serde_json::to_string(&answer) {
        s.push('\n');
        let _ = writer.write_all(s.as_bytes());
    }
}

impl Daemon {
    fn announce(&self) {
        let s = &self.settings;
        match s.interval {
            Some(i) => {
                log!(
                    "backing up {} every {}{}",
                    s.daemon.profiles.join(", "),
                    status::duration(i),
                    if s.daemon.forget {
                        ", then forget --prune"
                    } else {
                        ""
                    }
                );
                if timer_is_active() {
                    log!(
                        "warning: rbtrfs.timer is active too; runs that collide are retried, \
                         but you probably want only one scheduler (systemctl disable --now rbtrfs.timer)"
                    );
                }
            }
            None => log!("no interval set: backups run only when asked for (or from a timer)"),
        }
    }

    fn main_loop(&mut self, rx: &mpsc::Receiver<Msg>) -> Result<()> {
        loop {
            if STOP.load(Ordering::SeqCst) {
                self.leave_child();
                log!("stopped");
                return Ok(());
            }
            if RELOAD.swap(false, Ordering::SeqCst) {
                match Settings::load(&self.config_path) {
                    Ok(s) => {
                        self.settings = s;
                        log!("reloaded {}", self.config_path.display());
                        self.announce();
                    }
                    Err(e) => log!("error: reload failed, keeping the old settings: {e:#}"),
                }
            }
            self.reap_child();
            if self.running.is_none() {
                self.start_next();
            }
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(msg) => {
                    let answer = self.handle(msg.req, msg.peer);
                    let _ = msg.reply.send(answer);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    anyhow::bail!("the control socket stopped accepting connections")
                }
            }
        }
    }

    fn last_backup(profile: &str) -> Option<Record> {
        status::read_history(profile)
            .unwrap_or_default()
            .into_iter()
            .rev()
            .find(|r| r.command == "backup")
    }

    fn next_run(&self, profile: &str) -> Option<u64> {
        let interval = self.settings.interval?;
        let not_before = self
            .not_before
            .max(self.busy_until.get(profile).copied().unwrap_or(0));
        Some(next_due(
            Self::last_backup(profile).as_ref(),
            interval,
            self.settings.retry,
            not_before,
        ))
    }

    /// Start whatever is next: an owed forget, a requested backup, a due backup.
    fn start_next(&mut self) {
        let now = now_unix();
        if self.external_run().is_some() {
            return; // a run the daemon did not start holds the lock; wait for it
        }
        if self.settings.daemon.forget {
            let owed = self.settings.daemon.profiles.iter().find(|p| {
                forget_owed(
                    &status::read_history(p).unwrap_or_default(),
                    self.cancelled_at,
                )
            });
            if let Some(p) = owed.cloned() {
                if !crate::lock::is_held() {
                    self.spawn(&p, "forget");
                }
                return;
            }
        }
        // Requested backups first; they stay queued until they can start.
        let (profile, requested) = match self.queue.front() {
            Some(p) => (p.clone(), true),
            None => {
                let due = self
                    .settings
                    .daemon
                    .profiles
                    .iter()
                    .find(|p| self.next_run(p).is_some_and(|t| t <= now))
                    .cloned();
                match due {
                    Some(p) => (p, false),
                    None => return,
                }
            }
        };
        if self.busy_until.get(&profile).is_some_and(|&t| t > now) {
            return;
        }
        if crate::lock::is_held() {
            // a run from a timer or a shell; try again in a minute
            log!("{profile}: another rbtrfs run is in progress; trying again in 1m");
            self.busy_until.insert(profile, now + 60);
            return;
        }
        if requested {
            self.queue.pop_front();
        }
        self.busy_until.remove(&profile);
        self.spawn(&profile, "backup");
    }

    /// Start `rbtrfs <command> --profile <profile>`. Under systemd it gets a scope
    /// of its own (`systemd-run --scope`, which keeps the pid), outside the daemon's
    /// cgroup: if the daemon crashes or is restarted, systemd does not kill the run
    /// with it (possibly between a pre and a post hook), and the profile's
    /// `cpu_weight` and `io_weight` apply to it.
    fn spawn(&mut self, profile: &str, command: &str) {
        let mut cmd = if scopes_available() {
            let mut c = std::process::Command::new("systemd-run");
            c.args(["--scope", "--quiet", "--collect", "--unit"])
                .arg(scope_name(command, profile))
                .arg(format!("--description=rbtrfs {command} ({profile})"));
            if let Ok(p) = self.settings.cfg.profile(profile) {
                if p.cpu_weight > 0 {
                    c.arg("-p").arg(format!("CPUWeight={}", p.cpu_weight));
                }
                if p.io_weight > 0 {
                    c.arg("-p").arg(format!("IOWeight={}", p.io_weight));
                }
            }
            c.arg("--").arg(&self.exe);
            // the run is in its scope already: it must not wrap itself again
            c.env("RBTRFS_IN_SCOPE", "1");
            c
        } else {
            std::process::Command::new(&self.exe)
        };
        cmd.arg("--config")
            .arg(&self.config_path)
            .arg(command)
            .args(["--profile", profile])
            .env("RBTRFS_STARTED_BY", STARTED_BY)
            .stdin(Stdio::null());
        if command == "forget" {
            cmd.arg("--prune");
        }
        match cmd.spawn() {
            Ok(child) => {
                log!("{profile}: started {command} (pid {})", child.id());
                self.running = Some(Running {
                    info: ChildInfo {
                        profile: profile.to_string(),
                        command: command.to_string(),
                        pid: child.id(),
                        started_at: now_unix(),
                        external: false,
                    },
                    child,
                });
            }
            Err(e) => log!("error: {profile}: could not start {command}: {e}"),
        }
    }

    fn reap_child(&mut self) {
        let Some(r) = self.running.as_mut() else {
            return;
        };
        let status = match r.child.try_wait() {
            Ok(Some(s)) => s,
            Ok(None) => return,
            Err(e) => {
                log!("error: waiting for pid {}: {e}", r.info.pid);
                return;
            }
        };
        let r = self.running.take().expect("checked above");
        let (profile, command) = (&r.info.profile, &r.info.command);
        match status.code() {
            Some(0) => log!("{profile}: {command} succeeded"),
            Some(3) => log!("{profile}: {command} completed; some files vanished while read"),
            Some(c) => log!("{profile}: {command} failed (exit {c})"),
            None => log!("{profile}: {command} was killed ({status})"),
        }
        // A child that died before writing its final status: record it now.
        if let Err(e) = status::reap_stale(profile) {
            log!("warning: {profile}: {e:#}");
        }
        // an owed forget is found in the history by start_next
    }

    /// A run of one of the daemon's profiles that the daemon did not start: from a
    /// timer or a shell, or left by a previous daemon. Reports a leftover once, and
    /// records it as interrupted once its process is gone.
    fn external_run(&mut self) -> Option<ChildInfo> {
        if self.running.is_some() {
            return None;
        }
        for p in &self.settings.daemon.profiles {
            let Ok(Some(s)) = status::read_status(p) else {
                continue;
            };
            if s.phase.is_final() {
                continue;
            }
            if !s.is_running(status::pid_is_rbtrfs) {
                // died while nobody watched (a daemon crash, a reboot): record it
                if let Ok(true) = status::reap_stale(p) {
                    log!("{p}: the {} run (pid {}) was interrupted", s.command, s.pid);
                }
                continue;
            }
            if !self.adopted.contains(&(p.clone(), s.pid)) {
                let whose = if s.started_by.as_deref() == Some(STARTED_BY) {
                    "started by a previous daemon"
                } else {
                    "not started by the daemon"
                };
                log!(
                    "{p}: {} is running (pid {}, {whose}); waiting for it",
                    s.command,
                    s.pid
                );
                self.adopted.push((p.clone(), s.pid));
            }
            return Some(ChildInfo {
                profile: p.clone(),
                command: s.command.clone(),
                pid: s.pid,
                started_at: s.started_at,
                external: true,
            });
        }
        self.adopted.clear();
        None
    }

    /// SIGTERM to the child, then wait: it holds the signal until its post hooks
    /// have run.
    /// The daemon is stopping: leave a running backup alone, so that a restart
    /// (after an upgrade, say) does not throw away a backup half done. The next
    /// daemon picks it up ([`Daemon::external_run`]). Under systemd it runs in a
    /// scope of its own, which systemd stops (SIGTERM, post hooks still run) when
    /// the machine shuts down. `cancel` is the way to stop a backup.
    fn leave_child(&mut self) {
        if let Some(r) = self.running.take() {
            let scope = if scopes_available() {
                format!(" in {}", scope_name(&r.info.command, &r.info.profile))
            } else {
                String::new()
            };
            log!(
                "leaving {} of {} running (pid {}{scope}); the next daemon picks it up",
                r.info.command,
                r.info.profile,
                r.info.pid
            );
        }
    }

    /// [`Daemon::external_run`] without its side effects, for status answers.
    fn peek_external(&self) -> Option<ChildInfo> {
        self.settings.daemon.profiles.iter().find_map(|p| {
            let s = status::read_status(p).ok()??;
            s.is_running(status::pid_is_rbtrfs).then(|| ChildInfo {
                profile: p.clone(),
                command: s.command.clone(),
                pid: s.pid,
                started_at: s.started_at,
                external: true,
            })
        })
    }

    fn snapshot(&self, may_control: bool) -> DaemonStatus {
        DaemonStatus {
            version: env!("CARGO_PKG_VERSION").to_string(),
            pid: std::process::id(),
            interval_secs: self.settings.interval,
            profiles: self
                .settings
                .daemon
                .profiles
                .iter()
                .map(|p| ProfileSchedule {
                    profile: p.clone(),
                    next_run: self.next_run(p),
                })
                .collect(),
            running: self
                .running
                .as_ref()
                .map(|r| r.info.clone())
                .or_else(|| self.peek_external()),
            queued: self.queue.iter().cloned().collect(),
            may_control,
        }
    }

    fn handle(&mut self, req: Request, peer: Option<(u32, u32)>) -> Response {
        let allowed = peer.is_some_and(|(uid, gid)| {
            may_control(uid, gid, self.settings.daemon.control_group.as_deref())
        });
        let reply = |ok: bool, message: String, d: &Daemon| Response {
            ok,
            message: Some(message),
            daemon: Some(d.snapshot(allowed)),
        };
        match req {
            Request::Status => Response {
                ok: true,
                message: None,
                daemon: Some(self.snapshot(allowed)),
            },
            Request::BackupNow { .. } | Request::Cancel if !allowed => reply(
                false,
                match &self.settings.daemon.control_group {
                    Some(g) => format!("only root and members of `{g}` may do that"),
                    None => "only root may do that (set control_group in [daemon])".into(),
                },
                self,
            ),
            Request::BackupNow { profile } => {
                let wanted = match profile {
                    Some(p) if self.settings.daemon.profiles.contains(&p) => vec![p],
                    Some(p) => {
                        return reply(
                            false,
                            format!(
                                "the daemon does not run profile [{p}] (see [daemon] profiles)"
                            ),
                            self,
                        )
                    }
                    None => self.settings.daemon.profiles.clone(),
                };
                let running = self
                    .running
                    .as_ref()
                    .map(|r| r.info.clone())
                    .or_else(|| self.peek_external())
                    .filter(|r| r.command == "backup")
                    .map(|r| r.profile);
                let mut added = Vec::new();
                for p in wanted {
                    if running.as_ref() != Some(&p) && !self.queue.contains(&p) {
                        self.queue.push_back(p.clone());
                        added.push(p);
                    }
                }
                if added.is_empty() {
                    return reply(true, "already running or queued".into(), self);
                }
                log!("backup of {} requested", added.join(", "));
                self.start_next_if_idle();
                reply(true, format!("backing up {}", added.join(", ")), self)
            }
            Request::Cancel => {
                self.queue.clear();
                self.cancelled_at = now_unix();
                if let Some(r) = &self.running {
                    log!(
                        "cancelling {} of {} (pid {})",
                        r.info.command,
                        r.info.profile,
                        r.info.pid
                    );
                    let _ = nix::sys::signal::kill(
                        nix::unistd::Pid::from_raw(r.info.pid as i32),
                        Signal::SIGTERM,
                    );
                    return reply(true, "cancelling; post hooks still run".into(), self);
                }
                // A run the daemon did not start (timer, shell): signal it the same way.
                for p in &self.settings.daemon.profiles {
                    if let Ok(Some(s)) = status::read_status(p) {
                        if s.is_running(status::pid_is_rbtrfs) {
                            log!(
                                "cancelling {} of {p} (pid {}, not started by the daemon)",
                                s.command,
                                s.pid
                            );
                            let _ = nix::sys::signal::kill(
                                nix::unistd::Pid::from_raw(s.pid as i32),
                                Signal::SIGTERM,
                            );
                            return reply(true, "cancelling; post hooks still run".into(), self);
                        }
                    }
                }
                reply(false, "nothing is running".into(), self)
            }
        }
    }

    fn start_next_if_idle(&mut self) {
        if self.running.is_none() {
            self.start_next();
        }
    }
}

fn timer_is_active() -> bool {
    std::process::Command::new("systemctl")
        .args(["is-active", "--quiet", "rbtrfs.timer"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(outcome: Outcome, finished_at: u64) -> Record {
        Record {
            version: 1,
            profile: "default".into(),
            command: "backup".into(),
            run_id: None,
            started_at: finished_at - 10,
            finished_at,
            outcome,
            exit_code: None,
            error: None,
            warnings: 0,
            summary: None,
            started_by: None,
        }
    }

    const H: u64 = 3600;

    #[test]
    fn a_profile_never_backed_up_is_due_after_the_startup_delay() {
        assert_eq!(next_due(None, H, 600, 5000), 5000);
    }

    #[test]
    fn the_next_backup_is_an_interval_after_the_last() {
        assert_eq!(
            next_due(Some(&rec(Outcome::Success, 10_000)), H, 600, 0),
            10_000 + H
        );
        assert_eq!(
            next_due(Some(&rec(Outcome::Partial, 10_000)), H, 600, 0),
            10_000 + H
        );
    }

    #[test]
    fn a_failed_backup_is_retried_sooner() {
        assert_eq!(
            next_due(Some(&rec(Outcome::Failed, 10_000)), H, 600, 0),
            10_600
        );
        assert_eq!(
            next_due(Some(&rec(Outcome::Interrupted, 10_000)), H, 600, 0),
            10_600
        );
        // but never later than the interval
        assert_eq!(
            next_due(Some(&rec(Outcome::Failed, 10_000)), 300, 600, 0),
            10_300
        );
    }

    #[test]
    fn an_overdue_backup_waits_for_the_startup_delay_or_a_busy_lock() {
        // last ran long ago (machine was off): due at not_before, not in the past
        assert_eq!(
            next_due(Some(&rec(Outcome::Success, 1_000)), H, 600, 50_000),
            50_000
        );
    }

    fn by_daemon(mut r: Record) -> Record {
        r.started_by = Some(STARTED_BY.into());
        r
    }

    #[test]
    fn a_forget_is_owed_after_a_daemon_backup_that_saved_a_snapshot() {
        let ok = by_daemon(rec(Outcome::Success, 100));
        assert!(forget_owed(std::slice::from_ref(&ok), 0));
        assert!(forget_owed(&[by_daemon(rec(Outcome::Partial, 100))], 0));
        // not after a failed backup, nor after one the daemon did not start
        assert!(!forget_owed(&[by_daemon(rec(Outcome::Failed, 100))], 0));
        assert!(!forget_owed(&[rec(Outcome::Success, 100)], 0));
        assert!(!forget_owed(&[], 0));
        // not once the forget has run, whatever its outcome
        let mut forget = rec(Outcome::Failed, 110);
        forget.command = "forget".into();
        assert!(!forget_owed(&[ok.clone(), forget], 0));
        // not after a cancel that came later
        assert!(!forget_owed(&[ok], 100));
    }

    #[test]
    fn scope_names_are_valid_unit_names() {
        assert_eq!(
            scope_name("backup", "default"),
            "rbtrfs-backup-default.scope"
        );
        assert_eq!(
            scope_name("forget", "my home"),
            "rbtrfs-forget-my_home.scope"
        );
        assert_eq!(scope_name("backup", "../x"), "rbtrfs-backup-___x.scope");
    }

    #[test]
    fn group_membership() {
        let members = vec!["alice".to_string()];
        assert!(
            is_member(10, Some("alice"), 998, &members),
            "secondary member"
        );
        assert!(is_member(998, Some("bob"), 998, &members), "primary group");
        assert!(!is_member(10, Some("bob"), 998, &members));
        assert!(!is_member(10, None, 998, &members));
    }

    #[test]
    fn root_may_always_control_others_need_the_group() {
        assert!(may_control(0, 0, None));
        assert!(!may_control(1000, 1000, None));
        assert!(!may_control(1000, 1000, Some("no-such-group-rbtrfs-test")));
    }

    #[test]
    fn requests_have_a_stable_wire_format() {
        assert_eq!(
            serde_json::to_string(&Request::Status).unwrap(),
            r#"{"cmd":"status"}"#
        );
        assert_eq!(
            serde_json::from_str::<Request>(r#"{"cmd":"backup_now"}"#).unwrap(),
            Request::BackupNow { profile: None }
        );
        assert_eq!(
            serde_json::from_str::<Request>(r#"{"cmd":"backup_now","profile":"home"}"#).unwrap(),
            Request::BackupNow {
                profile: Some("home".into())
            }
        );
        assert!(serde_json::from_str::<Request>(r#"{"cmd":"rm -rf"}"#).is_err());
    }
}
