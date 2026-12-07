# Release

How TTAM releases are made and reach users. GitHub Releases is built; every other channel is a
plan, and the owner decides on publication and registry ownership. Nothing goes to a registry
(`publish = false` in `Cargo.toml`).

## GitHub Releases

`.github/workflows/release.yml` makes a release from a pushed tag `v<version>`, where the version
is `Cargo.toml`'s and the tag is on a commit on main. Only the owner decides that a tag is made.

- **Assets.** `ttam-<version>-<platform>.tar.gz` for `linux-x64`, `linux-arm64` and
  `darwin-arm64`, `ttam-<version>-win-x64.zip`, and `SHA256SUMS` naming every archive. Each
  archive holds one folder, `ttam-<version>-<platform>/`, with the binary, `LICENSE` and
  `THIRD-PARTY-LICENSES.txt`. Other programs may pin a release by these names, so they stay.
- **Build.** Each binary is built once from the tagged commit on its own system (`ubuntu-24.04`,
  `ubuntu-24.04-arm`, `macos-15`, `windows-2025`), with `--locked`, the pinned toolchain and no
  build cache. The Linux binaries are built on those runners inside PyPA's `manylinux_2_28` image
  of their architecture (AlmaLinux 8, glibc 2.28, GCC 14), pinned by digest, so they link against
  a real glibc 2.28: the floor of Node's official Linux binaries too. The tests run on the Arm
  Linux runner, as no other workflow builds for Arm, and the terminal check runs both Linux
  binaries that are shipped. The Windows binary carries its C runtime (`.cargo/config.toml`).
- **Notices.** cargo-about writes the licence notices of every crate the binaries are built from.
  `scripts/release/about.toml` lists the licences TTAM can ship under; a crate under any other
  licence stops the release until the owner decides. The copyright notices in the crates' source
  file headers and vendored licence files that their licence texts lack follow, under each crate
  (`scripts/release/source-notices.txt`): the release stops when a crate carries one that the
  packaged notices lack.
- **Archives.** One job packs every archive with `scripts/release/package.py`: fixed order, the
  commit's time, fixed permissions and no owner, so the same binaries give the same archive bytes.
- **Checks.** Each archive is unpacked on its own system, checked against `SHA256SUMS` and its
  file list, and runs `ttam --version` and `ttam --demo --once`. A Linux binary must need no
  glibc symbol newer than 2.28, and runs both commands again in a Debian 10 container (glibc
  2.28), pinned by digest.
- **Trust.** Every archive gets a GitHub artifact attestation, signed through Sigstore's public
  instance. No long-lived secret or signing key exists; only the attesting job can mint an OIDC
  token and only the publishing job can write to the repository.
- **Publishing.** The release is made as a draft, gets every file it lacks and is then
  published, as a prerelease when the version has a prerelease part. Its notes are a fixed head
  (what TTAM is, how to install and check an archive) and GitHub's list of the changes since the
  last release. A rerun resumes, and a file a release already holds must be the same bytes:
  nothing is overwritten. A draft is published only when it holds exactly the archives and
  `SHA256SUMS`, with the prerelease flag of its version. A release that is already public is
  only checked: the same files, the same bytes.
- **Rehearsal.** A pull request that touches the release workflow, `scripts/release/`,
  `.cargo/`, the dependencies or the toolchain, and a manual start, run the same jobs without
  attesting or publishing.

## Channels that wait

1. Shell and PowerShell install commands for the GitHub releases.
2. **crates.io**, for `cargo install` from source.
3. **WinGet** and an **owned Homebrew tap**, with manifests generated from the release metadata.
   Acceptance in an external repository can lag a release.
4. **npm** is optional and never a release gate. If added, it is a thin wrapper that downloads the
   prebuilt payload and verifies it before running it.
5. Other stores and Linux package formats (deb, rpm, Flatpak, Snap, distribution repositories) are
   optional, never a release gate and never a promise to users.

Every channel uses the payloads of the GitHub release, built once.

## Trust for the channels that wait

- crates.io publishes through trusted publishing (OIDC), limited to this repository, its release
  workflow and a release environment. Its documented route needs one first publication before
  trust can be configured. npm, if added, uses trusted publishing too.
- If an installer or updater ever needs a signing key, TTAM gets its own, kept only in the release
  job. Windows code signing and macOS signing and notarisation are separate questions from
  attestations.
- A rerun never tries to overwrite a version a registry already holds. After publishing, a fresh
  install and an upgrade are verified on each channel.
- Each installation has one update owner: Cargo, Homebrew, WinGet or npm for what they installed,
  and the install route for a direct download. TTAM has no updater of its own that replaces files
  a package manager owns.
- The user's configuration survives updates and uninstalls.
- Secrets stay out of logs, command arguments, commits and published files; real session data
  stays out of tests, screenshots, packages and release notes.

## Platforms

- **macOS** (Apple silicon) ships in the GitHub releases, unsigned. Its process backend shows the
  sessions of every agent app TTAM knows and ends them as on the other systems. The sign-ins
  Claude Code, Antigravity and Cursor keep in the keychain are read only with `[usage] keychain`
  turned on, which is off by default until the app is signed and on by default from then. Signing
  and notarisation, and Homebrew on macOS, are still to come.
- **Arm Linux** is built and tested in CI but was not checked against a real agent app.
- The Linux binaries need glibc 2.28 or later. There is no musl build.
- Further architectures are a later decision.
