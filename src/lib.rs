//! rbtrfs — consistent btrfs-snapshot backups into a restic-format repository.
//!
//! See `docs/architecture.md` for how it works and why.

// A closed stdout/stderr (`rbtrfs backup | head`, a dead journal pipe) must not panic
// and kill a run half-way, so output ignores write errors. Textual scope: these
// shadow std's macros in every module below.
macro_rules! println {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}
macro_rules! eprintln {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

pub mod backup;
pub mod btrfs;
pub mod cli;
pub mod config;
pub mod daemon;
pub mod discover;
pub mod dryrun;
pub mod excludes;
pub mod extra;
pub mod forget;
pub mod gc;
pub mod gendocs;
pub mod hooks;
pub mod lock;
pub mod logging;
pub mod mountinfo;
pub mod ns;
pub mod priority;
pub mod repo;
pub mod restore;
pub mod rootmeta;
pub mod runid;
pub mod select;
pub mod signals;
pub mod snapshot;
pub mod status;
pub mod trayicons;
pub mod traymodel;

/// Are we running as root (`CAP_SYS_ADMIN` proxy)? Subvolume enumeration,
/// snapshotting and mounting all need it.
pub fn is_root() -> bool {
    nix::unistd::Uid::effective().is_root()
}

/// This machine's hostname, as recorded on snapshots.
pub fn hostname() -> String {
    nix::unistd::gethostname()
        .ok()
        .and_then(|h| h.into_string().ok())
        .unwrap_or_else(|| "localhost".to_string())
}
