# ファイルごとの採用と S8〜S11 の実機確認

この手順は Windows の PC の PowerShell 5.1 にそのまま貼る。対象は `C:\vcc-git-sync-sandbox\s8s11` だけ。`D:\ALCOM` と ALCOM のデータには書かない。Unity も本物の `vrc-get resolve` も起動しない。リモートは同じディレクトリの bare リポジトリである。bare は `git init --bare -b main` が必須。`-b main` を省くと clone 側が `master` になり、全操作が止まる。

ブランチは `cursor/per-file-recover-e46a`。S8〜S11（Unity が無視するパスの .meta、`--stale-after-ms` の負数、空の remote、`resume` のロックと未送信件数）と、競合時のファイルごとの採用がこのブランチに入っている。ロックは既定で有効。`--json` はサブコマンドの前でも後でも置ける。PowerShell 5.1 では `--plan` に JSON 文字列を渡さず、ファイルパスを渡す。この手順の `shared.txt` は両側が追加するので、期待する種別は `追加` / `追加` である。不正な URL の確認は `git remote set-url` で origin を差し替え、終わったら戻す。

構文は Linux 上の PowerShell でパースした。Windows PowerShell 5.1 での実行はこの環境ではしていない。

```powershell
chcp 65001 > $null
$utf8 = New-Object System.Text.UTF8Encoding $false
[Console]::InputEncoding = $utf8
[Console]::OutputEncoding = $utf8
$OutputEncoding = $utf8
$ErrorActionPreference = "Stop"

function Invoke-Native {
    param(
        [Parameter(Mandatory = $true)][string]$File,
        [string[]]$ArgumentList
    )
    $previous = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        & $File @ArgumentList 2>&1 | ForEach-Object { Write-Host "$_" }
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $previous
    }
    $global:LASTEXITCODE = $code
    return $code
}
function Invoke-GitText {
    param([string[]]$ArgumentList)
    $previous = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        $lines = @(& git @ArgumentList)
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $previous
    }
    $global:LASTEXITCODE = $code
    if ($null -eq $lines) { return "" }
    return ($lines -join "`n")
}
function Invoke-VccGitSync([string[]]$ArgList) {
    $previous = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        $lines = @(& $exe @ArgList 2>&1 | ForEach-Object { "$_" })
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $previous
    }
    $global:LASTEXITCODE = $code
    $lines | ForEach-Object { Write-Host $_ }
    return [pscustomobject]@{ Code = $code; Text = ($lines -join "`n") }
}
function Assert-Ok($result, $phase) {
    if ($result.Code -ne 0) { throw "expected exit 0 and phase ${phase}`n$($result.Text)" }
    if ($result.Text -notmatch [regex]::Escape("phase: ${phase}")) { throw "expected phase ${phase}`n$($result.Text)" }
}
function Assert-Stop($result, $phase) {
    if ($result.Code -eq 0) { throw "expected exit 1 and phase ${phase}`n$($result.Text)" }
    if ($result.Text -notmatch [regex]::Escape("phase: ${phase}")) { throw "expected phase ${phase}`n$($result.Text)" }
}
function Write-Text($path, $text) {
    $parent = Split-Path -Parent $path
    if (-not (Test-Path $parent)) { New-Item -ItemType Directory -Path $parent -Force | Out-Null }
    [System.IO.File]::WriteAllText($path, $text, $utf8)
}
function Read-Text($path) {
    [System.IO.File]::ReadAllText($path, $utf8)
}
function Assert-LockAbsent {
    $lock = (Invoke-GitText @("ls-remote", $url, "refs/vcc-git-sync/lock")).Trim()
    if ($LASTEXITCODE -ne 0) { throw "ls-remote failed" }
    if (-not [string]::IsNullOrWhiteSpace($lock)) { throw "lock ref should be empty: $lock" }
}
function Assert-Blob($dir, $spec) {
    Invoke-GitText @("-C", $dir, "cat-file", "-e", "--", $spec) | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "missing ${spec} in ${dir}" }
}
function Get-FirstValue($text, $prefix) {
    foreach ($line in ($text -split "`n")) {
        $trim = $line.Trim()
        if ($trim.StartsWith($prefix)) { return $trim.Substring($prefix.Length).Trim() }
    }
    return ""
}

