# Release

How TTAM releases are made and reach users. This is a plan, not a claim of readiness: nothing is
published yet (`publish = false` in `Cargo.toml`). The owner decides on publication and registry
ownership.

## Before the first release

- Name and trademark screening, a licence check and the release metadata (see
  [Before the public 0.1.0](roadmap.md#before-the-public-010)).
- The checks run in CI on Linux and Windows, as `AGENTS.md` describes under "Verify and merge".

## Channels

One pipeline builds each platform's payload once, from a known commit, and every channel uses
those payloads.

1. **GitHub Releases** with prebuilt Linux and Windows binaries, checksums, and shell and
   PowerShell install commands. Running TTAM never requires Rust.
2. **crates.io**, for `cargo install` from source.
3. **WinGet** and an **owned Homebrew tap**, with manifests generated from the release metadata.
   Acceptance in an external repository can lag a release. The tap starts with the qualified Linux
   builds.
4. **npm** is optional and never a release gate. If added, it is a thin wrapper that downloads the
   prebuilt payload and verifies it before running it.
5. Other stores and Linux package formats (deb, rpm, Flatpak, Snap, distribution repositories) are
   optional, never a release gate and never a promise to users.

## Automation and trust

- cargo-dist is the candidate packaging tool: archives, shell and PowerShell installers, Homebrew
  formulae, MSI and optional npm wrappers. WinGet needs its own step. A generated workflow is
  checked against this plan, and no long-lived publishing token is kept because a template
  suggests one.
- crates.io publishes through trusted publishing (OIDC), limited to this repository, its release
  workflow and a release environment. Its documented route needs one first publication before
  trust can be configured. npm, if added, uses trusted publishing too.
- Every public release binary gets a GitHub artifact attestation. Release verification checks the
  expected repository, workflow, commit and digest.
- No maintained signing key is needed for this approach. If an installer or updater ever needs
  one, TTAM gets its own key, kept only in the release job. Windows code signing is a separate
  question from attestations.
- The release policy names the required checks, reviews, which commits may be released and the
  semantic version rules. After the initial setup a release runs unattended.

## Publishing a release

- Build each payload once. When the required checks and reviews pass, verify and attest the exact
  payloads, publish them, publish the crate and update the channel manifests. Then verify a fresh
  install and an upgrade on each channel.
- A rerun resumes a partial publication and never tries to overwrite a version a registry already
  holds.
- Secrets stay out of logs, command arguments, commits and published files; real session data
  stays out of tests, screenshots, packages and release notes.
- Each installation has one update owner: Cargo, Homebrew, WinGet or npm for what they installed,
  and the install route for a direct download. TTAM has no updater of its own that replaces files
  a package manager owns.
- The user's configuration survives updates and uninstalls.

## Platforms that wait

- **macOS** comes after the Linux and Windows releases and their process are established. Its
  process backend shows Claude Code and Codex sessions on Apple silicon, and each push to main
  builds `ttam-macOS-ARM64`. Still to come: ending a session, `ttam web`, checking Antigravity,
  Cursor and Grok there, and the keychain, where Claude Code, Antigravity and Cursor keep their
  sign-ins. macOS packages, signing and notarisation, and Homebrew on macOS wait for that.
- **More architectures** than x86-64 are a later decision.

## First steps

1. An unpublished rehearsal: the packaging workflow, its archives and installers, and a check of
   each package's file list.
2. Registry ownership, the first crate publication and workflow trust, before any automatic
   publication is switched on.
