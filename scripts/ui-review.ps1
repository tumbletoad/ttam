#!/usr/bin/env pwsh
<#
.SYNOPSIS
Render TTAM's synthetic review frames and screenshot them for visual review.

.DESCRIPTION
1. Runs `cargo run --example render_frames`, which draws every scenario through
   the production renderer with the frozen synthetic demo fixture.
2. Screenshots each HTML frame with headless Edge (Fira Code 14 px, dark
   background).
3. With -Compare, also screenshots an earlier render's frames (for example one
   made from another commit) and builds before/after pairs for every scenario
   that exists in both.

Output goes to target/ui-review by default, ignored with the build output.
Only synthetic data is rendered. Edge runs headless with its own throwaway
profile, so no existing browser window, tab or profile is touched.

.EXAMPLE
pwsh scripts/ui-review.ps1

.EXAMPLE
# Before/after: render the old commit's frames first, then compare.
git worktree add ../ttam-before <old-commit>
cargo run --manifest-path ../ttam-before/Cargo.toml --example render_frames -- "$PWD/target/ui-review-before/frames"
pwsh scripts/ui-review.ps1 -Compare target/ui-review-before/frames
#>
param(
    [string]$Out = 'target/ui-review',
    [string]$Compare = '',
    [switch]$SkipRender
)
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path $PSScriptRoot -Parent)

$frames = Join-Path $Out 'frames'
$png = Join-Path $Out 'png'
New-Item -ItemType Directory -Force $frames, $png | Out-Null

if (-not $SkipRender) {
    $cargoCommand = (Get-Command cargo -ErrorAction SilentlyContinue).Source
    if (-not $cargoCommand) {
        $cargoCommand = Join-Path $env:USERPROFILE '.cargo/bin/cargo.exe'
    }
    if (-not (Test-Path -LiteralPath $cargoCommand)) { throw 'Rust cargo was not found on PATH or in the rustup user directory' }
    & $cargoCommand run --quiet --example render_frames -- $frames
    if ($LASTEXITCODE -ne 0) { throw 'render_frames failed' }
}

$edge = @(
    "${env:ProgramFiles(x86)}\Microsoft\Edge\Application\msedge.exe",
    "$env:ProgramFiles\Microsoft\Edge\Application\msedge.exe"
) | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $edge) { throw 'Microsoft Edge was not found' }
$edgeProfile = Join-Path ([IO.Path]::GetTempPath()) 'ttam-ui-review-edge'

function Get-PngSize([string]$Path) {
    $b = [IO.File]::ReadAllBytes($Path)
    $w = [int]$b[16] * 16777216 + [int]$b[17] * 65536 + [int]$b[18] * 256 + [int]$b[19]
    $h = [int]$b[20] * 16777216 + [int]$b[21] * 65536 + [int]$b[22] * 256 + [int]$b[23]
    return @($w, $h)
}

# A percent-encoded file:/// URL, so spaces and '#' in the path survive.
function ConvertTo-FileUrl([string]$Path) {
    return ([Uri](Resolve-Path -LiteralPath $Path).Path).AbsoluteUri
}

function Save-Screenshot([string]$Html, [string]$Png, [int]$Width, [int]$Height) {
    $url = ConvertTo-FileUrl $Html
    $target = [IO.Path]::GetFullPath($Png, (Get-Location).Path)
    Remove-Item -LiteralPath $target -ErrorAction SilentlyContinue
    # Start-Process joins -ArgumentList with spaces and does not quote, so
    # every path-valued argument and the URL carry their own quotes.
    # Wait for Edge itself (it can return before the file is written), but
    # never longer than 30 s; a stuck instance is stopped by its own profile.
    $process = Start-Process -FilePath $edge -PassThru -WindowStyle Hidden -ArgumentList @(
        '--headless=new', '--disable-gpu', '--hide-scrollbars', '--no-first-run',
        '--no-default-browser-check', "--user-data-dir=`"$edgeProfile`"",
        '--force-device-scale-factor=1', "--window-size=$Width,$Height",
        "--screenshot=`"$target`"", "`"$url`""
    )
    if (-not $process.WaitForExit(30000)) { Stop-ReviewEdge }
    $deadline = (Get-Date).AddSeconds(5)
    while (-not (Test-Path -LiteralPath $target) -and (Get-Date) -lt $deadline) { Start-Sleep -Milliseconds 100 }
    if (-not (Test-Path -LiteralPath $target)) { throw "screenshot failed: $Html" }
}