$repo = "C:\vcc-git-sync-work\repo"
$root = "C:\vcc-git-sync-sandbox\s8s11"
if ($root -like "D:\ALCOM*") { throw "refusing to write under D:\ALCOM" }
if ($root -notlike "C:\vcc-git-sync-sandbox\*") { throw "sandbox path is not under C:\vcc-git-sync-sandbox" }
if (Test-Path $root) { throw "$root already exists. Rename it. This script does not delete it and does not write to D:\ALCOM." }
if (-not (Test-Path $repo)) { throw "work repo is missing: $repo" }

Set-Location $repo
if ((Invoke-GitText @("status", "--porcelain")).Trim()) { throw "work repo is dirty. Move those changes aside first." }
if ((Invoke-Native git @("fetch", "origin", "cursor/per-file-recover-e46a")) -ne 0) { throw "git fetch failed" }
if ((Invoke-Native git @("switch", "cursor/per-file-recover-e46a")) -ne 0) {
    if ((Invoke-Native git @("switch", "--track", "origin/cursor/per-file-recover-e46a")) -ne 0) {
        throw "could not check out cursor/per-file-recover-e46a"
    }
}
if ((Invoke-Native git @("pull", "--ff-only", "origin", "cursor/per-file-recover-e46a")) -ne 0) { throw "git pull failed" }
if ((Invoke-Native cargo @("test", "--workspace")) -ne 0) { throw "cargo test failed. It uses temp directories only and does not write to D:\ALCOM." }
if ((Invoke-Native cargo @("build", "--release", "-p", "vcc-git-sync-cli")) -ne 0) { throw "build failed" }
$exe = Join-Path $repo "target\release\vcc-git-sync.exe"
if (-not (Test-Path $exe)) { throw "binary missing: $exe" }

New-Item -ItemType Directory -Path $root | Out-Null
$source = Join-Path $root "source"
$a = Join-Path $root "pc-a"
$b = Join-Path $root "pc-b"
$bare = Join-Path $root "remote.git"
$url = "file:///C:/vcc-git-sync-sandbox/s8s11/remote.git"
$vrc = Join-Path $root "missing-vrc-get"
$idA = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"
$idB = "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb"

New-Item -ItemType Directory -Path (Join-Path $source "ProjectSettings") | Out-Null
New-Item -ItemType Directory -Path (Join-Path $source "Packages") | Out-Null
New-Item -ItemType Directory -Path (Join-Path $source "Assets\.hidden") -Force | Out-Null
New-Item -ItemType Directory -Path (Join-Path $source "Assets\backup~\nested") -Force | Out-Null
New-Item -ItemType Directory -Path (Join-Path $source "Assets\CVS") -Force | Out-Null
Write-Text (Join-Path $source "ProjectSettings\ProjectVersion.txt") "m_EditorVersion: 2022.3.22f1`n"
Write-Text (Join-Path $source "ProjectSettings\EditorSettings.asset") "m_SerializationMode: 2`n"
Write-Text (Join-Path $source "ProjectSettings\VersionControlSettings.asset") "m_Mode: 1`n"
Write-Text (Join-Path $source "Assets\note.txt") "note`n"
Write-Text (Join-Path $source "Assets\note.txt.meta") "guid: note`n"
Write-Text (Join-Path $source "Packages\vpm-manifest.json") "{`"locked`":{}}`n"
Write-Text (Join-Path $source "Assets\.gitkeep") ""
Write-Text (Join-Path $source "Assets\.hidden\note.txt") "hidden`n"
Write-Text (Join-Path $source "Assets\backup~\nested\file.txt") "tilde`n"
Write-Text (Join-Path $source "Assets\CVS\keep.txt") "cvs`n"
Write-Text (Join-Path $source "Assets\scratch.tmp") "tmp`n"
Write-Text (Join-Path $source "Assets\real.txt") "needs-meta`n"
Write-Text (Join-Path $source "pic.png") "png-base`n"

