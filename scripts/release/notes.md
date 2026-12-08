**TTAM {version}: your coding agents at a glance.** A terminal monitor for the Claude Code, Codex, Antigravity, Cursor CLI and Grok CLI sessions on your machine, by TumbleToad.

| System | TTAM | The core, for an app that embeds TTAM |
|---|---|---|
| Linux x86-64 | `ttam-{version}-linux-x64.tar.gz` | `ttam-core-{version}-linux-x64.tar.gz` |
| Linux Arm | `ttam-{version}-linux-arm64.tar.gz` | `ttam-core-{version}-linux-arm64.tar.gz` |
| macOS on Apple silicon | `ttam-{version}-darwin-arm64.tar.gz` | `ttam-core-{version}-darwin-arm64.tar.gz` |
| Windows x86-64 | `ttam-{version}-win-x64.zip` | `ttam-core-{version}-win-x64.zip` |

`ttam-core` is the program another app starts and talks JSON Lines with, as with `ttam query`. `ttam-json-{version}.tar.gz` is the JSON contract they speak: the JSON Schemas of what they write (`schemas/`) and two recorded conversations to replay (`conversations/`).

The Linux archives need glibc 2.28 or later (Debian 10, Ubuntu 20.04, RHEL 8 and later). `linux-arm64` is built and tested in CI but was not checked against a real agent app.

**Check, then unpack.** Download your archive and `SHA256SUMS` into one folder and run these there. The first command checks the archive against `SHA256SUMS`; the second, with the [GitHub CLI](https://cli.github.com), that this repository's release workflow built it from the tag `v{version}`.

Linux and macOS:

```sh
archive=ttam-{version}-linux-x64.tar.gz    # or linux-arm64, or darwin-arm64 on macOS, or another archive
sha256sum --ignore-missing -c SHA256SUMS   # on macOS: shasum -a 256 --ignore-missing -c SHA256SUMS
gh attestation verify "$archive" --repo {repo} --signer-workflow {repo}/.github/workflows/release.yml --source-ref refs/tags/v{version}
tar -xzf "$archive"
```

Windows, in PowerShell (the second line prints `True`):

```powershell
$zip = "ttam-{version}-win-x64.zip"   # or another archive
(Get-FileHash $zip).Hash.ToLower() -eq ((Select-String -Path SHA256SUMS -SimpleMatch "  $zip").Line -split ' ')[0]
gh attestation verify $zip --repo {repo} --signer-workflow {repo}/.github/workflows/release.yml --source-ref refs/tags/v{version}
Expand-Archive $zip -DestinationPath .
```

Then put `ttam` (`ttam.exe` on Windows) from the unpacked folder on your PATH. The macOS binary is not signed yet: if a browser downloaded the archive, run `xattr -d com.apple.quarantine ttam-{version}-darwin-arm64/ttam` once.
