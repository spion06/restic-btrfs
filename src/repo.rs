//! Thin helpers around a rustic_core repository.

use anyhow::{Context, Result};
use rustic_core::{
    ConfigOptions, Credentials, KeyOptions, Repository, RepositoryBackends, RepositoryOptions,
};

use crate::config::Profile;
use crate::status::StatusProgressBars;

pub struct RepoHandle {
    backends: RepositoryBackends,
    repo_opts: RepositoryOptions,
    creds: Credentials,
    repository: String,
    /// Wanted zstd level (`None` = leave the repository's setting alone).
    compression: Option<i32>,
}

impl RepoHandle {
    pub fn from_profile(profile: &Profile) -> Result<Self> {
        let password = profile.resolve_password()?;
        let backends = profile
            .backend()
            .to_backends()
            .context("configuring restic backend")?;
        Ok(Self {
            backends,
            repo_opts: RepositoryOptions::default(),
            creds: Credentials::password(password),
            repository: profile.repository.clone(),
            compression: profile.compression,
        })
    }

    /// Does a repository (a restic `config` file) already exist at the location?
    pub fn exists(&self) -> Result<bool> {
        Ok(
            Repository::new_with_progress(&self.repo_opts, &self.backends, StatusProgressBars)
                .context("constructing repository")?
                .config_id()
                .context("looking for repository config")?
                .is_some(),
        )
    }

    /// Open the repository, initializing it only if none exists yet. A wrong
    /// password or an unreachable backend is an error, never a reason to init.
    ///
    /// A configured `compression` is set when the repository is created, and
    /// applied to an existing repository if it differs (it is a repository-wide
    /// setting that only affects data written from then on).
    pub fn open_or_init(&self, auto_init: bool) -> Result<Repository<rustic_core::OpenStatus>> {
        if !self.exists()? {
            if !auto_init {
                anyhow::bail!(
                    "no repository at {}; create it with `rbtrfs init`",
                    self.repository
                );
            }
            self.init()?;
        }
        let mut repo = self.open()?;
        if let Some(level) = self.compression {
            if repo.config().compression != Some(level) {
                repo.apply_config(&ConfigOptions::default().set_compression(level))
                    .context("applying the compression setting to the repository")?;
                println!("repository compression set to level {level}");
            }
        }
        Ok(repo)
    }

    /// Create the repository. Fails if one already exists.
    pub fn init(&self) -> Result<()> {
        if self.exists()? {
            anyhow::bail!("a repository already exists at {}", self.repository);
        }
        let mut config = ConfigOptions::default();
        if let Some(level) = self.compression {
            config = config.set_compression(level);
        }
        Repository::new_with_progress(&self.repo_opts, &self.backends, StatusProgressBars)?
            .init(&self.creds, &KeyOptions::default(), &config)
            .context("initializing repository")?;
        self.ensure_locks_dir();
        Ok(())
    }

    pub fn open(&self) -> Result<Repository<rustic_core::OpenStatus>> {
        Repository::new_with_progress(&self.repo_opts, &self.backends, StatusProgressBars)?
            .open(&self.creds)
            .context("opening repository")
    }

    /// Open the repository and read its index with `index` (such as
    /// `Repository::to_indexed`).
    ///
    /// A prune running elsewhere (rustic, or rbtrfs on another host) replaces index
    /// files: it writes the new ones, then deletes the old ones. If it deletes a file
    /// between our listing and our read, the read fails with "not found", although
    /// the repository is fine. Listing again sees the new files, so such failures are
    /// retried a few times.
    pub fn open_indexed<S>(
        &self,
        index: impl Fn(Repository<rustic_core::OpenStatus>) -> rustic_core::RusticResult<Repository<S>>,
    ) -> Result<Repository<S>> {
        const ATTEMPTS: u32 = 5;
        let mut attempt = 1;
        loop {
            match index(self.open()?) {
                Ok(repo) => return Ok(repo),
                Err(e) if attempt < ATTEMPTS && is_not_found(&*e) => {
                    log::debug!("reading the index (attempt {attempt}): {e}; retrying");
                    attempt += 1;
                    std::thread::sleep(std::time::Duration::from_millis(200 * u64::from(attempt)));
                }
                Err(e) => {
                    return Err(anyhow::Error::from(e).context("reading the repository index"))
                }
            }
        }
    }

    /// rustic_core does not create `locks/` on init; the `restic` CLI needs it.
    fn ensure_locks_dir(&self) {
        if let Some(local) = local_path(&self.repository) {
            let _ = std::fs::create_dir_all(local.join("locks"));
        }
    }
}

/// Whether an I/O "not found" error caused `e`.
fn is_not_found(e: &(dyn std::error::Error + 'static)) -> bool {
    let mut cur = Some(e);
    while let Some(err) = cur {
        if let Some(io) = err.downcast_ref::<std::io::Error>() {
            if io.kind() == std::io::ErrorKind::NotFound {
                return true;
            }
        }
        cur = err.source();
    }
    false
}

/// The directory a `repository` value names, if it is a plain local path (not a
/// `rest:`, `rclone:` or `opendal:` URL).
pub fn local_path(repository: &str) -> Option<std::path::PathBuf> {
    let local = repository.strip_prefix("local:").unwrap_or(repository);
    (!local.contains(':')).then(|| std::path::PathBuf::from(local))
}

#[cfg(test)]
mod tests {
    use super::is_not_found;
    use rustic_core::{ErrorKind, RusticError};
    use std::io;

    #[test]
    fn not_found_is_found_below_a_rustic_error() {
        let e = RusticError::with_source(
            ErrorKind::Backend,
            "Failed to read the contents of the file.",
            io::Error::from(io::ErrorKind::NotFound),
        );
        assert!(is_not_found(&*e));
        let e = RusticError::with_source(
            ErrorKind::Backend,
            "Failed to read the contents of the file.",
            io::Error::from(io::ErrorKind::PermissionDenied),
        );
        assert!(!is_not_found(&*e));
        assert!(!is_not_found(&*RusticError::new(ErrorKind::Backend, "x")));
    }
}
