# Usage

rbtrfs backs up btrfs subvolumes into a restic repository. Everything is driven by a
config file with one or more named profiles.

## Configure

Write `/etc/rbtrfs/config.toml`. A minimal profile:

```toml
[profile.default]
repository    = "/mnt/backup/restic"
password_file = "/etc/rbtrfs/repo.pw"
subvolumes    = ["/", "/home", "/srv"]
exclude       = ["**/.cache", "*.tmp"]
```

`subvolumes` are mount points. Run `rbtrfs discover` to see what is mounted. Every
key is described in [Configuration](configuration.md). The file format is in
[Config file format](config-file.md). Use `--config FILE` or
`$RBTRFS_CONFIG` for a different file, and `--profile NAME` to pick another
profile.

**Note:** If the file holds a password, make it readable by root only. rbtrfs warns
if it isn't.

## Back up

Check the plan first. This works without root if you can read the config file and
the repository, though root sees every directory:

    rbtrfs backup --dry-run

It prints the subvolumes it would snapshot and, for each, how many files and bytes
would be stored and which paths your `exclude` patterns skip
([details](filtering.md#check-what-your-patterns-do)). To print only the plan,
add `--no-scan`.

Then run it as root. The first run creates the repository.

    sudo rbtrfs backup

Each run takes read-only snapshots of all the subvolumes back to back, backs them
up, and stores one restic snapshot with every subvolume at its real path. Old local
snapshots are deleted according to `keep_local`.

## List and restore

    rbtrfs snapshots
    rbtrfs ls latest /home
    rbtrfs dump latest /etc/fstab > fstab
    sudo rbtrfs cp latest /etc/fstab /home/alice/notes ./out/
    sudo rbtrfs restore latest --subvol /home --target /mnt/restore

`latest` is the newest backup from this host. To restore onto a different
machine, use `--host OLDNAME` or `--any-host`.

Use `cp` to get back a few files or directories. It works like `cp -r`: the
paths are copied into the destination directory under their own names, or, for
a single path, to a new name (`rbtrfs cp latest /etc/fstab /tmp/fstab.old`). It
writes nothing if a file would be overwritten, unless you add `--force`. As root
it restores the owners; `--no-owner` leaves the copies owned by you.

Use `restore` for a whole subvolume or directory tree. It writes the *contents*
of `--subvol` directly into `--target` (`--subvol /home` gives
`/mnt/restore/alice/...`) and overwrites files that are already there.

`restore` and `cp` write plain files. To get the original owners back, run them as root.
Owners are restored by numeric ID, or by user and group name with `--by-name`. The
mode, owner and modification time of the restored directory itself, and of every
subvolume mount point inside it, are put back as they were.

To create the target as a new btrfs subvolume instead, add `--as-subvolume`. The
target must be on btrfs and must not exist yet. Subvolumes that were nested inside
the one you restore come back as plain directories.

## Hooks

Hooks are commands that run just before and just after the snapshots are taken. Use
them for anything that needs to happen around the snapshotting.

```toml
[profile.default.hooks]
pre  = ["/usr/local/bin/before-snapshot"]
post = ["/usr/local/bin/after-snapshot"]
```

The backup itself runs after the `post` hooks, from the snapshots.

`post` hooks always run, even if a `pre` hook or the snapshot failed, and
SIGINT, SIGTERM and SIGHUP sent to rbtrfs are held until they finish. See
[Hooks](configuration.md#hooks) for what that covers.

## Schedule

Run rbtrfs from a systemd timer or cron, as this section shows. You can also let
`rbtrfs daemon` schedule backups. See
[Status, daemon and tray icon](daemon.md#choose-how-to-schedule-backups).

This service backs up and then applies the retention policy:

```ini
# /etc/systemd/system/rbtrfs.service
[Unit]
Description=rbtrfs backup
After=network-online.target
Wants=network-online.target

[Service]
Type=oneshot
ExecStart=/usr/local/bin/rbtrfs backup
ExecStart=/usr/local/bin/rbtrfs forget --prune
# A oneshot service has no start timeout by default, so a backup that hangs (an NFS
# share that went away, for instance) would hang for ever. Pick a limit that fits
# a full first backup.
TimeoutStartSec=2h
# On stop, signal only rbtrfs. It finishes the post hooks before it exits; the default
# would send SIGTERM to the hooks as well.
KillMode=mixed
# keep it out of the way of other programs (see Priority in the configuration page)
Nice=10
CPUWeight=20
IOWeight=20
```

```ini
# /etc/systemd/system/rbtrfs.timer
[Unit]
Description=Hourly rbtrfs backup

[Timer]
OnCalendar=*-*-* *:15:00
RandomizedDelaySec=5min
# run at the next boot if a scheduled time was missed while the machine was off
Persistent=true

[Install]
WantedBy=timers.target
```

Enable it with `systemctl enable --now rbtrfs.timer`. An incremental run of an ordinary
desktop (700,000 files) takes about 40 seconds and adds a few megabytes to the
repository.

rbtrfs doesn't start a scope of its own when it runs inside a service, so set
`CPUWeight=` and `IOWeight=` on the unit. See
[Priority](configuration.md#priority).

### Back up at shutdown

A unit whose stop action is the backup runs it when the machine shuts down. systemd
stops units in the reverse of their start order, so listing the network and the
mounts as dependencies keeps them up until the backup is done:

```ini
# /etc/systemd/system/rbtrfs-shutdown.service
[Unit]
Description=rbtrfs backup when shutting down
After=network-online.target NetworkManager.service
Wants=network-online.target
RequiresMountsFor=/boot /home /root /srv /var/log
# stop the hourly service first, then take the final backup
Before=rbtrfs.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/bin/true
# "-": a failed final backup must not make the shutdown fail
ExecStop=-/usr/local/bin/rbtrfs backup
TimeoutStopSec=5min
KillMode=mixed

[Install]
WantedBy=multi-user.target
```

Enable it with `systemctl enable --now rbtrfs-shutdown.service`. It does nothing at
boot. Adjust the network service (`NetworkManager.service` here, or
`systemd-networkd.service`) and the mounts to your system. The stop action was tested
by stopping the unit by hand, which runs exactly that command. The ordering at a real
shutdown hasn't been tested. A shutdown doesn't wait longer than `TimeoutStopSec`.

## Exit codes

- `0`: success
- `1`: the command failed
- `2`: bad command line
- `3`: the backup completed, but some files vanished while they were being read
  (only possible for `extra_paths`, which are read live). The rest was backed up.

A backup that couldn't read a file for any other reason, such as a permission error,
exits with `1`: the snapshot is saved but incomplete.

A backup that fails removes the local snapshots it took. A backup that is killed
(SIGKILL, power loss) can't, so its snapshots stay. They count as an ordinary set, and
later backups remove them once newer runs push them out of `keep_local`.
`rbtrfs gc --keep-local 0` removes them straight away.

## Environment variables

- `RBTRFS_CONFIG`: path of the config file, used when `--config` isn't given.

For the test suite, see [CONTRIBUTING](https://github.com/spion06/restic-btrfs/blob/main/CONTRIBUTING.md).
