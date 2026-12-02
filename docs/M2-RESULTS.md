# M2 ロックとオフライン処理

M2 は `refs/vcc-git-sync/lock` をエンジンに接続する。`sync push` / `pull` / `launch` / `recover` / `resume` は既定でこの ref を使う。取得・心拍・push 直前の `ls-remote`・解放を行う。`--no-engine-lock` は取得・心拍・解放をしない。相手のロック、または読めないロックがあるときは、そのフラグだけでは `main` を送らず終了コード 1 になる。送るには `--allow-locked-push` も必要で、警告を出し、ロックは消さず、push は非 force のままである。エンジンロックがオンのときは `--allow-locked-push` を無視する。`--engine-lock` は残してあり、付けても外してもロックはオンのままである。両方付けたときは `--no-engine-lock` が優先する。表示するロックは操作の終わりに読み直す。ref が無ければ `free` で、保存済みの `other` は出さない。`sync resume` は解放待ちを再送してから pull し、終わったあと今のロックと未送信件数を出す。

`main` への push は引き続き `git push origin main:refs/heads/main` だけで、`--force` も `--force-with-lease` も付けない。ロック ref の更新だけが compare-and-swap である。

## エンジンがすること

| 状況 | 動作 |
|---|---|
| 送る commit があり、ロックが空 | 一時取得 → `ls-remote` で自分の OID → LFS → `main` を非 force で push → 解放 |
| すでに自分が所有 | 心拍で OID を進める。この実行で取った一時ロックでなければ、送ったあとも解放しない |
| 他の UUID が所有し、心拍が 30 分以内 | `locked`。`main` は送らない。`--no-engine-lock` でも同じ。`--allow-locked-push` があるときだけ警告して送る |
| 他の UUID で心拍が 30 分より古い | `stale-suspected`。表示だけで、自動では奪取しない |
| 自分の OID と違う、または消えている | `lock-lost`。ローカル commit は残し、`main` は送らない。相手のロックは消さない |
| `ls-remote` や fetch が失敗 | `lock-unknown`（送る前なら `pending-push` と `lock_state: unknown`）。`main` は送らない |
| サーバーが独自 ref を拒否 | `lock-ref-unsupported`。`main` は送らない。メッセージは「独自 ref を push できないサーバーなので、main は送らない」 |
| push の直前に通信が切れた | ローカル commit とロックを残す（`pending-push`）。再接続で同じ commit を 1 回だけ送り、一時ロックなら解放する |
| 送信後の解放だけが失敗 | `release-pending`。`main` は届いている。再接続の push / pull / resume で解放だけやり直す。期待 OID が違えば何も消さない |
| 未送信のまま解放したあとに相手が進めた | `resume` が分岐を見て `paused-conflict`。両方の commit が残る |

奪取は `sync lock steal --observed <表示された OID>` だけが行う。push は奪取しない。値が変わっていれば CAS が失敗し、リモートのロックはそのまま。

心拍の 5 分間隔の常駐ループは M3（トレイ）の仕事である。M2 の CLI は、所有中の push で 1 回心拍し、`sync lock heartbeat` で明示的に更新する。`--stale-after-ms` は表示の窓だけを変える。負の値は記録された心拍をすべて期限切れ扱いにするが、それでも奪取はしない。既定は 1800000（30 分）。

Forgejo が独自 ref を受け付けるかは未検証のままである。受け付けないサーバーでは上の `lock-ref-unsupported` に倒れ、`main` は自動で送らない。

## 終了コード

| コマンド | 0 | 1 | 2 |
|---|---|---|---|
| `sync status` | 常に 0 | | |
| `sync pull` / `sync push` / `sync resume` | `synced`、`paused-conflict`、`idle`、`no-remote-main`、behind で止めたとき | `pending-push`、`offline`、`resolve-failed`、`lfs-incomplete`、`open-unsynced`、`lock-unknown`、`lock-lost`、`lock-ref-unsupported`、`stale-suspected`、`locked`、`release-pending` | `sent-resolve-incomplete`（M1 と同じ。送れたが resolve が未完） |
| `sync launch` | `ready_to_launch` | それ以外。ロックで止めたときも起動しない | |
| `sync recover` | preview、確認前の `paused-conflict`、確認前の `open-unsynced` | 上の未完了 phase。確認前の `open-unsynced` は 0 | `sent-resolve-incomplete` |

