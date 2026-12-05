# Daemon, status and tray

rbtrfs records what each run is doing, so you can see whether a backup is running, how
far it has got and how the last ones went. You can look with `rbtrfs status`, or
with a tray icon on the desktop. An optional daemon can schedule backups and lets the
tray icon start and cancel them.

Nothing here replaces running rbtrfs yourself or from a systemd timer: those runs
are recorded and shown the same way.

## What is recorded

Every `backup` and `forget` run (not `--dry-run`) writes:

- `/run/rbtrfs-status/<profile>.json`: the run in progress, updated as it goes. It
  holds the phase (taking snapshots, backing up, merging, …), which part of the backup
  is being written (`/home`, 2 of 4) and how many bytes of it are done.
- `/var/lib/rbtrfs/history-<profile>.jsonl`: one line per finished run (the last 50),
  with its outcome (`success`, `partial`, `failed` or `interrupted`), when it ran,
  the snapshot it made and the error, if any.

Both are readable by everyone. They hold no passwords, only paths, sizes, snapshot
ids and error messages. A run that was killed (SIGKILL, power loss) cannot record
its end; it shows as `interrupted`, and the next run writes it into the history.

To show a percentage, the backup engine measures the size of what it reads,
alongside the backup itself. That is an extra pass over the file metadata. Set
`status = false` in a profile to turn off both the files and that pass.

`RBTRFS_STATUS_DIR` and `RBTRFS_STATE_DIR` move the two directories (the test suite
uses them).

## rbtrfs status

    $ rbtrfs status
    profile default
      running:     backing up /home (2/4) — 37%, 1.2 GB of 3.3 GB (started 3m 12s ago, pid 4711)
      last backup: succeeded 1h 58m ago (took 41s), snapshot 3fa9c1d2
      next backup: in 2m 4s (daemon)
    daemon 0.1.2 (pid 812): backs up every 2h 0m

It needs neither root nor the config file (which is usually readable only by root).
`--json` prints the same information as JSON, and `--profile NAME` limits it to one
profile.

## Three ways to schedule

