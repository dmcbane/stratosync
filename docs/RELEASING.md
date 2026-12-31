# Releasing stratosync

Releases are tag-driven. `.github/workflows/release.yml` triggers on every
push of a tag matching `v*`, builds binaries for x86_64 and aarch64 via
`cross`, packages them as a tarball / `.deb` / `.rpm`, and creates a GitHub
Release with all artifacts attached and auto-generated release notes.

## Cutting a normal release

1. **Decide the version**: plain `0.MINOR.PATCH`, without `-beta.N` or other
   suffixes. Everything below 1.0 is understood to be beta quality.
   - `0.15.0` — new features or larger changes
   - `0.14.1` — fixes on top of an existing minor

2. **Bump the workspace version** in `Cargo.toml`:
   ```toml
   [workspace.package]
   version = "0.14.1"
   ```
   `cargo build` will re-resolve `Cargo.lock` automatically; commit both files.

3. **Bump the source-package versions** under `contrib/packaging/`. The
   release workflow doesn't read these files, so nothing fails if they go
   stale. For `0.14.1`:

   | File | What to change |
   |------|----------------|
   | `rpm/stratosync.spec` | `upstream_version` and `Version` → `0.14.1`; reset `Release` to `1%{?dist}`; add a `%changelog` entry |
   | `debian/changelog` | New top entry, version `0.14.1-1` |
   | `aur/PKGBUILD` | `pkgver` → `0.14.1` (fallback for when no git tag is found) |

   If the minimum Rust version changed, also update `BuildRequires` in the
   spec, `Build-Depends` in `debian/control`, and the `msrv` job in
   `.github/workflows/ci.yml`.

4. **Close out the CHANGELOG section.** Put `## [0.14.1] - YYYY-MM-DD` below
   `## [Unreleased]`, which stays at the top for the next cycle.

   **Update the notice** at the top of `README.md` and `docs/index.html`: remove
   what is solved or has been tried since, add new known issues. Both have the
   same text.

5. **Land the version-bump PR** through the normal review process. Don't
   tag uncommitted main.

6. **Tag and push** from `main` after the PR merges:
   ```bash
   git checkout main && git pull --ff-only
   git tag -a v0.14.1 -m "Stratosync v0.14.1"
   git push origin v0.14.1
   ```

7. **Watch the workflow:**
   ```bash
   gh run watch $(gh run list --workflow=release.yml --limit 1 --json databaseId -q '.[0].databaseId')
   ```
   On success the artifacts land at:
   `https://github.com/dmcbane/stratosync/releases/tag/v0.14.1`

8. **Write the release notes.** The generated ones only list pull requests:
   ```bash
   gh release edit v0.14.1 --notes-file notes.md
   ```

9. **Verify** by downloading one of the artifacts on a clean box and
   running `stratosync --version` / `stratosyncd --version`. Both should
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
git tag -d v0.14.1                    # delete locally
git push origin :refs/tags/v0.14.1    # delete remotely
git tag -a v0.14.1 -m "Stratosync v0.14.1"
git push origin v0.14.1               # re-triggers release.yml
```

If a GitHub Release was already created and contains attached artifacts,
delete it via the web UI first (the `gh release delete` command works
too), or the `softprops/action-gh-release` step will refuse to overwrite.

For a release that's already been distributed, **don't move the tag** —
cut a new patch release (e.g. `v0.14.2`) instead. The `Cargo.toml`
SemVer pin discipline will protect downstream consumers.

## Updating download URLs in docs

`docs/index.html` and `docs/installation.md` link to one specific release
(`releases/download/vVERSION/...`), so the links keep working after later
releases but point at an old version until bumped. Update them as part of the
version-bump PR; they go live once the release is published.