正本は DESIGN の終了コード表である。`paused-conflict` の 0 は、設計どおり止まったという意味である。`resolve-failed` と `pending-push` は 1。`release-pending` の 1 は、`main` への送信は終わっていて、ロックの削除だけが残っている。

## 自動テスト

`crates/core/tests/m2_lock.rs` がローカル bare に対して T4 のロック部分、T6、T7、T8、T19、読めない remote、独自 ref の拒否、解放待ちの再送、resume のロック再取得と未送信件数を実行する。M1 のテストは `engine_lock(false)` である。`crates/cli/tests/cli_safety.rs` の `t19_resume_keeps_both_sides_and_does_not_delete_the_other_lock` が同じ流れを CLI で行う。

## 設計とのずれ

- ロックは既定で有効である。Windows の PC の確認で、フラグを付け忘れるとロックが働かないことが分かったため、取得・心拍・解放をしない動作は `--no-engine-lock` を明示したときだけにした。相手のロックがあるときの `main` の送信は、そのフラグだけでは抜けない。`--allow-locked-push` が追加で必要である。
- 5 分ごとの心拍タイマーは置いていない。プロセスが常駐しない CLI では、間隔を空けるループは実体にならない。
- 変更ファイルが互いに素でも、分岐すれば `paused-conflict` のままである。自動マージはしない。緩和は M1 の結果に書いた条件（ファイル集合が互いに素、Unity が閉じている、ユーザーが確認した）を recover に足す段階で行う。

## Windows の PC での確認

対象は `C:\vcc-git-sync-sandbox\m2` だけ。`D:\ALCOM` と ALCOM のデータには書かない。Unity も本物の `vrc-get resolve` も起動しない。リモートは同じディレクトリの bare リポジトリである。2 台目は `git clone` のあとに `sandbox-mark` で印を付ける。

PowerShell 5.1 では、先にコンソールを UTF-8 にする。外部コマンドのあいだだけ `ErrorActionPreference` を `Continue` に戻す。作業ツリーが汚れていれば止める。`C:\vcc-git-sync-sandbox\m2` が既にあるときも消さずに止める。構文は Linux 上の PowerShell でパースした。5.1 の実行そのものはこの環境ではしていない。

`--stale-after-ms=-1` は、30 分待たずに「期限切れ疑い」の表示と、自動奪取しないことだけを見るための窓である。`-1` を次の引数にする書き方と `=` でつなぐ書き方の両方が通る。奪取ボタンの代わりは `sync lock steal` で、観測した OID が変わっていれば失敗する。

空の remote（`origin/main` が無い）では、pull は `no-remote-main` で何も commit せず「リモートに main がまだ無い。pull は何もしない。初回の送信は push。」と出す。送る commit がある push は初回の push として送り、無いときは送らずに止まる。git が失敗したときは `git exited <status>: stderr: ...` のように git の stderr を同じエラー文に入れる。

`sync resume` は保存済みの `lock_state` を信用せず、その場でロック ref を読む。無いときは `free`、自分のときは `mine`。未送信の commit があるときは phase の行に `unpushed: N` と「未送信の commit が N 件ある。」を出す。resume 自体はそれを送らない。

Unity が取り込まないパス（どれかの要素が `.` で始まる、`~` で終わる、`cvs`、拡張子 `.tmp`）は .meta が無くても commit を止めない。それ以外の新規 `Assets` ファイルはこれまでどおり止める。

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
function Get-RemoteLock {
    $lock = (Invoke-GitText @("ls-remote", $url, "refs/vcc-git-sync/lock")).Trim()
    if ($LASTEXITCODE -ne 0) { throw "ls-remote failed" }
    if ([string]::IsNullOrWhiteSpace($lock)) { return "" }
    return ($lock -split "\s+")[0]
}
function Get-FirstValue($text, $prefix) {
    foreach ($line in ($text -split "`n")) {
        $trim = $line.Trim()
        if ($trim.StartsWith($prefix)) { return $trim.Substring($prefix.Length).Trim() }
    }
    return ""
}
function Set-Marker($name) {
    [System.IO.File]::WriteAllText((Join-Path $bare $name), "1`n", $utf8)
}
function Clear-Marker($name) {
    $path = Join-Path $bare $name
    if (Test-Path $path) { Remove-Item $path }
}

