# Publish a signed release for an existing tag.
#
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\publish-release.ps1 -Tag v0.3.5
#
# The GitHub Actions workflow (.github/workflows/release.yml) builds on every
# `v*` tag and opens a DRAFT release with unsigned binaries. This script takes
# that draft over:
#
#   1. delete the assets CI uploaded (they are unsigned, SmartScreen hates them)
#   2. upload the locally signed ones from dist\stage plus the installer
#   3. flip the release from draft to public
#
# It is idempotent: run it again after fixing a build and it will replace the
# assets instead of failing on "already exists".
#
# Notes:
# - The token comes from the git credential helper, the same one `git push`
#   uses. No token is stored in this file.
# - Anonymous API access cannot see drafts, so an unauthenticated run will look
#   like "release not found" even when CI is still building.

param(
    [Parameter(Mandatory = $true)][string]$Tag,
    [string]$Repo = 'KralisXC/ADL',
    [string]$Stage = 'E:\ADL\dist\stage',
    [string]$Setup,
    [switch]$KeepUnsigned,
    # Local proxy for api.github.com. Empty = auto-detect ($env:HTTPS_PROXY,
    # then Clash Verge's 7897). Keep this block ASCII-only: PS 5.1 reads .ps1 as
    # GBK and any UTF-8 CJK here breaks the param() parse.
    [string]$Proxy = ''
)

$ErrorActionPreference = 'Stop'

function Fail($text) { Write-Host "ERROR: $text" -ForegroundColor Red; exit 1 }
function Step($text) { Write-Host ""; Write-Host "=== $text ===" -ForegroundColor Cyan }

# ---- 0a. proxy ------------------------------------------------------------
#
# Required on this machine, not an optimisation: `git push` once reported
# `Connection timed out after 300046 ms` because git and Invoke-RestMethod were
# both dialling github.com:443 directly while Clash Verge only proxied system
# traffic. With the proxy the same call returns immediately.
if (-not $Proxy -and $env:HTTPS_PROXY) { $Proxy = $env:HTTPS_PROXY }
if (-not $Proxy -and $env:https_proxy) { $Proxy = $env:https_proxy }
if (-not $Proxy) {
    foreach ($p in 7897, 7890, 7891, 10809, 1080) {
        $ok = Test-NetConnection -ComputerName 127.0.0.1 -Port $p -InformationLevel Quiet -WarningAction SilentlyContinue
        if ($ok) { $Proxy = "http://127.0.0.1:$p"; break }
    }
}
if ($Proxy) {
    Write-Host "proxy: $Proxy" -ForegroundColor DarkGray
    $PSDefaultParameterValues['Invoke-RestMethod:Proxy'] = $Proxy
    $PSDefaultParameterValues['Invoke-WebRequest:Proxy'] = $Proxy
}
else {
    Write-Host 'proxy: none (direct; may hang if GitHub is unreachable)' -ForegroundColor Yellow
}

# ---- 0. token -------------------------------------------------------------
$in = "protocol=https`nhost=github.com`n`n"
$cred = $in | git credential fill 2>$null
$tok = ($cred | Select-String '^password=').ToString() -replace '^password=', ''
if (-not $tok) { Fail 'no github token from git credential fill' }
$headers = @{
    Authorization = "token $tok"
    Accept        = 'application/vnd.github+json'
    'User-Agent'  = 'adl-publish'
}

# ---- 1. find the draft release -------------------------------------------
#
# `GET /releases/tags/<tag>` does NOT return drafts - GitHub answers 404 for
# them. CI always opens the release as a draft, so that endpoint can never see
# the thing we came to publish. Walk the release list instead.
Step "release $Tag"
$rel = $null
$list = Invoke-RestMethod "https://api.github.com/repos/$Repo/releases?per_page=30" -Headers $headers
foreach ($x in $list) {
    if ($x.tag_name -eq $Tag) { $rel = $x; break }
}
if (-not $rel) {
    Fail "no release for $Tag yet - the CI run may still be building (or the tag was never pushed)"
}
Write-Host ("id={0} draft={1} assets={2}" -f $rel.id, $rel.draft, $rel.assets.Count)
if (-not $rel.draft) { Write-Host '   (already public, will just replace assets)' -ForegroundColor Yellow }

# ---- 2. clear the old assets ---------------------------------------------
#
# 🔴 只删 Windows 那三个（未签名的 exe + 旧的安装包），**留着 macOS 的 zip**。
# 那个 zip 只能在 Mac 上构建，我们本机没法重造；无差别清空资产等于把它删掉，
# 而 `release-macos` job 已经跑完、不会再来补一次。
Step 'delete stale windows assets'
$replace = @('adl-gui.exe', 'adl.exe', "ADL-Setup-$($Tag.TrimStart('v')).exe")
foreach ($a in $rel.assets) {
    if ($replace -contains $a.name) {
        Write-Host ("  - {0} ({1:N1} MB)" -f $a.name, ($a.size / 1MB))
        Invoke-RestMethod "https://api.github.com/repos/$Repo/releases/assets/$($a.id)" `
            -Method Delete -Headers $headers | Out-Null
    }
    else {
        Write-Host ("  = {0} ({1:N1} MB) kept" -f $a.name, ($a.size / 1MB)) -ForegroundColor DarkGray
    }
}

# ---- 3. upload the signed ones -------------------------------------------
Step 'upload'
$files = @()
foreach ($n in 'adl-gui.exe', 'adl.exe') {
    $p = Join-Path $Stage $n
    if (-not (Test-Path $p)) { Fail "missing $p (run scripts\build-installer.ps1 first)" }
    $files += (Get-Item $p)
}
if (-not $Setup) { $Setup = Join-Path 'E:\ADL\dist' "ADL-Setup-$($Tag.TrimStart('v')).exe" }
if (-not (Test-Path $Setup)) { Fail "missing installer $Setup" }
$files += (Get-Item $Setup)

$upload = "https://uploads.github.com/repos/$Repo/releases/$($rel.id)/assets"
foreach ($f in $files) {
    $sig = Get-AuthenticodeSignature $f.FullName
    if ($sig.Status -ne 'Valid') {
        Write-Host ("  ! {0} is not signed ({1})" -f $f.Name, $sig.Status) -ForegroundColor Yellow
    }
    # ${upload} braces are required: `$upload?name=` parses as a variable named
    # `upload?name` in PowerShell, and the URL then loses its host.
    $u = "${upload}?name=$([uri]::EscapeDataString($f.Name))"
    $r = Invoke-RestMethod $u -Method Post -Headers $headers `
        -ContentType 'application/octet-stream' -InFile $f.FullName
    Write-Host ("  + {0}  {1:N0} B  {2}" -f $r.name, $r.size, $r.digest)
}

# ---- 4. make it public ----------------------------------------------------
Step 'publish'
$body = @{ draft = $false } | ConvertTo-Json -Compress
$out = Invoke-RestMethod "https://api.github.com/repos/$Repo/releases/$($rel.id)" `
    -Method Patch -Headers $headers -Body $body -ContentType 'application/json'
Write-Host ("{0} -> {1}  ({2} assets)" -f $out.tag_name, $out.html_url, $out.assets.Count)