$copied = Invoke-VccGitSync @("sandbox-copy", "--source", $source, "--destination", $a)
if ($copied.Code -ne 0) { throw $copied.Text }
$inited = Invoke-VccGitSync @("sync", "--repo", $a, "init")
if ($inited.Code -ne 0) { throw $inited.Text }
if ((Invoke-Native git @("init", "--bare", "-b", "main", $bare)) -ne 0) { throw "bare init failed" }

# S8: both spellings of a negative stale window. The value is display-only.
$space = Invoke-VccGitSync @("sync", "--repo", $a, "status", "--remote", $url, "--install-id", $idA, "--host", "pc-a", "--stale-after-ms", "-1")
if ($space.Code -ne 0) { throw "stale-after-ms -1 was rejected`n$($space.Text)" }
if ($space.Text -match "unexpected argument") { throw "clap still rejects -1`n$($space.Text)" }
$equals = Invoke-VccGitSync @("sync", "--repo", $a, "status", "--remote", $url, "--install-id", $idA, "--host", "pc-a", "--stale-after-ms=-1")
if ($equals.Code -ne 0) { throw "stale-after-ms=-1 was rejected`n$($equals.Text)" }
if ($equals.Text -match "unexpected argument") { throw "clap still rejects =-1`n$($equals.Text)" }

# S9: a real asset still needs .meta. Unity-ignored names do not.
$blocked = Invoke-VccGitSync @("sync", "--repo", $a, "push", "--remote", $url, "--install-id", $idA, "--host", "pc-a", "--vrc-get", $vrc)
if ($blocked.Code -eq 0) { throw "real.txt without meta was committed`n$($blocked.Text)" }
if ($blocked.Text -notmatch "missing-meta: Assets/real.txt") { throw "expected missing-meta for real.txt`n$($blocked.Text)" }
foreach ($skipped in @("Assets/.gitkeep", "Assets/.hidden", "Assets/backup~", "Assets/CVS", "Assets/scratch.tmp")) {
    if ($blocked.Text -match [regex]::Escape("missing-meta: $skipped")) { throw "ignored path still required meta: $skipped`n$($blocked.Text)" }
}
Write-Text (Join-Path $a "Assets\real.txt.meta") "guid: real`n"
if ((Invoke-Native git @("-C", $a, "add", "-f", "--", "Assets/scratch.tmp")) -ne 0) { throw "force-add of scratch.tmp failed" }
$first = Invoke-VccGitSync @("sync", "--repo", $a, "push", "--remote", $url, "--install-id", $idA, "--host", "pc-a", "--vrc-get", $vrc)
Assert-Ok $first "synced"
Assert-LockAbsent
foreach ($spec in @(
    "HEAD:Assets/.gitkeep",
    "HEAD:Assets/.hidden/note.txt",
    "HEAD:Assets/backup~/nested/file.txt",
    "HEAD:Assets/CVS/keep.txt",
    "HEAD:Assets/scratch.tmp",
    "HEAD:Assets/real.txt",
    "HEAD:pic.png"
)) {
    Assert-Blob $a $spec
}