$repo = "C:\vcc-git-sync-work\repo"
$root = "C:\vcc-git-sync-sandbox\m2"
if ($root -like "D:\ALCOM*") { throw "refusing to write under D:\ALCOM" }
if ($root -notlike "C:\vcc-git-sync-sandbox\*") { throw "sandbox path is not under C:\vcc-git-sync-sandbox" }
if (Test-Path $root) { throw "$root already exists. Rename it. This script does not delete it and does not write to D:\ALCOM." }
if (-not (Test-Path $repo)) { throw "work repo is missing: $repo" }

Set-Location $repo
if ((Invoke-GitText @("status", "--porcelain")).Trim()) { throw "work repo is dirty. Move those changes aside first." }
if ((Invoke-Native git @("fetch", "origin", "cursor/m2-lock-offline-e46a")) -ne 0) { throw "git fetch failed" }
if ((Invoke-Native git @("switch", "cursor/m2-lock-offline-e46a")) -ne 0) {
    if ((Invoke-Native git @("switch", "--track", "origin/cursor/m2-lock-offline-e46a")) -ne 0) {
        throw "could not check out cursor/m2-lock-offline-e46a"
    }
}
if ((Invoke-Native git @("pull", "--ff-only", "origin", "cursor/m2-lock-offline-e46a")) -ne 0) { throw "git pull failed" }
if ((Invoke-Native cargo @("test", "--workspace")) -ne 0) { throw "cargo test failed. It uses temp directories only and does not write to D:\ALCOM." }
if ((Invoke-Native cargo @("build", "--release", "-p", "vcc-git-sync-cli")) -ne 0) { throw "build failed" }
$exe = Join-Path $repo "target\release\vcc-git-sync.exe"
if (-not (Test-Path $exe)) { throw "binary missing: $exe" }

New-Item -ItemType Directory -Path $root | Out-Null
$source = Join-Path $root "source"
$a = Join-Path $root "pc-a"
$b = Join-Path $root "pc-b"
$bare = Join-Path $root "remote.git"
$url = "file:///C:/vcc-git-sync-sandbox/m2/remote.git"
$missing = "file:///C:/vcc-git-sync-sandbox/m2/missing.git"
$vrc = Join-Path $root "missing-vrc-get"
$idA = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"
$idB = "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb"

New-Item -ItemType Directory -Path (Join-Path $source "Assets") | Out-Null
New-Item -ItemType Directory -Path (Join-Path $source "ProjectSettings") | Out-Null
New-Item -ItemType Directory -Path (Join-Path $source "Packages") | Out-Null
Write-Text (Join-Path $source "ProjectSettings\ProjectVersion.txt") "m_EditorVersion: 2022.3.22f1`n"
Write-Text (Join-Path $source "ProjectSettings\EditorSettings.asset") "m_SerializationMode: 2`n"
Write-Text (Join-Path $source "ProjectSettings\VersionControlSettings.asset") "m_Mode: 1`n"
Write-Text (Join-Path $source "Assets\note.txt") "note`n"
Write-Text (Join-Path $source "Assets\note.txt.meta") "guid: note`n"
Write-Text (Join-Path $source "Packages\vpm-manifest.json") "{`"locked`":{}}`n"

$copied = Invoke-VccGitSync @("sandbox-copy", "--source", $source, "--destination", $a)
if ($copied.Code -ne 0) { throw $copied.Text }
$inited = Invoke-VccGitSync @("sync", "--repo", $a, "init")
if ($inited.Code -ne 0) { throw $inited.Text }
if ((Invoke-Native git @("init", "--bare", "-b", "main", $bare)) -ne 0) { throw "bare init failed" }
$hooks = Join-Path $bare "hooks"
New-Item -ItemType Directory -Path $hooks -Force | Out-Null
$hook = @'
#!/bin/sh
ref="$1"
newrev="$3"
present() {
  if [ -f "$GIT_DIR/$1" ] || [ -f "./$1" ]; then
    return 0
  fi
  return 1
}
if [ "$ref" = "refs/heads/main" ] && present fail-main; then
  echo "could not read from remote repository" >&2
  exit 1
fi
if [ "$ref" = "refs/vcc-git-sync/lock" ] && present reject-lock; then
  echo "custom ref rejected" >&2
  exit 1
