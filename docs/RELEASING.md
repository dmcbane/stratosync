# Releasing stratosync

Releases are tag-driven. `.github/workflows/release.yml` triggers on every
push of a tag matching `v*`, builds binaries for x86_64 and aarch64 via
`cross`, packages them as a tarball / `.deb` / `.rpm`, and creates a GitHub
Release with all artifacts attached and auto-generated release notes.

## Cutting a normal release

1. **Decide the version**, in Cargo SemVer form. Examples:
   - `0.12.0` — stable
   - `0.12.0-beta.1` — pre-release (the workflow doesn't flag it as one on GitHub)
   - `0.12.1` — patch on top of an existing minor

2. **Bump the workspace version** in `Cargo.toml`:
   ```toml
   [workspace.package]
   version = "0.12.0-beta.2"
   ```
   `cargo build` will re-resolve `Cargo.lock` automatically; commit both files.

3. **Bump the source-package versions** under `contrib/packaging/`. The
   release workflow doesn't read these files, so nothing fails if they go
   stale. Pre-releases are spelled differently in each format; for
   `0.12.0-beta.2`:

   | File | What to change |
   |------|----------------|
   | `rpm/stratosync.spec` | `upstream_version` → `0.12.0-beta.2`; `Version` → `0.12.0~beta.2`; reset `Release` to `1%{?dist}`; add a `%changelog` entry |
   | `debian/changelog` | New top entry, version `0.12.0~beta.2-1` |
   | `aur/PKGBUILD` | `pkgver` → `0.12.0beta.2` (fallback for when no git tag is found) |

   If the minimum Rust version changed, also update `BuildRequires` in the
   spec, `Build-Depends` in `debian/control`, and the `msrv` job in
   `.github/workflows/ci.yml`.

4. **Close out the CHANGELOG section.** Rename
   `## [0.12.0-beta.1] - YYYY-MM-DD` (the previous header) and add a new
   `## [Unreleased]` block above it for the next cycle, or — if you're
   keeping the simpler "latest in flight" pattern this repo currently uses
   — just rename the in-flight header from `unreleased` to today's date and
   start the next entry on top.

5. **Land the version-bump PR** through the normal review process. Don't
   tag uncommitted main.

6. **Tag and push** from `main` after the PR merges:
   ```bash
   git checkout main && git pull --ff-only
   git tag -a v0.12.0-beta.2 -m "Stratosync v0.12.0-beta.2"
   git push origin v0.12.0-beta.2
   ```

7. **Watch the workflow:**
   ```bash
   gh run watch $(gh run list --workflow=release.yml --limit 1 --json databaseId -q '.[0].databaseId')
   ```
   On success (~5 minutes) the artifacts land at:
   `https://github.com/dmcbane/stratosync/releases/tag/v0.12.0-beta.2`

8. **Verify** by downloading one of the artifacts on a clean box and
   running `stratosync version` / `stratosyncd --version`. Both should
   report the new version.

## What ships in each release

Per arch (`x86_64`, `aarch64`):
- `stratosync-VERSION-linux-ARCH.tar.gz` — portable bundle with binaries +
  systemd unit + Nautilus extension + license/readme.
- `stratosync_VERSION_ARCH.deb` — Debian/Ubuntu package.
- `stratosync-VERSION-1.ARCH.rpm` — Fedora/RHEL package.

The Arch `PKGBUILD` (`stratosync-git`) tracks `main` and is independent of the
release pipeline. It is not published on the AUR.

## Recovering from a botched release

If the workflow fails or the artifacts are wrong, the cleanest fix is to
**move the tag**. This is safe when no one has pulled the broken release
yet (artifacts didn't get uploaded if the workflow failed early).

```bash
# 1. Land the fix on main as a normal PR.

# 2. After merge, pull and move the tag:
git checkout main && git pull --ff-only
git tag -d v0.12.0-beta.1                    # delete locally
git push origin :refs/tags/v0.12.0-beta.1    # delete remotely
git tag -a v0.12.0-beta.1 -m "Stratosync v0.12.0-beta.1"
git push origin v0.12.0-beta.1               # re-triggers release.yml
```

If a GitHub Release was already created and contains attached artifacts,
delete it via the web UI first (the `gh release delete` command works
too), or the `softprops/action-gh-release` step will refuse to overwrite.

For a release that's already been distributed, **don't move the tag** —
cut a new patch release (e.g. `v0.12.0-beta.2`) instead. The `Cargo.toml`
SemVer pin discipline will protect downstream consumers.

## Updating download URLs in docs

`docs/index.html` and `docs/installation.md` link to one specific release
(`releases/download/vVERSION/...`), so the links keep working after later
releases but point at an old version until bumped. Update them as part of the
version-bump PR; they go live once the release is published.

GitHub replaces `~` with `.` in asset names, so the RPM for `0.12.0-beta.2` is
downloaded as `stratosync-0.12.0.beta.2-1.x86_64.rpm`.