# S10: a clone of an empty remote. pull does nothing. push is the first send.
$emptyBare = Join-Path $root "empty.git"
$emptyPc = Join-Path $root "empty-pc"
$emptyUrl = "file:///C:/vcc-git-sync-sandbox/s8s11/empty.git"
if ((Invoke-Native git @("init", "--bare", "-b", "main", $emptyBare)) -ne 0) { throw "empty bare init failed" }
Set-Location $root
if ((Invoke-Native git @("clone", $emptyUrl, "empty-pc")) -ne 0) { throw "clone of empty remote failed" }
Set-Location $repo
$markedEmpty = Invoke-VccGitSync @("sandbox-mark", "--dest", $emptyPc, "--source", $emptyBare)
if ($markedEmpty.Code -ne 0) { throw $markedEmpty.Text }
$emptyPull = Invoke-VccGitSync @("sync", "--repo", $emptyPc, "pull", "--remote", $emptyUrl, "--install-id", $idA, "--host", "pc-a", "--vrc-get", $vrc)
Assert-Ok $emptyPull "no-remote-main"
if ($emptyPull.Text -notmatch "リモートに main がまだ無い。pull は何もしない。初回の送信は push。") { throw "empty pull message missing`n$($emptyPull.Text)" }
if ((Invoke-Native git @("-C", $emptyPc, "rev-parse", "--verify", "HEAD")) -eq 0) { throw "empty pull created a commit" }
$emptyIdle = Invoke-VccGitSync @("sync", "--repo", $emptyPc, "push", "--remote", $emptyUrl, "--install-id", $idA, "--host", "pc-a", "--vrc-get", $vrc)
Assert-Ok $emptyIdle "no-remote-main"
if ($emptyIdle.Text -notmatch "送る commit も無い") { throw "empty push did not say there was nothing to send`n$($emptyIdle.Text)" }
Write-Text (Join-Path $emptyPc "keep.txt") "keep`n"
$emptyDirty = Invoke-VccGitSync @("sync", "--repo", $emptyPc, "pull", "--remote", $emptyUrl, "--install-id", $idA, "--host", "pc-a", "--vrc-get", $vrc)
Assert-Ok $emptyDirty "no-remote-main"
if ($emptyDirty.Text -notmatch "未コミットの変更はそのまま残す。") { throw "dirty empty pull committed or dropped the file`n$($emptyDirty.Text)" }
if ((Read-Text (Join-Path $emptyPc "keep.txt")) -ne "keep`n") { throw "keep.txt was changed" }
if ((Invoke-Native git @("-C", $emptyPc, "rev-parse", "--verify", "HEAD")) -eq 0) { throw "dirty empty pull created a commit" }
$emptySend = Invoke-VccGitSync @("sync", "--repo", $emptyPc, "push", "--remote", $emptyUrl, "--install-id", $idA, "--host", "pc-a", "--vrc-get", $vrc)
Assert-Ok $emptySend "synced"
if ($emptySend.Text -notmatch "初回の push として送る") { throw "first push message missing`n$($emptySend.Text)" }
if ($emptySend.Text -notmatch "unpushed: 0") { throw "first synced push still reported unpushed commits`n$($emptySend.Text)" }
Assert-Blob $emptyPc "HEAD:keep.txt"
$notRepo = Join-Path $root "not-a-repo"
New-Item -ItemType Directory -Path $notRepo | Out-Null
$badUrl = "file:///C:/vcc-git-sync-sandbox/s8s11/not-a-repo"
if ((Invoke-Native git @("-C", $emptyPc, "remote", "set-url", "origin", $badUrl)) -ne 0) { throw "set-url to the bad remote failed" }
try {
    $bad = Invoke-VccGitSync @("sync", "--repo", $emptyPc, "pull", "--remote", $badUrl, "--install-id", $idA, "--host", "pc-a", "--vrc-get", $vrc)
    if ($bad.Code -eq 0) { throw "a non-repo remote succeeded`n$($bad.Text)" }
    if ($bad.Text -notmatch "git exited") { throw "git failure had no exit line`n$($bad.Text)" }
    if ($bad.Text -notmatch "stderr:") { throw "git failure omitted stderr`n$($bad.Text)" }
} finally {
    if ((Invoke-Native git @("-C", $emptyPc, "remote", "set-url", "origin", $emptyUrl)) -ne 0) { throw "set-url back failed" }
}
$originNow = (Invoke-GitText @("-C", $emptyPc, "remote", "get-url", "origin")).Trim()
if ($originNow -ne $emptyUrl) { throw "origin was left on the bad URL: $originNow" }