fi
zeros40="0000000000000000000000000000000000000000"
zeros64="0000000000000000000000000000000000000000000000000000000000000000"
if [ "$ref" = "refs/vcc-git-sync/lock" ] && present fail-lock-delete; then
  if [ "$newrev" = "$zeros40" ] || [ "$newrev" = "$zeros64" ]; then
    echo "could not read from remote repository" >&2
    exit 1
  fi
fi
exit 0
'@
$hook = $hook.Replace("`r`n", "`n").Replace("`r", "`n")
if (-not $hook.EndsWith("`n")) { $hook += "`n" }
[System.IO.File]::WriteAllText((Join-Path $hooks "update"), $hook, $utf8)
$hookPosix = ($hooks -replace "\\", "/")
if ((Invoke-Native git @("--git-dir", $bare, "config", "core.hooksPath", $hookPosix)) -ne 0) { throw "hooksPath failed" }

$pushA = Invoke-VccGitSync @("sync", "--repo", $a, "push", "--remote", $url, "--install-id", $idA, "--host", "pc-a", "--vrc-get", $vrc, "--engine-lock")
Assert-Ok $pushA "synced"
Assert-LockAbsent

$env:GIT_LFS_SKIP_SMUDGE = "1"
if ((Invoke-Native git @("clone", $url, $b)) -ne 0) { throw "clone failed" }
Remove-Item Env:GIT_LFS_SKIP_SMUDGE
$marked = Invoke-VccGitSync @("sandbox-mark", "--dest", $b, "--source", $bare)
if ($marked.Code -ne 0) { throw $marked.Text }
if ((Invoke-Native git @("-C", $b, "remote", "set-url", "origin", $url)) -ne 0) { throw "set-url failed" }
$pullB = Invoke-VccGitSync @("sync", "--repo", $b, "pull", "--remote", $url, "--install-id", $idB, "--host", "pc-b", "--vrc-get", $vrc, "--engine-lock")
Assert-Ok $pullB "synced"

# T8: with --no-engine-lock, a divergence is saved and main is not overwritten.
Write-Text (Join-Path $a "from-a.txt") "alpha`n"
$sentA = Invoke-VccGitSync @("sync", "--repo", $a, "push", "--no-engine-lock", "--remote", $url, "--install-id", $idA, "--host", "pc-a", "--vrc-get", $vrc)
Assert-Ok $sentA "synced"
Assert-LockAbsent
Write-Text (Join-Path $b "from-b.txt") "beta`n"
$saved = Invoke-VccGitSync @("sync", "--repo", $b, "push", "--no-engine-lock", "--remote", $url, "--install-id", $idB, "--host", "pc-b", "--vrc-get", $vrc)
Assert-Ok $saved "paused-conflict"
if ((Read-Text (Join-Path $b "from-b.txt")) -ne "beta`n") { throw "conflict save changed from-b.txt" }
Invoke-GitText @("--git-dir", $bare, "cat-file", "-e", "refs/heads/main:from-a.txt") | Out-Null
if ($LASTEXITCODE -ne 0) { throw "from-a.txt is not on main" }
Invoke-GitText @("--git-dir", $bare, "cat-file", "-e", "refs/heads/main:from-b.txt") | Out-Null
if ($LASTEXITCODE -eq 0) { throw "from-b.txt overwrote main" }
$branch8 = Get-FirstValue $saved.Text "conflict: "
if ([string]::IsNullOrWhiteSpace($branch8)) { throw "conflict branch was not printed" }
$branch8 = ($branch8 -split "\s+")[0]
Invoke-GitText @("--git-dir", $bare, "cat-file", "-e", "refs/heads/${branch8}:from-b.txt") | Out-Null
if ($LASTEXITCODE -ne 0) { throw "from-b.txt is not on the conflict branch" }
$adopt = Invoke-VccGitSync @("sync", "--repo", $b, "recover", "--no-engine-lock", "--choose", "remote", "--confirm", "--remote", $url, "--install-id", $idB, "--host", "pc-b", "--vrc-get", $vrc)
if ($adopt.Code -ne 0) { throw $adopt.Text }
if ($adopt.Text -match "phase: paused-conflict") { throw "remote adopt stayed paused" }

