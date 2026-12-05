# rbtrfs daemon

Run as a service that starts backups on a schedule or on request.

Runs `rbtrfs backup` for each profile in the `[daemon]` table of the config file, and then `rbtrfs forget --prune` unless `forget = false`. The next backup is due `interval` after the last backup finished, also if a timer or a shell started that backup. If `interval` is not set, the daemon starts backups only when the tray icon asks for one. The tray icon and `rbtrfs status` connect to the daemon through `/run/rbtrfs-status/control.sock`.

Needs root. SIGHUP reads the config file again. SIGTERM stops the daemon. A running backup continues in its own systemd unit, and the next daemon finds it. This also applies after a crash.

## Usage

```
rbtrfs daemon [OPTIONS]
```

## Options

### `-c, --config <CONFIG>`

Config file. Defaults to $RBTRFS_CONFIG, then /etc/rbtrfs/config.toml.