# Second PC, then S11: resume shows the live lock and unpushed commits, and does not send them.
Set-Location $root
if ((Invoke-Native git @("clone", $url, "pc-b")) -ne 0) { throw "clone of pc-b failed" }
Set-Location $repo
$markedB = Invoke-VccGitSync @("sandbox-mark", "--dest", $b, "--source", $bare)
if ($markedB.Code -ne 0) { throw $markedB.Text }
$pulledB = Invoke-VccGitSync @("sync", "--repo", $b, "pull", "--remote", $url, "--install-id", $idB, "--host", "pc-b", "--vrc-get", $vrc)
Assert-Ok $pulledB "synced"
$held = Invoke-VccGitSync @("sync", "--repo", $a, "lock", "acquire", "--remote", $url, "--install-id", $idA, "--host", "pc-a")
if ($held.Code -ne 0) { throw $held.Text }
$oid = Get-FirstValue $held.Text "acquired: "
if ([string]::IsNullOrWhiteSpace($oid)) { throw "acquire did not print an oid`n$($held.Text)" }
Write-Text (Join-Path $b "unsent.txt") "not-yet`n"
$whileHeld = Invoke-VccGitSync @("sync", "--repo", $b, "resume", "--remote", $url, "--install-id", $idB, "--host", "pc-b", "--vrc-get", $vrc)
Assert-Stop $whileHeld "pending-push"
if ($whileHeld.Text -notmatch "lock_state: other") { throw "resume hid a held lock`n$($whileHeld.Text)" }
if ($whileHeld.Text -notmatch "unpushed: 1") { throw "resume hid the unpushed commit`n$($whileHeld.Text)" }
if ($whileHeld.Text -notmatch "未送信の commit が 1 件ある。") { throw "unpushed message missing`n$($whileHeld.Text)" }
if ($whileHeld.Text -match "lock_state: free") { throw "resume said free while the lock was held`n$($whileHeld.Text)" }
Assert-Blob $b "HEAD:unsent.txt"
Invoke-GitText @("--git-dir", $bare, "cat-file", "-e", "refs/heads/main:unsent.txt") | Out-Null
if ($LASTEXITCODE -eq 0) { throw "resume pushed unsent.txt" }
$released = Invoke-VccGitSync @("sync", "--repo", $a, "lock", "release", "--remote", $url, "--expect", $oid, "--install-id", $idA, "--host", "pc-a")
if ($released.Code -ne 0) { throw $released.Text }
Assert-LockAbsent
$afterRelease = Invoke-VccGitSync @("sync", "--repo", $b, "resume", "--remote", $url, "--install-id", $idB, "--host", "pc-b", "--vrc-get", $vrc)
Assert-Stop $afterRelease "pending-push"
if ($afterRelease.Text -notmatch "lock_state: free  lock_oid: \(none\)") { throw "resume kept an old lock oid`n$($afterRelease.Text)" }
if ($afterRelease.Text -match "lock_state: other") { throw "resume still says another PC holds the lock`n$($afterRelease.Text)" }
if ($afterRelease.Text -notmatch "unpushed: 1") { throw "unpushed count disappeared after release`n$($afterRelease.Text)" }
Invoke-GitText @("--git-dir", $bare, "cat-file", "-e", "refs/heads/main:unsent.txt") | Out-Null
if ($LASTEXITCODE -eq 0) { throw "second resume pushed unsent.txt" }
$sentB = Invoke-VccGitSync @("sync", "--repo", $b, "push", "--remote", $url, "--install-id", $idB, "--host", "pc-b", "--vrc-get", $vrc)
Assert-Ok $sentB "synced"
Assert-Blob $bare "refs/heads/main:unsent.txt"
Assert-LockAbsent
$catch = Invoke-VccGitSync @("sync", "--repo", $a, "pull", "--remote", $url, "--install-id", $idA, "--host", "pc-a", "--vrc-get", $vrc)
Assert-Ok $catch "synced"