# T19: release while a commit stays local, the other PC advances, resume diverges.
$acquired = Invoke-VccGitSync @("sync", "--repo", $a, "lock", "acquire", "--remote", $url, "--install-id", $idA, "--host", "pc-a")
if ($acquired.Code -ne 0) { throw $acquired.Text }
$oldOid = Get-FirstValue $acquired.Text "acquired: "
if ($oldOid.Length -lt 40) { throw "acquire did not print an oid: $($acquired.Text)" }
Write-Text (Join-Path $a "offline-keep.txt") "keep`n"
if ((Invoke-Native git @("-C", $a, "remote", "set-url", "origin", $missing)) -ne 0) { throw "set-url to the missing remote failed" }
$parked = Invoke-VccGitSync @("sync", "--repo", $a, "push", "--remote", $missing, "--install-id", $idA, "--host", "pc-a", "--vrc-get", $vrc, "--engine-lock")
Assert-Stop $parked "pending-push"
if ($parked.Text -notmatch "lock_state: unknown") { throw "missing remote was not lock-unknown`n$($parked.Text)" }
if ((Read-Text (Join-Path $a "offline-keep.txt")) -ne "keep`n") { throw "parked push lost the file" }
if ((Get-RemoteLock) -ne $oldOid) { throw "parked push changed the lock" }
if ((Invoke-Native git @("-C", $a, "remote", "set-url", "origin", $url)) -ne 0) { throw "set-url back failed" }
$released = Invoke-VccGitSync @("sync", "--repo", $a, "lock", "release", "--remote", $url, "--expect", $oldOid, "--install-id", $idA, "--host", "pc-a")
if ($released.Code -ne 0) { throw $released.Text }
Assert-LockAbsent
Invoke-GitText @("--git-dir", $bare, "cat-file", "-e", "refs/heads/main:offline-keep.txt") | Out-Null
if ($LASTEXITCODE -eq 0) { throw "offline-keep.txt was pushed" }

$gotB = Invoke-VccGitSync @("sync", "--repo", $b, "lock", "acquire", "--remote", $url, "--install-id", $idB, "--host", "pc-b")
if ($gotB.Code -ne 0) { throw $gotB.Text }
Write-Text (Join-Path $b "while-a-offline.txt") "beta`n"
$pushB = Invoke-VccGitSync @("sync", "--repo", $b, "push", "--remote", $url, "--install-id", $idB, "--host", "pc-b", "--vrc-get", $vrc, "--engine-lock")
Assert-Ok $pushB "synced"
$bOid = Get-RemoteLock
if ([string]::IsNullOrWhiteSpace($bOid)) { throw "B's lock was released" }
$ownerB = Invoke-GitText @("--git-dir", $bare, "log", "-1", "--format=%B", "refs/vcc-git-sync/lock")
if ($ownerB -notmatch $idB) { throw "lock owner is not pc-b: $ownerB" }
$resumed = Invoke-VccGitSync @("sync", "--repo", $a, "resume", "--remote", $url, "--install-id", $idA, "--host", "pc-a", "--vrc-get", $vrc)
Assert-Ok $resumed "paused-conflict"
if ($resumed.Text -notmatch "operation: resume") { throw "resume did not report its operation" }
$branch19 = (Get-FirstValue $resumed.Text "conflict: ")
$branch19 = ($branch19 -split "\s+")[0]
if ([string]::IsNullOrWhiteSpace($branch19)) { throw "resume did not print a conflict branch" }
Invoke-GitText @("--git-dir", $bare, "cat-file", "-e", "refs/heads/${branch19}:offline-keep.txt") | Out-Null
if ($LASTEXITCODE -ne 0) { throw "offline-keep.txt is not on the conflict branch" }
Invoke-GitText @("--git-dir", $bare, "cat-file", "-e", "refs/heads/main:offline-keep.txt") | Out-Null
if ($LASTEXITCODE -eq 0) { throw "offline-keep.txt landed on main" }
Invoke-GitText @("--git-dir", $bare, "cat-file", "-e", "refs/heads/main:while-a-offline.txt") | Out-Null
if ($LASTEXITCODE -ne 0) { throw "while-a-offline.txt is not on main" }
$denied = Invoke-VccGitSync @("sync", "--repo", $a, "lock", "release", "--remote", $url, "--expect", $oldOid, "--install-id", $idA, "--host", "pc-a")
if ($denied.Code -eq 0) { throw "old release deleted or reported success" }
if ((Get-RemoteLock) -ne $bOid) { throw "the retry deleted B's lock" }
$adoptA = Invoke-VccGitSync @("sync", "--repo", $a, "recover", "--choose", "remote", "--confirm", "--remote", $url, "--install-id", $idA, "--host", "pc-a", "--vrc-get", $vrc, "--engine-lock")
if ($adoptA.Code -ne 0) { throw $adoptA.Text }
$dropB = Invoke-VccGitSync @("sync", "--repo", $b, "lock", "release", "--remote", $url, "--expect", $bOid, "--install-id", $idB, "--host", "pc-b")
if ($dropB.Code -ne 0) { throw $dropB.Text }
Assert-LockAbsent
$catch = Invoke-VccGitSync @("sync", "--repo", $b, "pull", "--remote", $url, "--install-id", $idB, "--host", "pc-b", "--vrc-get", $vrc, "--engine-lock")
Assert-Ok $catch "synced"

