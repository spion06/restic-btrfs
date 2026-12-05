# rbtrfs restore

Restore a whole subvolume, or any path below one, from a backup.

Writes the *contents* of the recorded path `--subvol` directly into `--target`: `--subvol /home --target /mnt/r` gives `/mnt/r/alice/...`. If `--subvol` is a file, `--target` becomes that file. The target is created if it doesn't exist. Files that already exist in it are overwritten; files that are not in the backup are left alone.

Run it as root to restore ownership. With `--as-subvolume` the target is created as a new btrfs subvolume. Subvolumes that were nested inside the original come back as plain directories.

To copy out a few files or directories, or to make sure nothing is overwritten, use `rbtrfs cp`.

## Usage

```
rbtrfs restore [OPTIONS] --subvol <SUBVOL> --target <TARGET> <SNAPSHOT>
```

## Arguments

### `<SNAPSHOT>`

Snapshot ID, or `latest` for the newest backup from this host.

## Options

### `--profile <PROFILE>`

Profile to use from the config file.

Default: `default`

### `--subvol <SUBVOL>`

Recorded path to restore: a subvolume such as `/home`, or any directory or file below one, such as `/home/alice/projects`.

### `--target <TARGET>`

Directory to write the contents into (or the file to write, if `--subvol` is a file).

### `--host <HOST>`

Take `latest` from this host instead of the current one. Useful when restoring onto a rebuilt machine.

### `--any-host`

Take `latest` from any host.

### `--as-subvolume`

Create the target as a new btrfs subvolume. Needs root, and the target must be on btrfs and must not exist.

### `--by-name`

Restore owners by user and group name instead of numeric ID. Numeric IDs are the default: they are right for a restore onto the same system or a rebuilt one with the same IDs, and don't depend on the names existing.

### `-c, --config <CONFIG>`

Config file. Defaults to $RBTRFS_CONFIG, then /etc/rbtrfs/config.toml.
