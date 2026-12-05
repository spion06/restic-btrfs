# rbtrfs status

Show whether a backup is running, its progress, and how the last ones went.

Reads the status that `backup` and `forget` write while they run (`/run/rbtrfs-status`) and their run history (`/var/lib/rbtrfs`), so it needs neither root nor the config file. It also shows runs started from a systemd timer, a shell or the daemon.

## Usage

```
rbtrfs status [OPTIONS]
```

## Options

### `--profile <PROFILE>`

Only this profile. By default every profile that has run.

### `--json`

Print JSON instead of text.

### `-c, --config <CONFIG>`

Config file. Defaults to $RBTRFS_CONFIG, then /etc/rbtrfs/config.toml.
