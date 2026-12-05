# rbtrfs daemon

Run as a service: start backups on a schedule or on request.

Starts `rbtrfs backup` (then `rbtrfs forget --prune`) for the profiles in the config's `[daemon]` table every `interval`, counting from the last backup, whoever started it. Without an `interval` it schedules nothing and only runs backups asked for through its socket, so a systemd timer can keep scheduling. The tray icon and `rbtrfs status` talk to it over `/run/rbtrfs-status/control.sock`.

Needs root. SIGHUP reloads the config; SIGTERM stops a running backup (after its post hooks) and exits.

## Usage

```
rbtrfs daemon [OPTIONS]
```

## Options

### `-c, --config <CONFIG>`

Config file. Defaults to $RBTRFS_CONFIG, then /etc/rbtrfs/config.toml.