# T4: the main push is cut after the lock is acquired. The lock stays, then one retry sends.
$before = (Invoke-GitText @("--git-dir", $bare, "rev-list", "--count", "refs/heads/main")).Trim()
Set-Marker "fail-main"
Write-Text (Join-Path $a "cut.txt") "cut`n"
$cut = Invoke-VccGitSync @("sync", "--repo", $a, "push", "--remote", $url, "--install-id", $idA, "--host", "pc-a", "--vrc-get", $vrc, "--engine-lock")
Assert-Stop $cut "pending-push"
if ((Read-Text (Join-Path $a "cut.txt")) -ne "cut`n") { throw "cut.txt was lost" }
$held = Get-RemoteLock
if ([string]::IsNullOrWhiteSpace($held)) { throw "the cut released the lock" }
$ownerCut = Invoke-GitText @("--git-dir", $bare, "log", "-1", "--format=%B", "refs/vcc-git-sync/lock")
if ($ownerCut -notmatch $idA) { throw "cut lock is not pc-a: $ownerCut" }
if ((Invoke-GitText @("--git-dir", $bare, "rev-list", "--count", "refs/heads/main")).Trim() -ne $before) { throw "cut push advanced main" }
Clear-Marker "fail-main"
$retried = Invoke-VccGitSync @("sync", "--repo", $a, "push", "--remote", $url, "--install-id", $idA, "--host", "pc-a", "--vrc-get", $vrc, "--engine-lock")
Assert-Ok $retried "synced"
$after = (Invoke-GitText @("--git-dir", $bare, "rev-list", "--count", "refs/heads/main")).Trim()
if ([int]$after -ne ([int]$before + 1)) { throw "retry did not send exactly one commit (${before} to ${after})" }
Invoke-GitText @("--git-dir", $bare, "cat-file", "-e", "refs/heads/main:cut.txt") | Out-Null
if ($LASTEXITCODE -ne 0) { throw "cut.txt was not sent" }
Assert-LockAbsent

# Unreadable remote: do not push, keep the commit, then send it once.
Write-Text (Join-Path $a "dark.txt") "dark`n"
if ((Invoke-Native git @("-C", $a, "remote", "set-url", "origin", $missing)) -ne 0) { throw "set-url missing failed" }
$dark = Invoke-VccGitSync @("sync", "--repo", $a, "push", "--remote", $missing, "--install-id", $idA, "--host", "pc-a", "--vrc-get", $vrc, "--engine-lock")
Assert-Stop $dark "pending-push"
if ($dark.Text -notmatch "lock_state: unknown") { throw "dark push was not unknown`n$($dark.Text)" }
if ($dark.Text -notmatch "ロック所有権を確認できない") { throw "unknown message missing" }
Assert-LockAbsent
if ((Invoke-Native git @("-C", $a, "remote", "set-url", "origin", $url)) -ne 0) { throw "set-url back failed" }
$darkAgain = Invoke-VccGitSync @("sync", "--repo", $a, "push", "--remote", $url, "--install-id", $idA, "--host", "pc-a", "--vrc-get", $vrc, "--engine-lock")
Assert-Ok $darkAgain "synced"
Assert-LockAbsent

