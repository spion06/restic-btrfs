//! Live status and run history, for `rbtrfs status`, the daemon and the tray.
//!
//! A `backup` or `forget` run (from a shell, a systemd timer or the daemon) keeps
//! `/run/rbtrfs-status/<profile>.json` up to date while it runs, and appends one line
//! per finished run to `/var/lib/rbtrfs/history-<profile>.jsonl`. Both are readable by
//! everyone: they hold the phase, mount paths, byte counts, snapshot ids and error
//! text, never a password. `/run/rbtrfs` (the lock) stays private.
//!
//! The writer is a process-wide singleton so that the backup engine's progress
//! callbacks (see [`StatusProgressBars`]) can reach it from its worker threads. Every
//! function is a no-op until [`start`] has been called, so other commands are
//! unaffected. Writes are atomic (temporary file, then rename) and rate-limited.
//!
//! A run that is killed leaves its last status behind. Readers recognise it by its
//! dead `pid` ([`Status::effective`]), and the next run, or the daemon, records it in
//! the history as interrupted ([`reap_stale`]).

use std::fs::{DirBuilder, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rustic_core::{Progress, ProgressBars, ProgressType, RusticProgress};
use serde::{Deserialize, Serialize};

/// Bumped when a field changes meaning; readers ignore fields they do not know.
pub const VERSION: u32 = 1;
/// Runs kept in a history file.
pub const HISTORY_LEN: usize = 50;
/// Progress updates closer together than this are not written out.
const MIN_WRITE_INTERVAL: Duration = Duration::from_millis(500);

/// Where live status files go: `$RBTRFS_STATUS_DIR`, else `/run/rbtrfs-status`.
pub fn status_dir() -> PathBuf {
    std::env::var_os("RBTRFS_STATUS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/run/rbtrfs-status"))
}

/// Where run history goes: `$RBTRFS_STATE_DIR`, else `/var/lib/rbtrfs`.
pub fn state_dir() -> PathBuf {
    std::env::var_os("RBTRFS_STATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/lib/rbtrfs"))
}

/// A profile name made safe to use in a file name.
fn file_stem(profile: &str) -> String {
    profile
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' | '.' => c,
            _ => '_',
        })
        .collect()
}

pub fn status_path(profile: &str) -> PathBuf {
    status_dir().join(format!("{}.json", file_stem(profile)))
}

pub fn history_path(profile: &str) -> PathBuf {
    state_dir().join(format!("history-{}.jsonl", file_stem(profile)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Selecting subvolumes, taking the lock, opening the repository.
    #[default]
    Preparing,
    /// Running the hooks and taking the snapshots.
    Snapshot,
    /// Backing up the snapshots into the repository.
    BackingUp,
    /// Merging the parts into one snapshot.
    Merging,
    /// Removing old local snapshots.
    Gc,
    /// Applying the retention policy.
    Forget,
    /// Removing unused data from the repository.
    Prune,
    Done,
    Failed,
}

impl Phase {
    pub fn is_final(self) -> bool {
        matches!(self, Phase::Done | Phase::Failed)
    }

    pub fn describe(self) -> &'static str {
        match self {
            Phase::Preparing => "preparing",
            Phase::Snapshot => "taking snapshots",
            Phase::BackingUp => "backing up",
            Phase::Merging => "merging",
            Phase::Gc => "removing old local snapshots",
            Phase::Forget => "applying retention",
            Phase::Prune => "pruning",
            Phase::Done => "done",
            Phase::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Everything was backed up.
    Success,
    /// The backup was saved, but files vanished while they were read (exit 3).
    Partial,
    Failed,
    /// The process died without finishing (killed, power loss).
    Interrupted,
}

impl Outcome {
    /// From the process exit code: 0, 3 (vanished files) or anything else.
    pub fn from_exit_code(code: u8) -> Self {
        match code {
            0 => Outcome::Success,
            3 => Outcome::Partial,
            _ => Outcome::Failed,
        }
    }

    pub fn describe(self) -> &'static str {
        match self {
            Outcome::Success => "succeeded",
            Outcome::Partial => "completed, some files vanished",
            Outcome::Failed => "failed",
            Outcome::Interrupted => "interrupted",
        }
    }
}

/// Which part of the backup is being written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Part {
    /// 1-based.
    pub index: usize,
    pub total: usize,
    /// The path the part is recorded as, such as `/home`.
    pub path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Spinner,
    Counter,
    Bytes,
}

/// The backup engine's current progress item, such as "backing up..." in bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub title: String,
    pub kind: TaskKind,
    pub done: u64,
    /// Unknown until the engine has measured it (bytes: a scan running alongside).
    pub total: Option<u64>,
    #[serde(skip)]
    id: u64,
}

