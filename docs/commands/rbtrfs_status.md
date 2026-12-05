# rbtrfs status

Show the progress of a running backup and the result of the last backups.

Reads the files that `backup` and `forget` write in `/run/rbtrfs-status` and `/var/lib/rbtrfs`. Needs neither root nor the config file. Shows backups from the daemon, a systemd timer and a shell.

## Usage

```
rbtrfs status [OPTIONS]
```

## Options

### `--profile <PROFILE>`

Show only this profile. Default: every profile that has a record, and the daemon's profiles.

### `--json`

Print JSON instead of text.

### `-c, --config <CONFIG>`

Config file. Defaults to $RBTRFS_CONFIG, then /etc/rbtrfs/config.toml.