1. **A systemd timer (or cron) only.** This is the setup from
   [Usage](usage.md#schedule), unchanged. `rbtrfs status` and the tray icon show its
   runs, and the tray shows the timer's next run. Without a daemon, the tray's "Back
   up now" runs `systemctl start rbtrfs.service`, which asks for your password unless
   a [polkit rule](#without-the-daemon-polkit) allows it.
2. **A timer, plus the daemon without a schedule.** Leave `interval` out of
   `[daemon]`. The timer keeps scheduling, and the daemon only serves the tray's
   "Back up now" and "Cancel", for the users in `control_group`, without polkit.
3. **The daemon with a schedule.** Set `interval` and disable the timer
   (`systemctl disable --now rbtrfs.timer`).

If the timer and the daemon's schedule are both on, nothing breaks: only one rbtrfs
run can hold the run lock, and the daemon tries again a minute later. It does warn at
start-up, because you probably want only one of them.

## The daemon

`rbtrfs daemon` runs as root, as a systemd service. It never backs up by itself. It
starts `rbtrfs backup --profile NAME` and then `rbtrfs forget --prune --profile NAME`
as child processes, so these runs behave exactly like runs from a shell: same mount
namespace, priority, hooks, signal handling, lock and exit codes. Their output goes to
the daemon's journal.

The next backup is due `interval` after the last one finished, whoever started that
one, so a backup you run by hand also moves the schedule. A failed or interrupted
backup is retried after `retry_after` instead. When the daemon starts and a backup is
overdue (the machine was off, say), it runs after `startup_delay`. The daemon keeps no
state of its own, so a restart loses nothing.

`systemctl reload rbtrfs-daemon` (SIGHUP) reads the config again.

### Crashes and restarts

Under systemd, the daemon starts each run in a transient scope of its own,
`rbtrfs-backup-<profile>.scope` (or `rbtrfs-forget-…`), outside the daemon's
cgroup. That scope carries the profile's `cpu_weight` and `io_weight`.
Because of it, a daemon that crashes, is stopped or is restarted leaves a running
backup alone. Without the scope, systemd would kill the backup along with the
daemon, possibly between a pre hook and its post hook. `Restart=on-failure` in the
unit brings the daemon back, and the new daemon:

- finds the run through its status file, reports it as running (to `rbtrfs status`
  and the tray) and does not start another one;
- can still cancel it;
- runs the `forget --prune` that follows a backup, once the backup is done. Whether
  one is still owed comes from the history, where runs the daemon started are
  marked `started_by: daemon`;
- records a run that died meanwhile as interrupted, and retries it after
  `retry_after`.

So `systemctl restart rbtrfs-daemon`, after an upgrade for instance, does not throw
away a backup that is half done. To stop a backup, cancel it from the tray, or
`systemctl stop rbtrfs-backup-<profile>.scope`. Its post hooks still run. At
shutdown, systemd stops the scope the same way.

### The [daemon] table

```toml
[daemon]
profiles      = ["default"]   # backed up one after another
interval      = "2h"          # unset or "off": no schedule
forget        = true          # `forget --prune` after each backup that saved a snapshot
retry_after   = "10m"
startup_delay = "2m"
control_group = "wheel"
```

| Key | Default | Meaning |
|---|---|---|
| `profiles` | `["default"]` | Profiles the daemon backs up. Each must exist. |
| `interval` | unset | Time between backups: `"90s"`, `"30m"`, `"2h"`, `"1d"` or a mix such as `"1h30m"`, at least `"1m"`. Unset or `"off"`: the daemon schedules nothing. |
| `forget` | `true` | After a backup that saved a snapshot (exit 0 or 3), run `forget --prune`. Needs a `[profile.NAME.retention]` policy. |
| `retry_after` | `"10m"` | After a failed or interrupted backup, try again this much later (or after `interval`, if that is sooner). |
| `startup_delay` | `"2m"` | When the daemon starts with a backup overdue, wait this long first. |
| `control_group` | unset | Members of this group may start and cancel backups through the daemon. Root always may. Anyone may read the status. |

Older versions of rbtrfs do not know `[daemon]` and refuse a config file that has
it. Upgrade every `rbtrfs` that reads the file (a timer may still run an old copy)
before you add it.

### The control socket

The daemon listens on `/run/rbtrfs-status/control.sock`. Each connection sends one
JSON line and gets one back:

    {"cmd":"status"}
    {"cmd":"backup_now"}                    (every profile in `profiles`)
    {"cmd":"backup_now","profile":"home"}
    {"cmd":"cancel"}

The daemon checks who is asking with the socket's peer credentials. `cancel` sends
SIGTERM to the run, as `systemctl stop` would, and the run still finishes its post
hooks. It also cancels a run the daemon did not start, such as one from the timer.

### Installing it

    sudo cp contrib/systemd/rbtrfs-daemon.service /etc/systemd/system/
    sudo systemctl daemon-reload
    sudo systemctl enable --now rbtrfs-daemon.service

The backups the daemon starts get the profile's priority settings (`nice`,
`io_priority`, `cpu_weight`, `io_weight`), the same as a run from a shell. Edit the
path to `rbtrfs` if it is not in `/usr/local/bin`.

## The tray icon

`rbtrfs-tray` puts an icon in the system tray of KDE Plasma and other desktops that
support StatusNotifierItem. On GNOME this needs the AppIndicator extension. It runs
as your user, without privileges. Build it with `--features tray`
([Install](install.md#the-tray-icon)).

The icon is a wedge of cheese when all is well, and a block of butter (with a knife in
it) while a backup runs, with a progress bar underneath. The cheese is grey before the
first backup, and gets an orange badge after a backup in which files vanished, or a
red one after a failed or interrupted backup, or when the last good backup is overdue.
A backup is overdue after twice the daemon's `interval`, or after `--overdue` (default
`1d`) when the daemon does not schedule.

Hover over it for the progress and the last and next backup, or left-click for the
same as a notification. The menu has:

- **Back up now**: through the daemon, or `systemctl start rbtrfs.service` without
  one. With several profiles and the daemon, a submenu picks one or all.
- **Cancel running backup**: through the daemon, or `systemctl stop rbtrfs.service`.
- **Recent runs**: the last ten.
- **Show log**: the daemon's (or the service's) journal in a terminal (`$TERMINAL`,
  konsole, xdg-terminal-exec, gnome-terminal or xterm).

A failed, interrupted or partial run brings up a desktop notification.
`--notify-success` adds one for every successful backup. `rbtrfs-tray --help` lists
the other options (`--profile`, `--service`, `--timer`, `--daemon-unit`).
`--export-icons DIR` writes the pictures as PNG files.

To start it with your session:

    cp contrib/systemd/rbtrfs-tray.service ~/.config/systemd/user/
    systemctl --user enable --now rbtrfs-tray.service

or copy `contrib/desktop/rbtrfs-tray.desktop` to `~/.config/autostart/`.

### Without the daemon: polkit

Without the daemon, "Back up now" and "Cancel" run `systemctl start` and `stop`,
which polkit lets only administrators do, after asking for a password.
`contrib/polkit/50-rbtrfs.rules` lets members of `wheel` start and stop
`rbtrfs.service` without asking. Copy it to `/etc/polkit-1/rules.d/` if you want that.
