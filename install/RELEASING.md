# Releasing Omakai

A release is a `v<version>` tag. `.github/workflows/release.yml` does the rest.

## Cut a release

1. Set `version` under `[workspace.package]` in `Cargo.toml` (plain `X.Y.Z`; a
   pacman version cannot hold a hyphen), run `cargo build` so `Cargo.lock`
   follows, and set the same version in `shell-plugin/manifest.json`.
2. Commit, push, wait for CI.
3. Tag and push the tag:

   ```
   git tag v0.2.0 && git push origin v0.2.0
   ```

## What the workflow does

In an `archlinux:base-devel` container, as a non-root user:

1. Fails unless the tag is `v` + the version in `Cargo.toml`.
2. `cargo build --release --locked -p omakaid -p omakai-cli`, then `cargo test --workspace`.
3. `install/make-release.sh` writes `omakai-<version>-x86_64-linux.tar.gz` and its `.sha256`.
4. `install/aur/update-pkgbuild.sh` writes `PKGBUILD` (version, download URL,
   checksum) and `.SRCINFO`; `makepkg` builds `omakai-bin` from them and the
   tarball; the package is installed and `omakai --version` run; `namcap`
   reports (never fails the run).
5. Publishes the GitHub release with the tarball, the `.sha256` and the
   `.pkg.tar.zst`, downloads the tarball back to check it, then pushes
   `PKGBUILD` and `.SRCINFO` to the AUR.

Nothing is published before step 4 passes. Without the `AUR_SSH_PRIVATE_KEY`
secret the AUR push is skipped and the run still succeeds. `PKGBUILD` and
`.SRCINFO` are in the run's artifacts either way.

Running the workflow by hand on a branch does steps 2 to 4 and publishes
nothing. Running it by hand with a tag chosen as the ref releases that tag
again, replacing the release files.

## One-time setup

- The repository is public: the AUR package downloads the tarball from its
  releases. If it is not, the workflow warns and leaves the AUR alone.
- A `LICENSE` file at the repository root (the package is MIT). Without it the
  release works but ships no license file, and the workflow warns.
- AUR access:

  ```
  ssh-keygen -t ed25519 -N "" -C "omakai release" -f aur_key
  gh secret set AUR_SSH_PRIVATE_KEY < aur_key      # in the GitHub repository
  ```

  Paste `aur_key.pub` into *My Account → SSH Public Key* of the AUR account
  that maintains `omakai-bin`, then delete both files. The first push creates
  the AUR package. Optional repository variables `AUR_GIT_NAME` and
  `AUR_GIT_EMAIL` set the author of the AUR commits.

The GitHub repository name lives in one place, `_repo` in `install/aur/PKGBUILD`;
the workflow overrides it with the repository it runs in.

## Without GitHub

On an x86_64 Arch machine, from the repository root:

```
cargo build --release --locked -p omakaid -p omakai-cli
cargo test --workspace --locked
install/make-release.sh --bin-dir target/release --out dist
install/aur/update-pkgbuild.sh <version> dist/omakai-<version>-x86_64-linux.tar.gz --out dist/aur
cp dist/omakai-<version>-x86_64-linux.tar.gz dist/aur/ && (cd dist/aur && makepkg -f)
```

`make-release.sh` refuses binaries that are not x86_64 Linux ELF, and gives the
same tarball for the same inputs (set `SOURCE_DATE_EPOCH` to choose the file
times). To try the tarball without a package:
`install/install.sh --from-release dist/omakai-<version>-x86_64-linux.tar.gz`.

A packaging-only fix to a published version: run `update-pkgbuild.sh` with
`--pkgrel 2` and push `PKGBUILD` and `.SRCINFO` to
`ssh://aur@aur.archlinux.org/omakai-bin.git` (branch `master`) by hand.
