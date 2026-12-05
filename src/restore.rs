//! `snapshots` (list), `ls`, `dump` and `restore`.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use rustic_core::repofile::{Node, SnapshotFile};
use rustic_core::LocalDestination;
use rustic_core::{IndexedTree, LsOptions, Repository, RestoreOptions};

use crate::config::Profile;
use crate::repo::RepoHandle;

pub const PART_TAG: &str = "rbtrfs:part";

pub fn list(profile: &Profile, all: bool) -> Result<()> {
    let handle = RepoHandle::from_profile(profile)?;
    let repo = handle.open()?;
    let mut snaps = repo.get_all_snapshots().context("listing snapshots")?;
    snaps.sort_by(|a, b| a.time.cmp(&b.time));

    println!(
        "{:<10}  {:<20}  {:<8}  {:<16}  TAGS / PATHS",
        "ID", "TIME", "KIND", "HOST"
    );
    for s in &snaps {
        let is_part = s.tags.iter().any(|t| t == PART_TAG);
        if is_part && !all {
            continue;
        }
        let tags: Vec<String> = s.tags.iter().map(|t| t.to_string()).collect();
        println!(
            "{:<10}  {:<20}  {:<8}  {:<16}  {}",
            s.id.to_string().chars().take(8).collect::<String>(),
            s.time.strftime("%Y-%m-%d %H:%M:%S").to_string(),
            if is_part { "part" } else { "merged" },
            s.hostname,
            tags.join(",")
        );
        for p in s.paths.iter() {
            println!("{:62}{}", "", p);
        }
    }
    Ok(())
}

/// Which snapshots `latest` may resolve to.
#[derive(Debug, Clone)]
pub enum HostFilter {
    /// Only snapshots taken on this host (the default).
    ThisHost,
    Named(String),
    Any,
}

/// Find the tree node at `path` (a recorded path such as `/var/log`, or `/` for
/// everything) in `snapshot`.
///
/// Merged snapshots record subvolumes at their real mount path; the tree path is
/// that path without the leading slash (`/var/log` -> `var/log`).
///
/// `latest` must mean "newest merged snapshot": a part snapshot ties with its
/// merged snapshot on time and holds only one subvolume. An explicit id is taken
/// as given (so a part can still be restored by id).
fn locate<S: IndexedTree>(
    repo: &Repository<S>,
    snapshot: &str,
    path: &Path,
    host: &HostFilter,
) -> Result<Node> {
    locate_in(repo, snapshot, path, host).map(|(_, node)| node)
}

fn locate_in<S: IndexedTree>(
    repo: &Repository<S>,
    snapshot: &str,
    path: &Path,
    host: &HostFilter,
) -> Result<(SnapshotFile, Node)> {
    let snap = resolve_snapshot(repo, snapshot, host)?;
    let node = node_at(repo, &snap, snapshot, path)?;
    Ok((snap, node))
}

/// Resolve `snapshot` (an id, or `latest`) to the snapshot it names.
fn resolve_snapshot<S: IndexedTree>(
    repo: &Repository<S>,
    snapshot: &str,
    host: &HostFilter,
) -> Result<SnapshotFile> {
    let want_host = match host {
        HostFilter::ThisHost => Some(crate::hostname()),
        HostFilter::Named(h) => Some(h.clone()),
        HostFilter::Any => None,
    };
    repo.get_snapshot_from_str(snapshot, |s| {
        snapshot != "latest"
            || (!s.tags.iter().any(|t| t == PART_TAG)
                && want_host.as_ref().is_none_or(|h| &s.hostname == h))
    })
    .with_context(|| format!("finding snapshot {snapshot}"))
}

/// The tree node at recorded `path` in `snap`. `name` is how the user named the
/// snapshot, for the error message.
fn node_at<S: IndexedTree>(
    repo: &Repository<S>,
    snap: &SnapshotFile,
    name: &str,
    path: &Path,
) -> Result<Node> {
    let tree_path = path.to_string_lossy();
    let tree_path = tree_path.trim_matches('/');
    repo.node_from_snapshot_path(&format!("{}:{tree_path}", snap.id), |_| true)
        .with_context(|| format!("locating /{tree_path} in snapshot {name}"))
}