# B1: --no-engine-lock still refuses while the other PC holds the lock.
# B2: after release, the next push shows free, not the old other.
$held2 = Invoke-VccGitSync @("sync", "--repo", $a, "lock", "acquire", "--remote", $url, "--install-id", $idA, "--host", "pc-a")
if ($held2.Code -ne 0) { throw $held2.Text }
$oid2 = Get-FirstValue $held2.Text "acquired: "
if ([string]::IsNullOrWhiteSpace($oid2)) { throw "second acquire did not print an oid`n$($held2.Text)" }
Write-Text (Join-Path $b "while-locked.txt") "held`n"
$blocked = Invoke-VccGitSync @("sync", "--repo", $b, "push", "--no-engine-lock", "--remote", $url, "--install-id", $idB, "--host", "pc-b", "--vrc-get", $vrc)
Assert-Stop $blocked "locked"
if ($blocked.Text -notmatch "lock_state: other") { throw "foreign lock was not shown`n$($blocked.Text)" }
if ($blocked.Text -notmatch "allow-locked-push") { throw "refusal did not name the bypass flag`n$($blocked.Text)" }
Invoke-GitText @("--git-dir", $bare, "cat-file", "-e", "refs/heads/main:while-locked.txt") | Out-Null
if ($LASTEXITCODE -eq 0) { throw "no-engine-lock pushed while the lock was held" }
$released2 = Invoke-VccGitSync @("sync", "--repo", $a, "lock", "release", "--remote", $url, "--expect", $oid2, "--install-id", $idA, "--host", "pc-a")
if ($released2.Code -ne 0) { throw $released2.Text }
Assert-LockAbsent
$afterLock = Invoke-VccGitSync @("sync", "--repo", $b, "push", "--no-engine-lock", "--remote", $url, "--install-id", $idB, "--host", "pc-b", "--vrc-get", $vrc)
Assert-Ok $afterLock "synced"
if ($afterLock.Text -notmatch "lock_state: free") { throw "push after release did not reread the lock`n$($afterLock.Text)" }
if ($afterLock.Text -match "lock_state: other") { throw "push after release still says other`n$($afterLock.Text)" }
if ($afterLock.Text -notmatch "unpushed: 0") { throw "synced push still reported unpushed commits`n$($afterLock.Text)" }
Assert-Blob $bare "refs/heads/main:while-locked.txt"
Assert-LockAbsent
$catch2 = Invoke-VccGitSync @("sync", "--repo", $a, "pull", "--remote", $url, "--install-id", $idA, "--host", "pc-a", "--vrc-get", $vrc)
Assert-Ok $catch2 "synced"

