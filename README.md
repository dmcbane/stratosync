# stratosync

<!-- Notice: remove from here -->

> [!WARNING]
> **Stratosync is below version 1.0, so expect beta quality.** Keep a separate backup of anything you can't replace. Before you try it:
>
> - **0.14.0 to 0.17.0 change a lot of the sync code.** They have passed their automatic tests, but have had very little everyday use yet. Large
>   transfers and changes made on other devices were also tested on a real Google Drive account, with 0.14.0. On OneDrive, listing was checked on a real account, but picking up
>   renames and deletions made on other devices has only automatic tests.
> - **0.17.0 has only been tried with Google Drive and a personal OneDrive.** Dropbox, S3, Nextcloud, SFTP, OneDrive for Business, SharePoint and
>   Google shared drives should work, but we haven't tried this version with them.
> - **0.17.0 has only been run on an Ubuntu-based x86_64 system.** We haven't tried its ARM64 builds, or its Fedora and Arch packages.
> - **Up to 0.14.0, resolving a conflict can delete your version.** After a conflict, the file has the cloud version and yours is in the `.conflict.` copy
>   next to it. `stratosync conflicts keep-local`, `merge` and the same choices in file manager menus use the wrong one, then delete the copy. Update to
>   0.15.0 before you use them.
> - **Deciding conflicts yourself is new in 0.15.0**, and the buttons in its notifications in 0.16.0. It's off unless you set `on_conflict = "ask"`. The
>   buttons were tried on one GNOME desktop, with small test conflicts on Google Drive. Several conflicts at once, other desktops, and the daily reminders new in 0.17.0 have only automatic tests.
> - **The first start can take a while.** Each drive is listed in full once: about an hour for 300,000 files. You can use your files meanwhile, but changes
>   made on other devices don't show up until it's done, and a restart begins the listing again.
> - **Google Drive allows several files with the same name in one folder.** Stratosync shows only one of them. The others stay safe in the cloud.
> - **OneDrive's Personal Vault can't be opened.** It's locked for all other programs.
> - **Local copies aren't encrypted.** Files you open are kept in `~/.cache/stratosync` as they are.
>
> Does it work for you, or doesn't it? [Please tell us](https://github.com/dmcbane/stratosync/issues), with your cloud service, your Linux distribution, the output of
> `stratosync --version` and what you did. Reports that something works help too. Logs (`stratosync daemon logs`) contain file names, so check them
> before you post them.

<!-- to here -->

**A first-class Linux cloud sync daemon** — on-demand virtual filesystem, multi-backend, conflict-aware.

Stratosync brings the OneDrive/Google Drive desktop experience to Linux: files appear immediately in your filesystem, data is fetched on-demand when you open a file, changes upload automatically in the background, and conflicts are preserved rather than silently destroyed.

```
~/GoogleDrive/                  ← FUSE3 virtual mount
├── Documents/
│   ├── report.pdf              ← hydrated (local cache)
│   └── draft.docx              ← placeholder (metadata only, fetched on open)
└── Photos/
    └── 2025/                   ← directory listing from remote index
```

## Why stratosync?

Linux has excellent cloud sync tools, but none that provide all three: **on-demand hydration**, **native filesystem integration**, and **conflict safety**.

| Approach | On-demand | Native FS | Conflict-safe | Multi-backend |
|----------|:---------:|:---------:|:-------------:|:-------------:|
| **stratosync** | yes | yes (FUSE) | yes | yes (70+ via rclone) |
| rclone mount | yes | yes (FUSE) | no | yes |
| rclone bisync | no (full copy) | no (CLI) | partial | yes |
| Insync / OverGrive | no | partial | partial | Google/OneDrive only |
| GNOME Online Accounts | no | GVFS only | no | limited |

**Use stratosync if you want to:**

- Access cloud files as a normal directory (`ls`, `cat`, `vim`, `cp` — any tool works)
- Avoid downloading your entire cloud storage locally
- Edit files and have changes sync automatically
- Keep working if two machines edit the same file (conflicts create `.conflict` siblings instead of overwriting)
- Use any of rclone's 70+ backends (Google Drive, OneDrive, Dropbox, S3, Nextcloud, SFTP, …)

## Status

**Version 0.16.0.** Phases 1–6 are functionally complete; the encrypted cache is deferred to a later version. Below 1.0, expect beta quality: see the notice at the top. The daemon provides:

- On-demand FUSE3 filesystem with bidirectional sync
- 3-way text merge for clean conflict resolution; `.conflict.*` siblings under `.stratosync-conflicts/` for everything else
- Delta-API polling (Google Drive `pageToken`, OneDrive `/delta`)
- Pin/unpin for offline; range-read fast path; readdir prefetch
- Live dashboard TUI (`stratosync dashboard`)
- Selective sync via per-mount `ignore_patterns`
- Bandwidth scheduling via per-mount `upload_window`
- File versioning with CLI list/restore
- Prometheus `/metrics` endpoint (opt-in)
- Nautilus emblem extension and `stratosync-tray` system-tray indicator
- Distribution packages (`.deb`, `.rpm`, Arch `PKGBUILD`) for x86_64 and ARM64

See the [CHANGELOG](CHANGELOG.md) for release-by-release detail.

## Documentation

- **[Installation guide](docs/installation.md)** — prerequisites, build/install, systemd, first mount.
- **[Usage guide](docs/usage.md)** — daily workflow, every CLI command, selective sync, bandwidth schedules, versioning, dashboard, conflicts.
- **[Configuration reference](docs/architecture/08-config.md)** — every TOML setting, with examples and limitations.
- **[Architecture](docs/architecture/01-overview.md)** — design docs (FUSE layer, sync engine, state DB, backend, conflicts, cache).
- **[Roadmap](docs/ROADMAP.md)** — what shipped and what's next.

## Quick start

```bash
# 1. Configure your cloud provider via rclone (one-time)
rclone config
rclone lsd <remote>:    # verify connectivity

# 2. Install
git clone https://github.com/dmcbane/stratosync
cd stratosync
./install.sh

# 3. Edit ~/.config/stratosync/config.toml — at minimum, set name/remote/mount_path

# 4. Start the daemon
systemctl --user start stratosyncd
ls ~/GoogleDrive/
```

For the full walkthrough, see **[docs/installation.md](docs/installation.md)**.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for build instructions, testing guide, and code layout.

## License

Licensed under either of

- [Apache License, Version 2.0](LICENSE-APACHE)
- [MIT License](LICENSE-MIT)

at your option.