/// `ls`: print the entries below `path` in a snapshot.
pub fn ls(profile: &Profile, snapshot: &str, path: &Path, host: &HostFilter) -> Result<()> {
    let handle = RepoHandle::from_profile(profile)?;
    let repo = handle.open_indexed(|r| r.to_indexed())?;
    let node = locate(&repo, snapshot, path, host)?;
    let base = path.to_string_lossy().trim_matches('/').to_string();

    if !node.is_dir() {
        println!("{} {:>12} /{base}", kind(&node), node.meta.size);
        return Ok(());
    }
    let mut out = std::io::stdout().lock();
    for entry in repo.ls(&node, &LsOptions::default()).context("listing")? {
        let (p, n) = entry.context("reading tree")?;
        let rel = p.to_string_lossy();
        if rel.is_empty() {
            continue;
        }
        let full = if base.is_empty() {
            format!("/{rel}")
        } else {
            format!("/{base}/{rel}")
        };
        writeln!(out, "{} {:>12} {full}", kind(&n), n.meta.size)?;
    }
    Ok(())
}

fn kind(n: &Node) -> char {
    if n.is_dir() {
        'd'
    } else if n.is_symlink() {
        'l'
    } else if n.is_file() {
        '-'
    } else {
        '?'
    }
}

/// `dump`: write one file's contents to stdout.
pub fn dump(profile: &Profile, snapshot: &str, path: &Path, host: &HostFilter) -> Result<()> {
    let handle = RepoHandle::from_profile(profile)?;
    let repo = handle.open_indexed(|r| r.to_indexed())?;
    let node = locate(&repo, snapshot, path, host)?;
    if !node.is_file() {
        bail!(
            "{} is not a regular file; use `ls` or `restore`",
            path.display()
        );
    }
    let mut out = std::io::stdout().lock();
    repo.dump(&node, &mut out).context("dumping file")?;
    out.flush()?;
    Ok(())
}

/// `restore`: write `subvol` of `snapshot` into `target`. With `as_subvolume`,
/// `target` is first created as a new btrfs subvolume (root, and `target` must be
/// on btrfs and not exist yet), so the subvolume boundary survives the restore.
/// Subvolumes that were nested inside it are restored as plain directories.
///
/// Owners are restored by numeric id unless `by_name`; without root ownership is left
/// alone.
pub fn restore(
    profile: &Profile,
    snapshot: &str,
    subvol: &Path,
    target: &Path,
    host: &HostFilter,
    as_subvolume: bool,
    by_name: bool,
) -> Result<()> {
    use crate::btrfs::{BtrfsOps, LibBtrfsUtil};

    let handle = RepoHandle::from_profile(profile)?;
    let repo = handle.open_indexed(|r| r.to_indexed())?;
    let (snap, node) = locate_in(&repo, snapshot, subvol, host)?;

    let created = if as_subvolume {
        if !node.is_dir() {
            bail!(
                "--as-subvolume needs a directory to restore, {} is not one",
                subvol.display()
            );
        }
        if !crate::is_root() {
            bail!("--as-subvolume needs root");
        }
        if target.exists() {
            bail!("--as-subvolume: {} already exists", target.display());
        }
        LibBtrfsUtil.create_subvolume(target)?;
        true
    } else {
        false
    };

    let opts = RestoreOptions::default()
        .numeric_id(!by_name)
        .no_ownership(!crate::is_root());
    let result = restore_node(&repo, &node, target, &opts).map(|()| {
        if node.is_dir() {
            restore_roots(&snap, subvol, target, true, by_name);
        }
    });

    if let Err(e) = result {
        if created {
            // Don't leave a half-restored subvolume we created ourselves behind.
            let _ = LibBtrfsUtil.delete_subvolume(target);
        }
        return Err(e);
    }
    println!(
        "restored {} from {snapshot} to {}",
        subvol.display(),
        target.display()
    );
    Ok(())
}

/// rustic restores the contents but not the metadata of the backup roots (see
/// [`crate::rootmeta`]). Put back the recorded metadata of `subvol` and of every
/// backup root below it. A failure is a warning: the files are already restored.
fn restore_roots(snap: &SnapshotFile, subvol: &Path, target: &Path, chown: bool, by_name: bool) {
    let roots = crate::rootmeta::decode(snap.description.as_deref());
    for (recorded, meta) in &roots {
        let Ok(rel) = Path::new(recorded).strip_prefix(subvol) else {
            continue;
        };
        let dir = target.join(rel);
        if !dir.is_dir() {
            continue;
        }
        if let Err(e) = crate::rootmeta::apply(&dir, meta, chown, by_name) {
            eprintln!("rbtrfs: warning: {e:#}");
        }
    }
}