# Per-file choice. Preview and a bad plan do not touch the worktree.
$remotePng = "png-from-a-0001"
$localPng = "png-from-b-0002"
Write-Text (Join-Path $a "shared.txt") "from-a`n"
Write-Text (Join-Path $a "only-a.txt") "only-a`n"
Write-Text (Join-Path $a "pic.png") $remotePng
$aPush = Invoke-VccGitSync @("sync", "--repo", $a, "push", "--remote", $url, "--install-id", $idA, "--host", "pc-a", "--vrc-get", $vrc)
Assert-Ok $aPush "synced"
$remoteTip = (Invoke-GitText @("-C", $a, "rev-parse", "HEAD")).Trim()
Write-Text (Join-Path $b "shared.txt") "from-b`n"
Write-Text (Join-Path $b "only-b.txt") "only-b`n"
Write-Text (Join-Path $b "pic.png") $localPng
$conflict = Invoke-VccGitSync @("sync", "--repo", $b, "push", "--remote", $url, "--install-id", $idB, "--host", "pc-b", "--vrc-get", $vrc)
Assert-Ok $conflict "paused-conflict"
if ($conflict.Text -match "head: \(none\)" -or $conflict.Text -match "origin: \(none\)") { throw "conflict hid HEAD or origin`n$($conflict.Text)" }
if ($conflict.Text -notmatch "file: shared.txt  conflict: true") { throw "shared.txt was not a conflict`n$($conflict.Text)" }
if ($conflict.Text -notmatch "file: only-b.txt  conflict: false") { throw "only-b.txt was marked as a conflict`n$($conflict.Text)" }
if ($conflict.Text -notmatch "file: only-a.txt  conflict: false") { throw "only-a.txt was marked as a conflict`n$($conflict.Text)" }
$headBefore = (Invoke-GitText @("-C", $b, "rev-parse", "HEAD")).Trim()
$branch = (Get-FirstValue $conflict.Text "conflict: ").Split(" ")[0]
if ([string]::IsNullOrWhiteSpace($branch)) { throw "conflict branch missing`n$($conflict.Text)" }
$preview = Invoke-VccGitSync @("sync", "--repo", $b, "--json", "recover", "--choose", "per-file", "--remote", $url, "--install-id", $idB, "--host", "pc-b", "--vrc-get", $vrc)
if ($preview.Code -ne 0) { throw $preview.Text }
$doc = $preview.Text | ConvertFrom-Json
if ($doc.phase -ne "paused-conflict") { throw "preview phase was $($doc.phase)" }
$shared = $doc.files | Where-Object { $_.path -eq "shared.txt" }
$onlyA = $doc.files | Where-Object { $_.path -eq "only-a.txt" }
$onlyB = $doc.files | Where-Object { $_.path -eq "only-b.txt" }
$pic = $doc.files | Where-Object { $_.path -eq "pic.png" }
if (-not $shared.conflict) { throw "JSON shared.txt is not a conflict" }
if ($shared.local.kind -ne "追加" -or $shared.remote.kind -ne "追加") { throw "shared kinds were $($shared.local.kind) / $($shared.remote.kind)" }
if ($shared.local.host -ne "pc-b" -or $shared.remote.host -ne "pc-a") { throw "shared hosts were $($shared.local.host) / $($shared.remote.host)" }
if ([string]::IsNullOrWhiteSpace($shared.local.commit) -or [string]::IsNullOrWhiteSpace($shared.local.committed_at)) { throw "shared commit metadata missing" }
if ($null -eq $shared.local.mtime) { throw "local mtime missing" }
if ($null -ne $shared.remote.mtime) { throw "remote mtime should be null" }
if ($onlyB.conflict) { throw "only-b.json was a conflict" }
if ($null -ne $onlyB.remote) { throw "only-b has a remote side" }
if ($onlyB.local.kind -ne "追加") { throw "only-b kind $($onlyB.local.kind)" }
if ($onlyA.conflict) { throw "only-a.json was a conflict" }
if ($null -ne $onlyA.local) { throw "only-a has a local side" }
if ($onlyA.remote.kind -ne "追加") { throw "only-a kind $($onlyA.remote.kind)" }
if (-not $pic.conflict -or -not $pic.local.lfs -or -not $pic.remote.lfs) { throw "pic.png was not an LFS conflict" }
if ($pic.local.size -ne $localPng.Length -or $pic.remote.size -ne $remotePng.Length) { throw "pic sizes $($pic.local.size) / $($pic.remote.size)" }
if ((Invoke-GitText @("-C", $b, "rev-parse", "HEAD")).Trim() -ne $headBefore) { throw "preview moved HEAD" }
if ((Read-Text (Join-Path $b "shared.txt")) -ne "from-b`n") { throw "preview changed shared.txt" }
if ((Read-Text (Join-Path $b "pic.png")) -ne $localPng) { throw "preview changed pic.png" }
$badPlanPath = Join-Path $root "bad-plan.json"
Write-Text $badPlanPath '{"choices":[{"path":"shared.txt","take":"local"}]}'
$badChoice = Invoke-VccGitSync @("sync", "--repo", $b, "recover", "--choose", "per-file", "--plan", $badPlanPath, "--confirm", "--remote", $url, "--install-id", $idB, "--host", "pc-b", "--vrc-get", $vrc)
if ($badChoice.Code -eq 0) { throw "incomplete plan was accepted`n$($badChoice.Text)" }
if ($badChoice.Text -notmatch "プランに無い競合ファイル") { throw "bad plan message missing`n$($badChoice.Text)" }
if ((Invoke-GitText @("-C", $b, "rev-parse", "HEAD")).Trim() -ne $headBefore) { throw "bad plan moved HEAD" }
$planPath = Join-Path $root "plan.json"
$planJson = '{"choices":[{"path":"shared.txt","take":"local"},{"path":"pic.png","take":"local"},{"path":"only-a.txt","take":"local"}]}'
Write-Text $planPath $planJson
$adopted = Invoke-VccGitSync @("sync", "--repo", $b, "recover", "--choose", "per-file", "--plan", $planPath, "--confirm", "--remote", $url, "--install-id", $idB, "--host", "pc-b", "--vrc-get", $vrc)
Assert-Ok $adopted "synced"
if ($adopted.Text -notmatch "ファイルごとに採用した") { throw "adopt message missing`n$($adopted.Text)" }
if ($adopted.Text -notmatch "採用しない側は退避ブランチ") { throw "rejected side was not named`n$($adopted.Text)" }
if ((Invoke-GitText @("-C", $b, "rev-parse", "HEAD^1")).Trim() -ne $remoteTip) { throw "first parent is not the remote tip" }
if ((Invoke-GitText @("-C", $b, "rev-parse", "HEAD^2")).Trim() -ne $headBefore) { throw "second parent is not the local tip" }
if ((Read-Text (Join-Path $b "shared.txt")) -ne "from-b`n") { throw "shared.txt was not the local text" }
if ((Read-Text (Join-Path $b "pic.png")) -ne $localPng) { throw "pic.png was not the local bytes" }
if ((Read-Text (Join-Path $b "only-b.txt")) -ne "only-b`n") { throw "only-b.txt was dropped" }
if (Test-Path (Join-Path $b "only-a.txt")) { throw "rejected only-a.txt is in the worktree" }
$remoteShared = (Invoke-GitText @("--no-pager", "-C", $b, "show", "HEAD^1:shared.txt")).Trim()
if ($remoteShared -ne "from-a") { throw "remote shared.txt was not kept on the first parent: $remoteShared" }
$remoteOnly = (Invoke-GitText @("--no-pager", "-C", $b, "show", "HEAD^1:only-a.txt")).Trim()
if ($remoteOnly -ne "only-a") { throw "rejected only-a.txt left the first parent" }
Assert-Blob $b "${branch}:only-b.txt"
$pointer = Invoke-GitText @("-C", $b, "cat-file", "blob", "HEAD^1:pic.png")
if ($pointer -notmatch "git-lfs") { throw "rejected pic pointer is gone: $pointer" }
if ($pointer -notmatch [regex]::Escape("size $($remotePng.Length)")) { throw "rejected pic size is gone: $pointer" }
if ((Invoke-GitText @("--git-dir", $bare, "rev-parse", "refs/heads/main")).Trim() -ne (Invoke-GitText @("-C", $b, "rev-parse", "HEAD")).Trim()) { throw "bare main was not fast-forwarded" }
Assert-LockAbsent

Write-Host "S8-S11 and per-file checks passed."
```