# A server that rejects the custom ref must not receive main.
Set-Marker "reject-lock"
$bareTip = (Invoke-GitText @("--git-dir", $bare, "rev-parse", "refs/heads/main")).Trim()
Write-Text (Join-Path $a "held-back.txt") "local`n"
$refused = Invoke-VccGitSync @("sync", "--repo", $a, "push", "--remote", $url, "--install-id", $idA, "--host", "pc-a", "--vrc-get", $vrc, "--engine-lock")
Assert-Stop $refused "lock-ref-unsupported"
if ($refused.Text -notmatch "独自 ref を push できない") { throw "unsupported message missing`n$($refused.Text)" }
if ((Invoke-GitText @("--git-dir", $bare, "rev-parse", "refs/heads/main")).Trim() -ne $bareTip) { throw "rejected ref still moved main" }
Assert-LockAbsent
if ((Read-Text (Join-Path $a "held-back.txt")) -ne "local`n") { throw "held-back.txt was lost" }
Clear-Marker "reject-lock"
$refusedAgain = Invoke-VccGitSync @("sync", "--repo", $a, "push", "--remote", $url, "--install-id", $idA, "--host", "pc-a", "--vrc-get", $vrc, "--engine-lock")
Assert-Ok $refusedAgain "synced"
Assert-LockAbsent

# Release after a successful send fails. Reconnect releases and does not push main again.
$beforeRelease = (Invoke-GitText @("--git-dir", $bare, "rev-list", "--count", "refs/heads/main")).Trim()
Set-Marker "fail-lock-delete"
Write-Text (Join-Path $a "sent.txt") "sent`n"
$pending = Invoke-VccGitSync @("sync", "--repo", $a, "push", "--remote", $url, "--install-id", $idA, "--host", "pc-a", "--vrc-get", $vrc, "--engine-lock")
Assert-Stop $pending "release-pending"
if ($pending.Text -notmatch "pushed: true") { throw "release-pending did not send`n$($pending.Text)" }
if ($pending.Text -notmatch "ロック解放は未完了") { throw "release message missing" }
if ([string]::IsNullOrWhiteSpace((Get-RemoteLock))) { throw "release-pending deleted the lock" }
Clear-Marker "fail-lock-delete"
$pendingAgain = Invoke-VccGitSync @("sync", "--repo", $a, "push", "--remote", $url, "--install-id", $idA, "--host", "pc-a", "--vrc-get", $vrc, "--engine-lock")
Assert-Ok $pendingAgain "synced"
if ($pendingAgain.Text -notmatch "ロックを解放した") { throw "reconnect did not release" }
Assert-LockAbsent
$afterRelease = (Invoke-GitText @("--git-dir", $bare, "rev-list", "--count", "refs/heads/main")).Trim()
if ([int]$afterRelease -ne ([int]$beforeRelease + 1)) { throw "release retry pushed main again (${beforeRelease} to ${afterRelease})" }

$catch2 = Invoke-VccGitSync @("sync", "--repo", $b, "pull", "--remote", $url, "--install-id", $idB, "--host", "pc-b", "--vrc-get", $vrc, "--engine-lock")
Assert-Ok $catch2 "synced"