/// Write `node` (and everything below it) to `target`: a directory's contents go
/// directly into `target`, a file becomes `target`.
fn restore_node<S: rustic_core::IndexedFull>(
    repo: &Repository<S>,
    node: &Node,
    target: &Path,
    opts: &RestoreOptions,
) -> Result<()> {
    let streamer = repo
        .ls(node, &LsOptions::default())
        .context("streaming snapshot contents")?;
    let dest = LocalDestination::new(&target.to_string_lossy(), true, !node.is_dir())
        .with_context(|| format!("preparing destination {}", target.display()))?;
    let plan = repo
        .prepare_restore(opts, streamer.clone(), &dest, false)
        .context("preparing restore")?;
    repo.restore(plan, opts, streamer, &dest)
        .context("restoring")
}

/// Options for `cp`.
#[derive(Debug, Clone, Default)]
pub struct CpOptions {
    /// Overwrite existing files.
    pub force: bool,
    /// Set owners by user and group name instead of numeric id.
    pub by_name: bool,
    /// Leave the copies owned by the caller, even as root.
    pub no_owner: bool,
}

/// Where each source of `cp` goes, following `cp -r`: into a directory `dest`
/// under its own name, or, for a single source, as `dest` itself.
fn plan_targets(
    sources: &[PathBuf],
    dest: &Path,
    dest_is_dir: bool,
) -> Result<Vec<(PathBuf, PathBuf)>> {
    if !dest_is_dir && sources.len() > 1 {
        bail!(
            "{} is not a directory; to copy several paths, give an existing directory \
             (or end the destination with `/`)",
            dest.display()
        );
    }
    let mut out: Vec<(PathBuf, PathBuf)> = Vec::new();
    for src in sources {
        let Some(name) = src.file_name() else {
            bail!(
                "can't copy {}: it has no name; use `rbtrfs restore` to restore a whole backup",
                src.display()
            );
        };
        let to = if dest_is_dir {
            dest.join(name)
        } else {
            dest.to_path_buf()
        };
        if let Some((other, _)) = out.iter().find(|(_, t)| *t == to) {
            bail!(
                "{} and {} would both be copied to {}",
                other.display(),
                src.display(),
                to.display()
            );
        }
        out.push((src.clone(), to));
    }
    Ok(out)
}

/// What is in the way of copying `node` to `dest`.
#[derive(Default)]
struct Obstacles {
    /// Existing files that would be overwritten.
    existing: Vec<PathBuf>,
    /// A directory where a file goes, or a file where a directory goes.
    mismatched: Vec<PathBuf>,
}

fn obstacles<S: IndexedTree>(
    repo: &Repository<S>,
    node: &Node,
    dest: &Path,
    found: &mut Obstacles,
) -> Result<()> {
    // `ls` yields the children of a directory, and a file under its own name,
    // so `dest` itself is checked here
    check(node, dest.to_path_buf(), found)?;
    if !node.is_dir() || found.mismatched.last().is_some_and(|m| m == dest) {
        return Ok(());
    }
    for entry in repo.ls(node, &LsOptions::default()).context("listing")? {
        let (rel, n) = entry.context("reading tree")?;
        if !rel.as_os_str().is_empty() {
            check(&n, dest.join(rel), found)?;
        }
    }
    Ok(())
}

/// Record whether writing `node` at `target` overwrites or clashes with anything.
fn check(node: &Node, target: PathBuf, found: &mut Obstacles) -> Result<()> {
    let meta = match std::fs::symlink_metadata(&target) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        // a parent is not a directory: that parent is reported already
        Err(e) if e.raw_os_error() == Some(nix::libc::ENOTDIR) => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("checking {}", target.display())),
    };
    match (node.is_dir(), meta.is_dir()) {
        (true, true) => {}
        (false, false) => found.existing.push(target),
        _ => found.mismatched.push(target),
    }
    Ok(())
}

