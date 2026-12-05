# rbtrfs cp

Copy files and directories out of a backup, like `cp -r`.

The sources are recorded paths in the backup; the destination is local. If the destination is an existing directory or ends in `/`, each path is copied into it under its own name: `rbtrfs cp latest /etc/fstab /home/alice/notes ./out/` gives `./out/fstab` and `./out/notes/...`. With a single path, the destination can also be a new name: `rbtrfs cp latest /etc/fstab /tmp/fstab.old`. Copying a directory into one that already exists merges the two.

Nothing is written if a path is missing from the backup or if a file would be overwritten; `--force` overwrites existing files. Mode and modification time are kept. As root the owners are restored too, by numeric ID unless `--by-name`; `--no-owner` leaves the copies owned by you.

## Usage

```
rbtrfs cp [OPTIONS] <SNAPSHOT> <SRC>... <DEST>
```

## Arguments

### `<SNAPSHOT>`

Snapshot ID, or `latest` for the newest backup from this host.

### `<SRC>`

Recorded paths to copy, for example `/home/alice/notes`.

### `<DEST>`

Local directory to copy into, or the new name for a single path.

## Options

### `--profile <PROFILE>`

Profile to use from the config file.

Default: `default`

### `--host <HOST>`

Take `latest` from this host instead of the current one.

### `--any-host`

Take `latest` from any host.

### `--force`

Overwrite files that already exist at the destination.

### `--by-name`

Restore owners by user and group name instead of numeric ID.

### `--no-owner`

Don't restore owners, even as root: the copies belong to you.

### `-c, --config <CONFIG>`

Config file. Defaults to $RBTRFS_CONFIG, then /etc/rbtrfs/config.toml.
