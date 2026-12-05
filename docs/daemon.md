# Status, daemon and tray icon

rbtrfs records what every backup is doing. You can check on a backup with
`rbtrfs status` or with a tray icon on your desktop. An optional daemon can schedule
backups and lets the tray icon start and cancel them.

You don't need the daemon to use `rbtrfs status` or the tray icon. They also show
backups that you run by hand or from a systemd timer.

## Check on a backup

Run `rbtrfs status`. You don't need root, and you don't need to be able to read the
config file.

    $ rbtrfs status
    profile default
      running:     backing up /home (2/4) — 37%, 1.2 GB of 3.3 GB (started 3m 12s ago, pid 4711)
      last backup: succeeded 1h 58m ago (took 41s), snapshot 3fa9c1d2
      next backup: in 2m 4s (daemon)
    daemon 0.1.2 (pid 812): backs up every 2h 0m

To see one profile only, add `--profile NAME`. To get the same information as JSON,
add `--json`.

## Choose how to schedule backups

Pick one of these setups:

- **If you want to keep your systemd timer or cron job,** keep it. `rbtrfs status`
  and the tray icon show its backups, and the tray icon shows the timer's next run.
  You don't need the daemon. Without the daemon, the tray icon's **Back up now** asks
  for your password. To avoid that, [install the polkit rule](#start-backups-from-the-tray-icon-without-the-daemon).
- **If you want to keep the timer but start backups from the tray icon without a
  password,** [set up the daemon](#set-up-the-daemon) without an `interval`. The
  timer keeps scheduling. The daemon only starts and cancels backups for the tray icon.
- **If you want the daemon to schedule backups,** set up the daemon with an
  `interval`, and disable the timer.

Don't let the timer and the daemon both schedule backups. Nothing breaks if they do,
because only one backup can run at a time. The daemon waits and tries again a minute
later. But the daemon warns about it when it starts.

## Set up the daemon

Before you start, upgrade every copy of `rbtrfs` that reads your config file.
Versions before the daemon don't accept the `[daemon]` table and fail. A systemd
timer might still run an older copy.

1. Add a `[daemon]` table to `/etc/rbtrfs/config.toml`. Put it at the end of the file.

    ```toml
    [daemon]
    interval      = "1h"      # leave this out if a timer schedules backups
    control_group = "wheel"   # who may start and cancel backups from the tray icon
    ```

    For all settings, see [The `[daemon]` table](#the-daemon-table).

2. Check the config file:

        sudo rbtrfs backup --dry-run --no-scan

3. Install the systemd unit:

        sudo cp contrib/systemd/rbtrfs-daemon.service /etc/systemd/system/
        sudo systemctl daemon-reload

    If `rbtrfs` is not in `/usr/local/bin`, change the path in `ExecStart=`.

4. If the daemon schedules backups, disable the timer:

        sudo systemctl disable --now rbtrfs.timer

5. Start the daemon:

        sudo systemctl enable --now rbtrfs-daemon.service

6. Check that the daemon runs:

        rbtrfs status

    The last line shows the daemon. If the daemon has no record of a backup yet, the
    first backup starts after two minutes (`startup_delay`).

To read the daemon's log, run `journalctl -u rbtrfs-daemon`. After you change the
config file, run `sudo systemctl reload rbtrfs-daemon`.

## Set up the tray icon

The tray icon works in KDE Plasma and other desktops that support
StatusNotifierItem. In GNOME, install the AppIndicator extension first.

1. Build `rbtrfs-tray`:

        cargo install --path . --features tray

    For the build requirements, see [Install](install.md#from-source).

2. Start the tray icon with your desktop session:

        mkdir -p ~/.config/systemd/user
        cp contrib/systemd/rbtrfs-tray.service ~/.config/systemd/user/
        systemctl --user enable --now rbtrfs-tray.service

    If you don't use systemd user units, copy `contrib/desktop/rbtrfs-tray.desktop`
    to `~/.config/autostart/` instead.

The tray icon runs as your user. It doesn't need root.

### Start backups from the tray icon without the daemon

Without the daemon, **Back up now** and **Cancel running backup** run
`systemctl start rbtrfs.service` and `systemctl stop rbtrfs.service`. By default,
systemd asks for an administrator password for that. To let members of the `wheel`
group do it without a password, install the polkit rule:

    sudo cp contrib/polkit/50-rbtrfs.rules /etc/polkit-1/rules.d/

## Stop a backup

Use one of these:

- Click **Cancel running backup** in the tray icon menu.
- Run `sudo systemctl stop rbtrfs-backup-PROFILE.scope` for a backup that the daemon
  started.
- Run `sudo systemctl stop rbtrfs.service` for a backup that the timer started.

In every case, rbtrfs runs the post hooks before it stops. Stopping or restarting
the daemon doesn't stop a backup. See [Crashes and restarts](#crashes-and-restarts).

## Reference

### The `[daemon]` table

`rbtrfs daemon` reads the `[daemon]` table. Other commands ignore it. The table is
not part of a profile.

| Key | Default | Meaning |
|---|---|---|
| `profiles` | `["default"]` | The profiles to back up, one after the other. Each profile must exist. |
| `interval` | unset | The time between backups, such as `"30m"`, `"2h"`, `"1d"` or `"1h30m"`. The minimum is `"1m"`. If `interval` is unset or `"off"`, the daemon doesn't schedule backups. |
| `forget` | `true` | Run `forget --prune` after each backup that saved a snapshot (exit code 0 or 3). The profile needs a `[profile.NAME.retention]` table. |
| `retry_after` | `"10m"` | After a backup fails or is interrupted, the daemon tries again after this time, or after `interval` if that is shorter. |
| `startup_delay` | `"2m"` | When the daemon starts and a backup is overdue, the daemon waits this long before it starts the backup. |
| `control_group` | unset | Members of this group can start and cancel backups through the daemon. Root always can. Everyone can read the status. |

Durations use the units `s`, `m`, `h` and `d`.

### The tray icon

The picture shows the state of the backups:

| Picture | Meaning |
|---|---|
| Wedge of cheese | The last backup succeeded. |
| Grey cheese | No backup is recorded yet. |
| Block of butter with a knife | A backup is running. The bar under it shows the progress. |
| Cheese with an orange badge | The last backup saved a snapshot, but some files vanished while rbtrfs read them. |
| Cheese with a red badge | The last backup failed or was interrupted, or the last good backup is overdue. |

A backup is overdue after twice the daemon's `interval`. If the daemon doesn't
schedule backups, a backup is overdue after one day (`--overdue`).

Point at the icon to see the progress and the last and next backup. Click the icon
to see the same information as a notification. The menu has these items:

| Item | What it does |
|---|---|
| **Back up now** | Asks the daemon for a backup. Without the daemon, runs `systemctl start rbtrfs.service`. With the daemon and more than one profile, a submenu lets you pick a profile or all of them. |
| **Cancel running backup** | Asks the daemon to cancel the backup. Without the daemon, runs `systemctl stop rbtrfs.service`. |
| **Recent runs** | Lists the last ten backups and forgets. |
| **Show log** | Opens the journal of the daemon, or of `rbtrfs.service` without the daemon, in a terminal. |
| **Quit** | Closes the tray icon. |

The tray icon shows a notification when a backup or forget fails, is interrupted or
completes with vanished files.

`rbtrfs-tray` has these options:

| Option | Default | Meaning |
|---|---|---|
| `--profile NAME` | all | Show only this profile. Repeat it for more profiles. |
| `--notify-success` | off | Also show a notification when a backup succeeds. |
| `--overdue DURATION` | `1d` | Show a backup as overdue after this time, if the daemon doesn't schedule backups. |
| `--service UNIT` | `rbtrfs.service` | The unit that **Back up now** starts without the daemon. |
| `--timer UNIT` | `rbtrfs.timer` | The timer whose next run the tray icon shows. |
| `--daemon-unit UNIT` | `rbtrfs-daemon.service` | The unit whose journal **Show log** opens. |
| `--export-icons DIR` | | Write the pictures as PNG files to `DIR` and exit. |

### Status files

Every `backup` and `forget` writes these files. A dry run writes nothing.

| File | Content |
|---|---|
| `/run/rbtrfs-status/PROFILE.json` | The backup in progress: the phase, the part that rbtrfs writes (such as `/home`, part 2 of 4), and the bytes done. |
| `/var/lib/rbtrfs/history-PROFILE.jsonl` | One line for each of the last 50 runs: the outcome (`success`, `partial`, `failed` or `interrupted`), the times, the snapshot and the error. |
| `/run/rbtrfs-status/control.sock` | The daemon's socket. |

Everyone can read the files. The files contain paths, sizes, snapshot IDs and error
messages. They don't contain passwords.

To show a percentage, rbtrfs reads the metadata of all files a second time, at the
same time as the backup. To turn off the status files and this second read, set
`status = false` in the profile.

The environment variables `RBTRFS_STATUS_DIR` and `RBTRFS_STATE_DIR` change the two
directories.

### The control socket

The daemon reads one JSON line from each connection and answers with one JSON line.
It accepts these requests:

    {"cmd":"status"}
    {"cmd":"backup_now"}
    {"cmd":"backup_now","profile":"home"}
    {"cmd":"cancel"}

`backup_now` without a profile backs up every profile in `profiles`. Everyone can
send `status`. Only root and members of `control_group` can send `backup_now` and
`cancel`. The daemon gets the user from the socket connection.

## How the daemon works

The daemon doesn't back up files itself. It runs `rbtrfs backup --profile NAME` and
then `rbtrfs forget --prune --profile NAME`. These runs work like runs from a shell.
They use the same hooks, lock, priority settings and exit codes. Their output goes to
the daemon's journal.

### Schedule

The next backup is due `interval` after the last backup finished. The last backup can
be from the daemon, a timer or a shell. A backup that you run by hand also moves the
next scheduled backup. The daemon reads these times from the history file, so a
restart of the daemon doesn't change the schedule.

### Crashes and restarts

With systemd, the daemon starts each backup in a separate unit,
`rbtrfs-backup-PROFILE.scope`. The unit has the profile's `cpu_weight` and
`io_weight`. Because the backup is not part of the daemon's unit, the backup
continues when the daemon crashes, stops or restarts. Without the separate unit,
systemd would stop the backup together with the daemon. That could happen between a
pre hook and its post hook.

The unit restarts the daemon after a crash (`Restart=on-failure`). The new daemon
does these things:

- It finds the running backup from the status file and shows it as running.
- It doesn't start another backup until that backup is done.
- It can cancel the backup.
- It runs `forget --prune` after the backup, if the old daemon would have.
- If the backup stopped while no daemon ran, it records the backup as interrupted
  and tries again after `retry_after`.

When the system shuts down, systemd stops the backup's unit. rbtrfs then runs the
post hooks and stops.