/// What a finished backup produced.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub merged_id: Option<String>,
    pub parts: usize,
    pub gc_deleted: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub version: u32,
    pub pid: u32,
    pub profile: String,
    /// `backup` or `forget`.
    pub command: String,
    pub run_id: Option<String>,
    /// Unix seconds.
    pub started_at: u64,
    pub updated_at: u64,
    pub phase: Phase,
    pub part: Option<Part>,
    pub task: Option<Task>,
    /// Warnings logged by the backup engine so far.
    pub warnings: usize,
    // Set once the run has finished:
    pub finished_at: Option<u64>,
    pub outcome: Option<Outcome>,
    pub exit_code: Option<u8>,
    pub error: Option<String>,
    pub summary: Option<Summary>,
    /// `daemon` for runs `rbtrfs daemon` started; unset otherwise.
    #[serde(default)]
    pub started_by: Option<String>,
}

impl Status {
    /// Is this a run that is still going? A status that is not final but whose
    /// process is gone is not.
    pub fn is_running(&self, alive: impl Fn(u32) -> bool) -> bool {
        !self.phase.is_final() && alive(self.pid)
    }

    /// The status as it should be shown: a non-final status whose process is gone
    /// becomes an interrupted, finished run.
    pub fn effective(mut self, alive: impl Fn(u32) -> bool) -> Self {
        if !self.phase.is_final() && !alive(self.pid) {
            self.phase = Phase::Failed;
            self.outcome = Some(Outcome::Interrupted);
            self.finished_at.get_or_insert(self.updated_at);
        }
        self
    }

    pub fn to_record(&self) -> Record {
        Record {
            version: VERSION,
            profile: self.profile.clone(),
            command: self.command.clone(),
            run_id: self.run_id.clone(),
            started_at: self.started_at,
            finished_at: self.finished_at.unwrap_or(self.updated_at),
            outcome: self.outcome.unwrap_or(Outcome::Interrupted),
            exit_code: self.exit_code,
            error: self.error.clone(),
            warnings: self.warnings,
            summary: self.summary.clone(),
            started_by: self.started_by.clone(),
        }
    }
}

/// One finished run, as kept in the history file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub version: u32,
    pub profile: String,
    pub command: String,
    pub run_id: Option<String>,
    pub started_at: u64,
    pub finished_at: u64,
    pub outcome: Outcome,
    pub exit_code: Option<u8>,
    pub error: Option<String>,
    pub warnings: usize,
    pub summary: Option<Summary>,
    #[serde(default)]
    pub started_by: Option<String>,
}

/// Is `pid` a running rbtrfs process? A recycled pid running something else is not,
/// nor a zombie: a process that has died but that nobody has reaped yet.
pub fn pid_is_rbtrfs(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .is_ok_and(|stat| stat_is_live_rbtrfs(&stat))
}

/// `/proc/PID/stat` is `pid (comm) state ...`; comm may itself contain parentheses.
fn stat_is_live_rbtrfs(stat: &str) -> bool {
    let (Some(open), Some(close)) = (stat.find('('), stat.rfind(')')) else {
        return false;
    };
    let state = stat[close + 1..].trim_start().chars().next();
    &stat[open + 1..close] == "rbtrfs" && !matches!(state, Some('Z' | 'X') | None)
}