fn list_paths(paths: &[PathBuf]) -> String {
    const SHOW: usize = 20;
    let mut s: String = paths
        .iter()
        .take(SHOW)
        .map(|p| format!("\n  {}", p.display()))
        .collect();
    if paths.len() > SHOW {
        s.push_str(&format!("\n  ... and {} more", paths.len() - SHOW));
    }
    s
}

/// `cp`: copy recorded `sources` of `snapshot` to `dest`, like `cp -r`. Nothing is
/// written if a source is missing or, without `force`, if a file would be
/// overwritten.
pub fn cp(
    profile: &Profile,
    snapshot: &str,
    sources: &[PathBuf],
    dest: &Path,
    host: &HostFilter,
    opts: &CpOptions,
) -> Result<()> {
    let dest_is_dir = dest.is_dir() || dest.as_os_str().as_encoded_bytes().ends_with(b"/");
    if !dest_is_dir {
        let parent = match dest.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        if !parent.is_dir() {
            bail!("{} does not exist", parent.display());
        }
    }
    let pairs = plan_targets(sources, dest, dest_is_dir)?;

    let handle = RepoHandle::from_profile(profile)?;
    let repo = handle.open_indexed(|r| r.to_indexed())?;
    // resolved once, so `latest` is the same backup for every source
    let snap = resolve_snapshot(&repo, snapshot, host)?;
    let nodes = pairs
        .iter()
        .map(|(src, _)| node_at(&repo, &snap, snapshot, src))
        .collect::<Result<Vec<_>>>()?;

    let mut found = Obstacles::default();
    for (node, (_, to)) in nodes.iter().zip(&pairs) {
        obstacles(&repo, node, to, &mut found)?;
    }
    if !found.mismatched.is_empty() {
        bail!(
            "these exist but are a directory where the backup has a file, or the other way \
             round; move them away first:{}",
            list_paths(&found.mismatched)
        );
    }
    if !found.existing.is_empty() && !opts.force {
        bail!(
            "these files exist already; nothing was copied. Pass --force to overwrite them:{}",
            list_paths(&found.existing)
        );
    }

    let chown = !opts.no_owner;
    let ropts = RestoreOptions::default()
        .numeric_id(!opts.by_name)
        .no_ownership(!chown || !crate::is_root());
    for (node, (src, to)) in nodes.iter().zip(&pairs) {
        restore_node(&repo, node, to, &ropts)
            .with_context(|| format!("copying {} to {}", src.display(), to.display()))?;
        if node.is_dir() {
            restore_roots(&snap, src, to, chown, opts.by_name);
        }
        println!("copied {} -> {}", src.display(), to.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(sources: &[&str], dest: &str, dir: bool) -> Result<Vec<(String, String)>> {
        let sources: Vec<PathBuf> = sources.iter().map(PathBuf::from).collect();
        plan_targets(&sources, Path::new(dest), dir).map(|v| {
            v.into_iter()
                .map(|(s, d)| (s.display().to_string(), d.display().to_string()))
                .collect()
        })
    }

    fn pair(s: &str, d: &str) -> (String, String) {
        (s.to_string(), d.to_string())
    }

    #[test]
    fn a_single_source_to_a_non_directory_becomes_it() {
        assert_eq!(
            plan(&["/etc/fstab"], "/tmp/fstab.old", false).unwrap(),
            [pair("/etc/fstab", "/tmp/fstab.old")]
        );
    }

    #[test]
    fn sources_go_into_a_directory_under_their_own_name() {
        assert_eq!(
            plan(&["/etc/fstab", "/home/a/notes/"], "out/", true).unwrap(),
            [
                pair("/etc/fstab", "out/fstab"),
                pair("/home/a/notes/", "out/notes")
            ]
        );
    }

    #[test]
    fn several_sources_need_a_directory() {
        let e = plan(&["/a", "/b"], "out", false).unwrap_err();
        assert!(e.to_string().contains("not a directory"), "{e}");
    }

    #[test]
    fn the_root_has_no_name_to_copy_to() {
        let e = plan(&["/"], "out", true).unwrap_err();
        assert!(e.to_string().contains("restore"), "{e}");
    }

    #[test]
    fn two_sources_with_the_same_name_collide() {
        let e = plan(&["/a/x", "/b/x"], "out", true).unwrap_err();
        assert!(e.to_string().contains("both"), "{e}");
    }
}