# T6: a stale lock is shown and not stolen. The owner commits the leftover file on the next push.
$held6 = Invoke-VccGitSync @("sync", "--repo", $a, "lock", "acquire", "--remote", $url, "--install-id", $idA, "--host", "pc-a")
if ($held6.Code -ne 0) { throw $held6.Text }
$oid6 = Get-FirstValue $held6.Text "acquired: "
Write-Text (Join-Path $a "owner-note.txt") "still-here`n"
$staleView = Invoke-VccGitSync @("sync", "--repo", $b, "status", "--remote", $url, "--install-id", $idB, "--host", "pc-b", "--engine-lock", "--stale-after-ms=-1")
if ($staleView.Code -ne 0) { throw $staleView.Text }
if ($staleView.Text -notmatch "phase: stale-suspected") { throw "status did not show stale-suspected`n$($staleView.Text)" }
if ($staleView.Text -notmatch "自動では奪取しない") { throw "status did not say it will not steal" }
if ((Get-RemoteLock) -ne $oid6) { throw "status stole or moved the lock" }
Write-Text (Join-Path $b "nope.txt") "nope`n"
$stalePush = Invoke-VccGitSync @("sync", "--repo", $b, "push", "--remote", $url, "--install-id", $idB, "--host", "pc-b", "--vrc-get", $vrc, "--engine-lock", "--stale-after-ms=-1")
Assert-Stop $stalePush "stale-suspected"
if ($stalePush.Text -notmatch "自動では奪取しない") { throw "push stole or did not explain" }
if ((Get-RemoteLock) -ne $oid6) { throw "stale push changed the lock" }
Invoke-GitText @("--git-dir", $bare, "cat-file", "-e", "refs/heads/main:nope.txt") | Out-Null
if ($LASTEXITCODE -eq 0) { throw "stale push wrote nope.txt to main" }
Invoke-GitText @("--git-dir", $bare, "cat-file", "-e", "refs/heads/main:owner-note.txt") | Out-Null
if ($LASTEXITCODE -eq 0) { throw "owner-note.txt was on main before the owner returned" }
$ownerBack = Invoke-VccGitSync @("sync", "--repo", $a, "push", "--remote", $url, "--install-id", $idA, "--host", "pc-a", "--vrc-get", $vrc, "--engine-lock")
Assert-Ok $ownerBack "synced"
Invoke-GitText @("--git-dir", $bare, "cat-file", "-e", "refs/heads/main:owner-note.txt") | Out-Null
if ($LASTEXITCODE -ne 0) { throw "owner restart did not send owner-note.txt" }
$ownerAfter = Invoke-GitText @("--git-dir", $bare, "log", "-1", "--format=%B", "refs/vcc-git-sync/lock")
if ($ownerAfter -notmatch $idA) { throw "owner push dropped the lock: $ownerAfter" }

# T7: steal only with the observed oid. A changed oid fails. The old owner then does not push.
$current = Get-RemoteLock
if ([string]::IsNullOrWhiteSpace($current)) { throw "owner push released the lock" }
$beat = Invoke-VccGitSync @("sync", "--repo", $a, "lock", "heartbeat", "--remote", $url, "--expect", $current, "--install-id", $idA, "--host", "pc-a")
if ($beat.Code -ne 0) { throw $beat.Text }
$beatOid = Get-FirstValue $beat.Text "heartbeat: "
if ([string]::IsNullOrWhiteSpace($beatOid) -or $beatOid -eq $current) { throw "heartbeat did not advance the oid: $($beat.Text)" }
$tooLate = Invoke-VccGitSync @("sync", "--repo", $b, "lock", "steal", "--remote", $url, "--observed", $current, "--install-id", $idB, "--host", "pc-b")
if ($tooLate.Code -eq 0) { throw "steal of a stale observation succeeded" }
if ((Get-RemoteLock) -ne $beatOid) { throw "failed steal changed the lock" }
$stole = Invoke-VccGitSync @("sync", "--repo", $b, "lock", "steal", "--remote", $url, "--observed", $beatOid, "--install-id", $idB, "--host", "pc-b")
if ($stole.Code -ne 0) { throw $stole.Text }
$stolenOid = Get-RemoteLock
if ([string]::IsNullOrWhiteSpace($stolenOid) -or $stolenOid -eq $beatOid) { throw "steal did not write a new oid" }
$stolenOwner = Invoke-GitText @("--git-dir", $bare, "log", "-1", "--format=%B", "refs/vcc-git-sync/lock")
if ($stolenOwner -notmatch $idB) { throw "steal owner is not pc-b: $stolenOwner" }
Write-Text (Join-Path $a "lost.txt") "keep-local`n"
$lost = Invoke-VccGitSync @("sync", "--repo", $a, "push", "--remote", $url, "--install-id", $idA, "--host", "pc-a", "--vrc-get", $vrc, "--engine-lock")
Assert-Stop $lost "lock-lost"
if ($lost.Text -notmatch "main は送らない") { throw "lost push did not explain`n$($lost.Text)" }
if ((Read-Text (Join-Path $a "lost.txt")) -ne "keep-local`n") { throw "lost.txt was removed" }
Invoke-GitText @("--git-dir", $bare, "cat-file", "-e", "refs/heads/main:lost.txt") | Out-Null
if ($LASTEXITCODE -eq 0) { throw "lost.txt was pushed" }
if ((Get-RemoteLock) -ne $stolenOid) { throw "lost push deleted B's lock" }

Write-Host "M2 sandbox checks passed."
```