# Stop only the headless instances that use this script's throwaway profile.
function Stop-ReviewEdge {
    Get-CimInstance Win32_Process -Filter "Name='msedge.exe'" |
        Where-Object { $_.CommandLine -like "*$edgeProfile*" } |
        ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
}

# Screenshot every sized HTML frame in $From into $To.
function Save-Frames([string]$From, [string]$To) {
    New-Item -ItemType Directory -Force $To | Out-Null
    $count = 0
    foreach ($file in Get-ChildItem -LiteralPath $From -Filter '*.html') {
        if ($file.BaseName -notmatch '-(\d+)x(\d+)') { continue }
        $cols = [int]$Matches[1]; $rows = [int]$Matches[2]
        # Headless Edge can stall on tiny windows; those frames are text-reviewed.
        if ($cols -lt 20 -or $rows -lt 5) { continue }
        $width = [int][math]::Ceiling($cols * 8.45 + 24)
        $height = $rows * 17 + 24
        Save-Screenshot $file.FullName (Join-Path $To "$($file.BaseName).png") $width $height
        $count++
    }
    return $count
}

# Share one caption line. A long scenario name must never move or stretch either screenshot.
function Save-Pair([string]$Left, [string]$Right, [string]$Page, [string]$Png) {
    $a = Get-PngSize $Left
    $b = Get-PngSize $Right
    $leftUrl = [Net.WebUtility]::HtmlEncode((ConvertTo-FileUrl $Left))
    $rightUrl = [Net.WebUtility]::HtmlEncode((ConvertTo-FileUrl $Right))
    $name = [Net.WebUtility]::HtmlEncode([IO.Path]::GetFileNameWithoutExtension($Left))
    $light = (Split-Path $Png -Leaf) -like 'light-*'
    $pageBg = if ($light) { '#e4e4e4' } else { '#101012' }
    $pageFg = if ($light) { '#444444' } else { '#9e9e9e' }
    @"
<!doctype html><html><head><meta charset="utf-8"><style>
html,body{margin:0;background:$pageBg;color:$pageFg;font:13px/18px 'Fira Code',Consolas,monospace}
figure{margin:12px;width:max-content}
figcaption{display:flex;justify-content:space-between;gap:12px;contain:inline-size;margin-bottom:6px}
span{overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
div{display:flex;gap:16px;align-items:start}
</style></head><body><figure>
<figcaption>before<span>$name</span>after</figcaption>
<div><img src="$leftUrl" alt="before"><img src="$rightUrl" alt="after"></div>
</figure></body></html>
"@ | Set-Content -LiteralPath $Page -Encoding utf8
    $width = $a[0] + $b[0] + 16 + 24
    $height = [math]::Max($a[1], $b[1]) + 24 + 24
    Save-Screenshot $Page $Png $width $height
}

$shots = Save-Frames $frames $png

Write-Host "screenshots: $shots in $png"

# Before/after: an earlier render (left) and this one (right), per scenario.
if ($Compare) {
    $beforePng = Join-Path $Out 'before-png'
    $compareDir = Join-Path $Out 'compare'
    New-Item -ItemType Directory -Force $compareDir | Out-Null
    $before = Save-Frames $Compare $beforePng
    $matched = 0
    foreach ($old in Get-ChildItem -LiteralPath $beforePng -Filter '*.png') {
        $new = Join-Path $png $old.Name
        if (-not (Test-Path -LiteralPath $new)) { continue }
        Save-Pair $old.FullName $new `
            (Join-Path $compareDir "$($old.BaseName).html") (Join-Path $compareDir $old.Name)
        $matched++
    }
    Write-Host "before: $before screenshots in $beforePng; before/after pairs: $matched in $compareDir"
}