/// The last status written for `profile`, if any.
pub fn read_status(profile: &str) -> Result<Option<Status>> {
    read_status_at(&status_path(profile))
}

fn read_status_at(path: &Path) -> Result<Option<Status>> {
    match std::fs::read(path) {
        Ok(b) => Ok(Some(
            serde_json::from_slice(&b).with_context(|| format!("parsing {}", path.display()))?,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// The recorded runs of `profile`, oldest first. Lines that do not parse are skipped.
pub fn read_history(profile: &str) -> Result<Vec<Record>> {
    read_history_at(&history_path(profile))
}

fn read_history_at(path: &Path) -> Result<Vec<Record>> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(s
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Write `bytes` to `path` atomically, mode 0644, creating the directory (0755).
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("status path has no directory")?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let mut f = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o644)
        .open(&tmp)
        .with_context(|| format!("creating {}", tmp.display()))?;
    f.write_all(bytes)
        .with_context(|| format!("writing {}", tmp.display()))?;
    drop(f);
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
}

fn append_history_at(path: &Path, record: &Record) -> Result<()> {
    let mut lines: Vec<String> = match std::fs::read_to_string(path) {
        Ok(s) => s.lines().map(str::to_string).collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    lines.push(serde_json::to_string(record)?);
    let skip = lines.len().saturating_sub(HISTORY_LEN);
    let mut out = lines[skip..].join("\n");
    out.push('\n');
    write_atomic(path, out.as_bytes())
}

/// If the last status of `profile` belongs to a run that died, record it in the
/// history as interrupted and mark the status file final. Returns whether it did.
pub fn reap_stale(profile: &str) -> Result<bool> {
    reap_stale_at(&status_path(profile), &history_path(profile), pid_is_rbtrfs)
}

fn reap_stale_at(status: &Path, history: &Path, alive: impl Fn(u32) -> bool) -> Result<bool> {
    let Some(s) = read_status_at(status)? else {
        return Ok(false);
    };
    if s.phase.is_final() || alive(s.pid) {
        return Ok(false);
    }
    let s = s.effective(|_| false);
    append_history_at(history, &s.to_record())?;
    write_atomic(status, &serde_json::to_vec_pretty(&s)?)?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// Reading: what `rbtrfs status` and the tray show.

/// Profiles that have a status or history file, sorted.
pub fn known_profiles() -> Vec<String> {
    let mut names = std::collections::BTreeSet::new();
    let scan = |dir: PathBuf,
                prefix: &str,
                suffix: &str,
                names: &mut std::collections::BTreeSet<String>| {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.starts_with('.') {
                continue;
            }
            if let Some(stem) = n.strip_prefix(prefix).and_then(|n| n.strip_suffix(suffix)) {
                if !stem.is_empty() {
                    names.insert(stem.to_string());
                }
            }
        }
    };
    scan(status_dir(), "", ".json", &mut names);
    scan(state_dir(), "history-", ".jsonl", &mut names);
    names.into_iter().collect()
}

/// Everything known about one profile's runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Overview {
    pub profile: String,
    /// The run in progress, if any.
    pub running: Option<Status>,
    /// The newest finished backup.
    pub last_backup: Option<Record>,
    /// When the newest backup that saved a snapshot (success or partial) finished.
    pub last_success_at: Option<u64>,
    /// Finished runs, newest first (at most 10).
    pub recent: Vec<Record>,
}

impl Overview {
    pub fn load(profile: &str) -> Result<Self> {
        Ok(Self::from_parts(
            profile,
            read_status(profile)?,
            read_history(profile)?,
            pid_is_rbtrfs,
        ))
    }

    /// `status` is the live file; a dead run in it that nobody has recorded yet is
    /// shown as interrupted.
    pub fn from_parts(
        profile: &str,
        status: Option<Status>,
        mut history: Vec<Record>,
        alive: impl Fn(u32) -> bool,
    ) -> Self {
        let mut running = None;
        if let Some(s) = status {
            if s.is_running(&alive) {
                running = Some(s);
            } else if !s.phase.is_final() {
                history.push(s.effective(&alive).to_record());
            }
        }
        let is_backup = |r: &&Record| r.command == "backup";
        let last_backup = history.iter().rev().find(is_backup).cloned();
        let last_success_at = history
            .iter()
            .rev()
            .filter(is_backup)
            .find(|r| matches!(r.outcome, Outcome::Success | Outcome::Partial))
            .map(|r| r.finished_at);
        let recent = history.iter().rev().take(10).cloned().collect();
        Self {
            profile: profile.to_string(),
            running,
            last_backup,
            last_success_at,
            recent,
        }
    }
}

/// `3m 12s`, `2h 5m`, `4d 3h`.
pub fn duration(secs: u64) -> String {
    let (d, h, m, s) = (secs / 86400, secs / 3600 % 24, secs / 60 % 60, secs % 60);
    match (d, h, m) {
        (0, 0, 0) => format!("{s}s"),
        (0, 0, _) => format!("{m}m {s}s"),
        (0, _, _) => format!("{h}h {m}m"),
        _ => format!("{d}d {h}h"),
    }
}

/// `backing up /home (2/4) — 37%, 1.2 GB of 3.3 GB`
pub fn describe_running(s: &Status) -> String {
    let mut out = s.phase.describe().to_string();
    if s.command == "forget" && s.phase == Phase::Preparing {
        out = "starting forget".into();
    }
    if let Some(p) = &s.part {
        out.push_str(&format!(" {} ({}/{})", p.path, p.index, p.total));
    }
    if let Some(t) = &s.task {
        match (t.kind, t.total) {
            (TaskKind::Bytes, Some(total)) if total > 0 => out.push_str(&format!(
                " — {}%, {} of {}",
                (t.done.min(total) * 100 / total),
                crate::dryrun::human(t.done),
                crate::dryrun::human(total)
            )),
            (TaskKind::Bytes, _) => out.push_str(&format!(" — {}", crate::dryrun::human(t.done))),
            (TaskKind::Counter, Some(total)) if total > 0 => out.push_str(&format!(
                " — {} {}/{}",
                t.title.trim_end_matches('.'),
                t.done,
                total
            )),
            _ => {}
        }
    }
    out
}

/// `succeeded 14m ago (took 41s), snapshot 3fa9c1d2` (without the command's name)
pub fn describe_record(r: &Record, now: u64) -> String {
    let mut out = format!(
        "{} {} ago (took {})",
        r.outcome.describe(),
        duration(now.saturating_sub(r.finished_at)),
        duration(r.finished_at.saturating_sub(r.started_at))
    );
    if let Some(id) = r.summary.as_ref().and_then(|s| s.merged_id.as_deref()) {
        out.push_str(&format!(", snapshot {}", &id[..id.len().min(8)]));
    }
    if let Some(e) = &r.error {
        out.push_str(&format!(": {}", e.lines().next().unwrap_or_default()));
    }
    out
}

// ---------------------------------------------------------------------------
// The writer, for the running process.

struct Reporter {
    status_path: PathBuf,
    history_path: PathBuf,
    state: Mutex<State>,
}

struct State {
    status: Status,
    last_write: Option<Instant>,
    /// Set after the first failed write, so a broken /run warns once.
    failed: bool,
}

static REPORTER: OnceLock<Reporter> = OnceLock::new();
static TASK_IDS: AtomicU64 = AtomicU64::new(1);

fn now() -> u64 {
    crate::runid::now_unix()
}

/// Start reporting for this process. Records a previous run of the profile that
/// died as interrupted first. Failing to write status never fails the run.
pub fn start(profile: &str, command: &str) {
    if REPORTER.get().is_some() {
        return;
    }
    if let Err(e) = reap_stale(profile) {
        eprintln!("rbtrfs: warning: status: {e:#}");
    }
    let t = now();
    let reporter = Reporter {
        status_path: status_path(profile),
        history_path: history_path(profile),
        state: Mutex::new(State {
            status: Status {
                version: VERSION,
                pid: std::process::id(),
                profile: profile.to_string(),
                command: command.to_string(),
                started_at: t,
                updated_at: t,
                started_by: std::env::var("RBTRFS_STARTED_BY").ok(),
                ..Status::default()
            },
            last_write: None,
            failed: false,
        }),
    };
    if REPORTER.set(reporter).is_ok() {
        update(true, |_| {});
    }
}

/// Is a reporter running in this process?
pub fn active() -> bool {
    REPORTER.get().is_some()
}

/// Change the status; write it out now if `force`, else at most every 500 ms.
fn update(force: bool, f: impl FnOnce(&mut Status)) {
    let Some(r) = REPORTER.get() else { return };
    let Ok(mut st) = r.state.lock() else { return };
    f(&mut st.status);
    let due = force
        || st
            .last_write
            .is_none_or(|t| t.elapsed() >= MIN_WRITE_INTERVAL);
    if !due || st.failed {
        return;
    }
    st.status.updated_at = now();
    st.status.warnings = crate::logging::warnings();
    let result = serde_json::to_vec_pretty(&st.status)
        .map_err(anyhow::Error::from)
        .and_then(|b| write_atomic(&r.status_path, &b));
    match result {
        Ok(()) => st.last_write = Some(Instant::now()),
        Err(e) => {
            st.failed = true;
            eprintln!("rbtrfs: warning: status: {e:#}");
        }
    }
}

pub fn phase(p: Phase) {
    update(true, |s| {
        s.phase = p;
        s.task = None;
        if p != Phase::BackingUp {
            s.part = None;
        }
    });
}

pub fn run_id(id: &str) {
    update(true, |s| s.run_id = Some(id.to_string()));
}

/// Starting part `index` (1-based) of `total`, recorded as `path`.
pub fn part(index: usize, total: usize, path: &Path) {
    update(true, |s| {
        s.phase = Phase::BackingUp;
        s.task = None;
        s.part = Some(Part {
            index,
            total,
            path: path.to_string_lossy().into_owned(),
        });
    });
}

pub fn summary(summary: Summary) {
    update(false, |s| s.summary = Some(summary));
}

/// The run is over: write the final status and append it to the history.
pub fn finish(exit_code: u8, error: Option<&anyhow::Error>) {
    let Some(r) = REPORTER.get() else { return };
    update(true, |s| {
        let outcome = Outcome::from_exit_code(exit_code);
        s.phase = if outcome == Outcome::Failed {
            Phase::Failed
        } else {
            Phase::Done
        };
        s.task = None;
        s.part = None;
        s.outcome = Some(outcome);
        s.exit_code = Some(exit_code);
        s.error = error.map(|e| format!("{e:#}"));
        s.finished_at = Some(now());
    });
    let record = match r.state.lock() {
        Ok(st) => st.status.to_record(),
        Err(_) => return,
    };
    if let Err(e) = append_history_at(&r.history_path, &record) {
        eprintln!("rbtrfs: warning: status history: {e:#}");
    }
}

// ---------------------------------------------------------------------------
// Progress from the backup engine.

/// Feeds rustic_core's progress reports into the status file. Without an active
/// reporter it hands out hidden progress, which is what rustic_core does by default
/// (a visible byte progress makes the backup measure the source size first).
#[derive(Debug, Clone, Copy, Default)]
pub struct StatusProgressBars;

impl ProgressBars for StatusProgressBars {
    fn progress(&self, kind: ProgressType, prefix: &str) -> Progress {
        if !active() {
            return Progress::hidden();
        }
        let id = TASK_IDS.fetch_add(1, Ordering::Relaxed);
        let kind = match kind {
            ProgressType::Spinner => TaskKind::Spinner,
            ProgressType::Counter => TaskKind::Counter,
            ProgressType::Bytes => TaskKind::Bytes,
        };
        let title = prefix.to_string();
        update(true, |s| {
            s.task = Some(Task {
                title,
                kind,
                done: 0,
                total: None,
                id,
            });
        });
        Progress::new(StatusProgress { id })
    }
}

#[derive(Debug)]
struct StatusProgress {
    id: u64,
}

impl StatusProgress {
    fn with_task(&self, force: bool, f: impl FnOnce(&mut Task)) {
        let id = self.id;
        update(force, |s| {
            if let Some(t) = s.task.as_mut().filter(|t| t.id == id) {
                f(t);
            }
        });
    }
}

impl RusticProgress for StatusProgress {
    fn is_hidden(&self) -> bool {
        false
    }
    fn set_length(&self, len: u64) {
        self.with_task(false, |t| t.total = Some(len));
    }
    fn set_title(&self, title: &str) {
        self.with_task(false, |t| t.title = title.to_string());
    }
    fn inc(&self, inc: u64) {
        self.with_task(false, |t| t.done = t.done.saturating_add(inc));
    }
    fn finish(&self) {
        let id = self.id;
        update(false, |s| {
            if s.task.as_ref().is_some_and(|t| t.id == id) {
                s.task = None;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn running(pid: u32) -> Status {
        Status {
            version: VERSION,
            pid,
            profile: "default".into(),
            command: "backup".into(),
            run_id: Some("20261205T120000Z".into()),
            started_at: 100,
            updated_at: 160,
            phase: Phase::BackingUp,
            part: Some(Part {
                index: 2,
                total: 3,
                path: "/home".into(),
            }),
            ..Status::default()
        }
    }

    #[test]
    fn status_roundtrips_through_json() {
        let s = running(42);
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains("\"phase\":\"backing_up\""), "{json}");
        let back: Status = serde_json::from_str(&json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn unknown_fields_are_ignored_by_readers() {
        let mut v = serde_json::to_value(running(1)).unwrap();
        v["something_new"] = serde_json::json!(true);
        let s: Status = serde_json::from_value(v).unwrap();
        assert_eq!(s.pid, 1);
    }

    #[test]
    fn a_dead_runs_status_reads_as_interrupted() {
        let s = running(42);
        assert!(s.is_running(|_| true));
        assert!(!s.is_running(|_| false));
        let e = s.clone().effective(|_| false);
        assert_eq!(e.phase, Phase::Failed);
        assert_eq!(e.outcome, Some(Outcome::Interrupted));
        assert_eq!(e.finished_at, Some(160));
        // a live one is left alone
        assert_eq!(s.clone().effective(|_| true), s);
    }

    #[test]
    fn exit_codes_map_to_outcomes() {
        assert_eq!(Outcome::from_exit_code(0), Outcome::Success);
        assert_eq!(Outcome::from_exit_code(3), Outcome::Partial);
        assert_eq!(Outcome::from_exit_code(1), Outcome::Failed);
    }

    #[test]
    fn history_keeps_only_the_newest_runs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h.jsonl");
        for i in 0..(HISTORY_LEN + 5) {
            let mut s = running(1);
            s.started_at = i as u64;
            s.outcome = Some(Outcome::Success);
            append_history_at(&path, &s.to_record()).unwrap();
        }
        let h = read_history_at(&path).unwrap();
        assert_eq!(h.len(), HISTORY_LEN);
        assert_eq!(h.first().unwrap().started_at, 5);
        assert_eq!(h.last().unwrap().started_at, (HISTORY_LEN + 4) as u64);
    }

    #[test]
    fn written_files_are_world_readable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/s.json");
        write_atomic(&path, b"{}").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644);
        let dmode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(dmode & 0o777, 0o755);
    }

    #[test]
    fn a_stale_status_is_reaped_once() {
        let dir = tempfile::tempdir().unwrap();
        let status = dir.path().join("default.json");
        let history = dir.path().join("history-default.jsonl");
        write_atomic(&status, &serde_json::to_vec(&running(42)).unwrap()).unwrap();

        // still running: nothing happens
        assert!(!reap_stale_at(&status, &history, |_| true).unwrap());
        assert!(read_history_at(&history).unwrap().is_empty());

        assert!(reap_stale_at(&status, &history, |_| false).unwrap());
        let h = read_history_at(&history).unwrap();
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].outcome, Outcome::Interrupted);
        assert_eq!(h[0].run_id.as_deref(), Some("20261205T120000Z"));
        let s = read_status_at(&status).unwrap().unwrap();
        assert!(s.phase.is_final());

        // the status is final now, so a second pass adds nothing
        assert!(!reap_stale_at(&status, &history, |_| false).unwrap());
        assert_eq!(read_history_at(&history).unwrap().len(), 1);
    }

    fn record(command: &str, outcome: Outcome, finished_at: u64) -> Record {
        let mut s = running(1);
        s.command = command.into();
        s.outcome = Some(outcome);
        s.finished_at = Some(finished_at);
        s.to_record()
    }

    #[test]
    fn overview_picks_the_last_backup_and_last_success() {
        let history = vec![
            record("backup", Outcome::Success, 10),
            record("forget", Outcome::Success, 11),
            record("backup", Outcome::Partial, 20),
            record("backup", Outcome::Failed, 30),
            record("forget", Outcome::Failed, 31),
        ];
        let o = Overview::from_parts("default", None, history, |_| false);
        assert!(o.running.is_none());
        assert_eq!(o.last_backup.as_ref().unwrap().finished_at, 30);
        assert_eq!(o.last_success_at, Some(20));
        assert_eq!(o.recent.first().unwrap().finished_at, 31, "newest first");
    }

    #[test]
    fn overview_shows_a_live_run_and_an_unrecorded_dead_one() {
        let live = Overview::from_parts("default", Some(running(5)), vec![], |_| true);
        assert_eq!(live.running.as_ref().unwrap().pid, 5);
        assert!(live.recent.is_empty());

        let dead = Overview::from_parts("default", Some(running(5)), vec![], |_| false);
        assert!(dead.running.is_none());
        assert_eq!(dead.last_backup.unwrap().outcome, Outcome::Interrupted);
    }

    #[test]
    fn progress_is_described() {
        let mut s = running(1);
        s.task = Some(Task {
            title: "backing up...".into(),
            kind: TaskKind::Bytes,
            done: 1_200_000_000,
            total: Some(3_300_000_000),
            id: 1,
        });
        assert_eq!(
            describe_running(&s),
            "backing up /home (2/3) — 36%, 1.2 GB of 3.3 GB"
        );
    }

    #[test]
    fn durations_read_naturally() {
        assert_eq!(duration(5), "5s");
        assert_eq!(duration(192), "3m 12s");
        assert_eq!(duration(7500), "2h 5m");
        assert_eq!(duration(4 * 86400 + 3 * 3600), "4d 3h");
    }

    #[test]
    fn zombies_and_other_programs_are_not_live_runs() {
        assert!(stat_is_live_rbtrfs("4711 (rbtrfs) S 1 4711 4711 0 -1"));
        assert!(stat_is_live_rbtrfs("4711 (rbtrfs) D 1"));
        assert!(!stat_is_live_rbtrfs("4711 (rbtrfs) Z 1"));
        assert!(!stat_is_live_rbtrfs("4711 (bash) S 1"));
        assert!(!stat_is_live_rbtrfs("4711 (rbtrfs (x)) S 1"));
        assert!(!stat_is_live_rbtrfs("garbage"));
        assert!(
            pid_is_rbtrfs(std::process::id())
                == (std::fs::read_to_string("/proc/self/comm").unwrap().trim() == "rbtrfs")
        );
    }

    #[test]
    fn profile_names_are_safe_file_names() {
        assert_eq!(file_stem("default"), "default");
        assert_eq!(file_stem("../etc/x"), ".._etc_x");
    }

    #[test]
    fn progress_is_hidden_without_a_reporter() {
        // the test process never calls start()
        if !active() {
            let p = StatusProgressBars.progress(ProgressType::Bytes, "x");
            assert!(p.is_hidden());
        }
    }
}
