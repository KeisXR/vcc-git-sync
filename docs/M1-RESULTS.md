# M1 結果

この文書は `docs/DESIGN.md` v0.4 の M1（安全な CLI 同期エンジン、§15.2）について、実装した範囲と、Windows の PC で人が実行する手順をまとめたもの。終了コードは DESIGN の表と一致する。

エンジンは別クレートには分けず、`crates/core` の `engine` に置いた。CLI は既存の `vcc-git-sync` に `sync status / pull / push / launch / recover` を足した。エンジンの push は `git push origin main:refs/heads/main` のみで、`--force` も `--force-with-lease` も付けない。ロック ref は今は既定で使う。この手順は M1 の「ロック ref を書かない」確認なので、エンジンの sync には `--no-engine-lock` を付ける。相手がロックを持っているときは、そのフラグだけでは `main` を送らない。送るには追加で `--allow-locked-push` が必要で、警告を出して非 force のまま送る。`sync push --with-lock` は M0 のワンショットである。`--json` はサブコマンドの前でも後でも置ける。bare を作るときは `git init --bare -b main` が必須である。

作業環境は Linux（Git 2.43、git-lfs 3.8）。`cargo fmt`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` は Rust 1.99.1 で通した。クレートの `rust-version` は 1.83 のまま。`16ee07b` の GitHub Actions は `ubuntu-latest` と `windows-latest` の両方で fmt、clippy、test が success。push は run `41768583367`、pull request は run `41768591595`。最初の Windows 実行では T12 の偽 `vrc-get` がマーカーを書けず、`16ee07b` でスクリプトの隣に書くように直した。

## 実装したもの

| 領域 | 内容 |
|---|---|
| 事前検査 | Git の途中状態（`index.lock`、`MERGE_HEAD`、rebase、cherry-pick、revert）があれば Error。ファイルは消さない。HEAD が `main` 以外なら Error。`Temp/UnityLockfile` が通常ファイルなら開始しない。空き容量が 2GiB 未満なら、変更を書く前に Error |
| 操作キュー | 同じ種類の要求は、実行中か待ちにあれば捨てて 1 つにまとめる。CLI は 1 プロセス 1 操作なので、結合規則は単体テストで確認する。プロセスをまたぐ排他は `.git/vcc-git-sync/engine.lock`（`fd-lock` の書き込みロック）。取れなければ「別の同期処理が実行中」で、state も journal も書かない |
| ジャーナル | `.git/vcc-git-sync/journal.json`。ステップが進むたびに上書きし、成功したら消す。`recover` は残っていれば再点検する。`git-push` / `lfs-push` / `fetch` / `push` の途中で、`origin/main` がジャーナルの HEAD と一致すれば push 済みとみなし、二重には送らない。一致しなければ `pending-push` のままにし、`recover` からは push しない |
| ローカル commit | 作業ツリーが汚れていれば、pull / push の前に `auto: <host> <時刻> (+N/-M files)` で commit する。件数は `--untracked-files=all` のファイル数で、未追跡ディレクトリ 1 行にはまとめない。削除は `D`、それ以外は加算。§8.2 で止められたときは commit せず、ファイルと HEAD はそのまま。`templates/.gitattributes` は `manifest.json` / `packages-lock.json` / `vpm-manifest.json` を `text eol=lf` にする。新規のその 3 ファイルは commit 後に作業ツリーも LF にする。HEAD に既にあるブロブは、作業ツリーとの差が改行だけのときは索引を HEAD に戻し、改行を書き換えない。Unity YAML と LFS 対象には追加の text 規則を付けない |
| pull | `GIT_LFS_SKIP_SMUDGE=1 git merge --ff-only origin/main`。ahead と behind が両方あれば §6.4 の退避で、merge しない。behind だけなら ff-only |
| LFS | 取得は `git lfs fetch origin main` のあと `git lfs checkout`。送信は `git lfs push origin main` が成功してから Git の push。LFS 送信が失敗したら Git の push は呼ばず、`git_push_attempted` は false、phase は `pending-push`、メッセージは `LFS送信失敗` で始まる |
| resolve | `locked` のフォルダが無い、または pull の前後で `vpm-manifest.json` / `packages-lock.json` のハッシュが変わったときだけ `vrc-get resolve -p <sandbox>`。プログラムが無いときは `resolve: missing-vrc-get` と警告。欠落フォルダが無ければ、その警告だけで `synced` になれる。pull で欠落が残るときは `resolve-failed`（終了コード 1）で、Git は戻さない。push が `main` を送ったあと欠落が残るときは `sent-resolve-incomplete`（終了コード 2）。メッセージは「送信は成功した。復元(resolve)は未完了。」。次の pull でプログラムが使えれば resolve をやり直せる |
| 分類 | M0 と同じ。`package.json` の name と version が `vpm-manifest.json` の locked と一致するフォルダは追跡しない。手作りは `local`、不一致と読めない `package.json` は `modified` で追跡する |
| 整合性 | この実行で新規になる（HEAD に無い）`Assets/` ファイルに `.meta` が無いときだけ commit を止める。パスのどの要素かが `.` で始まる、`~` で終わる、`cvs`（大文字小文字を問わない）、または拡張子 `.tmp` なら Unity は取り込まないので .meta を要求しない。未追跡ディレクトリの中も `--untracked-files=all` で見る。HEAD にあるファイルの編集は `missing-meta` の警告だけで止めない。大文字小文字だけ違うパス、Windows 予約名、シンボリックリンクは止める。50MB を超える非 LFS と、NFC でない名前と、180 バイトを超えるパスは警告。`EditorSettings` の `m_SerializationMode` が 2 以外、または version control の mode が Visible Meta Files でないときは、起動してよい状態にしない。設定ファイルが無いことだけでは止めない（M0 で保存場所が未確定のため） |
| 競合 | 退避ブランチ `vcc-git-sync/conflict/<install id の16進8桁>/<UTC>-<oid>` を作り、新規ブランチとしてだけ送る。phase は `paused-conflict`。preview は作業ツリーを変えない。①②は、ブランチがリモートにあり、作業ツリーがクリーンで、Unity が閉じていて、`--confirm` があるときだけ。①は `git reset --keep origin/main`。②は `git commit-tree <HEAD tree> -p origin/main -p HEAD` のあと ff-only で進め、LFS 送信、非 force の push。確認文には「両方の変更は自動では統合されません」、採用する側としない側、`変更` / `削除` / `追加`（40 件まで）、取り出し先を出す |
| Unity | ロックファイル、またはテスト用の probe。`fetch` と `git lfs fetch` は子プロセスを止めて `open-unsynced`。merge、`git lfs checkout`、resolve、commit、git push は最後まで行い、その後の手順は始めない。中断したあと、pull / push は自動 commit しない。`recover --choose retry --confirm` は LFS と resolve をやり直す（merge はやり直さない）。`recover --choose record --confirm` はこの状態を commit する。`--confirm` が無ければ何も変えない |
| launch | pull し、ahead なら push する。`synced` かつ整合性が止まっていず、Unity が開いていなければ `--unity-exe` を `-projectPath` だけで起動する。条件を満たさなければ `unity: not started` で終了コード 1 |
| 印 | エンジンは印の無い checkout を開かない。2 台目はコピーを新しく作らず、`git clone` のあと `vcc-git-sync sandbox-mark --dest <clone> --source <重ならない実ディレクトリ>` で印を付ける |

状態は `.git/vcc-git-sync/state.json` に残る。`open-unsynced` と `paused-conflict` は、次の pull / push をその場で止める。

## 終了コード

| コマンド | 0 | 1 | 2 |
|---|---|---|---|
| `sync status` | 常に 0（表示だけ） | | |
| `sync pull` / `sync push` | `synced`、`paused-conflict`、`idle`、behind で止めたとき | `pending-push`、`offline`、`resolve-failed`、`lfs-incomplete`、`open-unsynced`。Unity 起動中や整合性で commit できないときは Error | `sent-resolve-incomplete`。`main` への送信は成功し、復元(resolve)は未完了。stderr は「送信は成功した。復元(resolve)は未完了。」 |
| `sync launch` | `ready_to_launch` が true | それ以外。起動しなかったときも 1 | |
| `sync recover` | preview、`paused-conflict`、`open-unsynced` の確認前、復帰が済んだとき | `pending-push`、`offline`、`resolve-failed`、`lfs-incomplete` | 復帰の結果が `sent-resolve-incomplete` のとき |

`paused-conflict` の 0 は、設計どおり止まったという意味で、送信できたという意味ではない。`pending-push` の 1 は、ローカルの commit とファイルは残っている。pull で locked のフォルダが欠落したままのときは 2 ではなく 1（`resolve-failed`）のまま。2 は「送れたが、この PC の resolve は終わっていない」だけに使う。ロックがオンのときの `locked` などは DESIGN の表どおり 1。正本は DESIGN の終了コード表である。

## 自動テスト

`crates/core/tests/m1_engine.rs` がローカルの bare リポジトリに対して実行する。ネットワーク断は、remote URL を存在しない `file://` に付け替える。Unity は `Temp/UnityLockfile` か、ステップ名を返す probe。`vrc-get` はテストが渡す無いパスか、ディレクトリを作るだけの偽スクリプトで、実在の `vrc-get` は呼ばない。

| ID | 見ていること |
|---|---|
| T1 | push した内容を、別の clone（印は `sandbox-mark`）が pull で復元する。LFS の実体が戻り、`refs/vcc-git-sync/lock` は空 |
| T2 | 逆方向。相手が足したファイルと LFS の実体が戻る |
| T3 | 分岐すると preview を出し、確認前は HEAD もファイルも変えない。①のあと相手のファイルになり、退避ブランチにこちらのファイルが残る。②のあとこの PC のファイルのまま、相手の先端は第 1 親に残る。どちらも `main` を force しない |
| T4 | 存在しない remote への push は `pending-push`。commit とファイルは残り、bare の `main` は増えない。URL を戻すと 1 回で送れる。ロックの確認はしない |
| T5 | `lfs.url` を届かない場所にすると LFS 送信が失敗し、Git の push は呼ばれない。bare の `main` は増えない。設定を外すと送れる |
| T9 | 汚れた pull は先にローカル commit し、両方の履歴を残して `paused-conflict`。相手の commit は bare に残る |
| T10 | 手作りと version 不一致は追跡される。locked と一致する中身は追跡されない。相手の pull は、フォルダが無く `vrc-get` も無いので `resolve-failed`。ファイルは残る。フォルダを作るだけの偽 `vrc-get` で次の pull が `synced` になり、その中身は索引に入らない |
| T11 | push 途中のジャーナルを `recover` しても二重に push しない。残っている `index.lock` は消さず Error |
| T12 | fetch と lfs fetch は中断できる。merge、lfs checkout、resolve は完了後に止まる。中断後の pull は commit しない。record は `--confirm` が無いと commit しない。retry は merge をやり直さない。開始時のロックファイルは commit しない |
| T24 | ポインタのまま、長さが違う、ローカルストアのオブジェクトが壊れている、のそれぞれで `lfs-incomplete`。戻すと `synced` |
| 失敗時の保持 | 空き容量不足、新規 `.meta` 無し、シンボリックリンク（Unix）で push が失敗しても、書いたファイルと HEAD は残る |
| `.meta` | 新規ディレクトリ内の `.meta` 無しは最初の push で止まる。HEAD に直接 commit してあるファイルの編集は警告だけで送る |
| 件数 | `Extras/a.txt` と `Extras/b.txt` の追加は `(+2/-0 files)` |
| resolve の 2 | locked のフォルダが無く `vrc-get` も無い push は `sent-resolve-incomplete` かつ `pushed: true`。相手の pull は `resolve-failed` |
| 改行 | 新規の `Packages/manifest.json`（CRLF で書いたもの）はブロブも作業ツリーも LF。HEAD にある CRLF の `vpm-manifest.json` は、別ファイルを commit してもブロブが変わらない |

`crates/cli/tests/cli_safety.rs` の `engine_push_has_no_lock_and_recover_prints_the_conflict_text` は、`--with-lock` の無い push が `lock oid:` を出さないことと、recover の preview がファイルを変えないことを見る。

## 設計とのずれ

- 常駐ワーカーは無い。M1 はコマンドが終わる CLI で、直列化は `engine.lock` と、プロセス内キューの結合規則で表す。1 分から 30 分の再試行バックオフは、ポーリングが無いので入れていない。
- ロック ref、心拍、push 直前の所有権確認は M2。M1 の保護は非 force の `main` だけ。
- Unity のプロセスと `-projectPath` は見ていない。ロックファイルが残っていてプロセスが無い場合も「開いている」とし、`CrashSuspected` とは分けない。
- ディスク余裕は「これから取る LFS のサイズ + 2GB」ではなく、空き容量 2GiB の固定値。テストは 0 と、足りない場合の `u64::MAX` を使う。
- ALCOM が起動中かどうかの警告は出さない。
- `index.lock` を消すのは、このエンジンが自分の fetch / lfs fetch の子プロセスを止めた直後だけ。ユーザーの `index.lock` は残す。
- 設定ファイルが無いプロジェクトは、Visible Meta Files が未確認なので同期を止めない。ファイルがあり値が違うときは、commit と push はし、launch だけ止める。
- 別のファイルだけを編集しても、履歴が分岐すれば `paused-conflict` になる。これは「自動マージしない」方針どおりで、今回は変えない。将来の緩和案として、変更ファイルの集合が互いに素で、Unity が閉じていて、ユーザーが確認した場合に限り、安全に統合する選択肢を `recover` に足す余地がある。

## Windows の PC で確認する手順

対象は `C:\vcc-git-sync-sandbox\m1` だけ。`D:\ALCOM` と ALCOM のデータ（`vrc-get.db`、`vcc.liteDb`、設定 JSON）には書かない。Unity が開いている別のプロジェクトには触らない。この手順は本物の Unity も本物の `vrc-get resolve` も起動しない。2 台目は `sandbox-copy` ではなく、同じ bare リポジトリの clone に印を付ける。

PowerShell 5.1 では、先にコンソールを UTF-8 にする。外部コマンドのあいだだけ `ErrorActionPreference` を `Continue` に戻す。作業ツリーが汚れていれば、このスクリプトは止める。`C:\vcc-git-sync-sandbox\m1` が既にあるときも消さずに止める。構文は Linux 上の PowerShell 7.4 でパースした。5.1 の実行そのものはこの環境ではしていない。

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
    if ($result.Code -ne 0) { throw "expected exit 0 and phase $phase`n$($result.Text)" }
    if ($result.Text -notmatch [regex]::Escape("phase: $phase")) { throw "expected phase $phase`n$($result.Text)" }
}
function Write-Text($path, $text) {
    [System.IO.File]::WriteAllText($path, $text, $utf8)
}
function Read-Text($path) {
    [System.IO.File]::ReadAllText($path, $utf8)
}
function Assert-SameBytes($left, $right) {
    $a = [System.IO.File]::ReadAllBytes($left)
    $b = [System.IO.File]::ReadAllBytes($right)
    if ($a.Length -ne $b.Length) { throw "length $($a.Length) vs $($b.Length): $left $right" }
    for ($i = 0; $i -lt $a.Length; $i++) {
        if ($a[$i] -ne $b[$i]) { throw "bytes differ at ${i}: $left $right" }
    }
}

$repo = "C:\vcc-git-sync-work\repo"
$root = "C:\vcc-git-sync-sandbox\m1"
if ($root -notlike "C:\vcc-git-sync-sandbox\*") { throw "sandbox path is not under C:\vcc-git-sync-sandbox" }
if (Test-Path $root) { throw "$root already exists. Rename it. This script does not delete it and does not write to D:\ALCOM." }
if (-not (Test-Path $repo)) { throw "work repo is missing: $repo" }

Set-Location $repo
if ((Invoke-GitText @("status", "--porcelain")).Trim()) { throw "work repo is dirty. Move those changes aside first." }
if ((Invoke-Native git @("fetch", "origin", "cursor/m1-sync-engine-e46a")) -ne 0) { throw "git fetch failed" }
if ((Invoke-Native git @("switch", "cursor/m1-sync-engine-e46a")) -ne 0) {
    if ((Invoke-Native git @("switch", "--track", "origin/cursor/m1-sync-engine-e46a")) -ne 0) {
        throw "could not check out cursor/m1-sync-engine-e46a"
    }
}
if ((Invoke-Native git @("pull", "--ff-only", "origin", "cursor/m1-sync-engine-e46a")) -ne 0) { throw "git pull failed" }

if ((Invoke-Native cargo @("test", "--workspace")) -ne 0) { throw "cargo test failed. It uses temp directories only and does not write to D:\ALCOM." }

if ((Invoke-Native cargo @("build", "--release", "-p", "vcc-git-sync-cli")) -ne 0) { throw "build failed" }
$exe = Join-Path $repo "target\release\vcc-git-sync.exe"
if (-not (Test-Path $exe)) { throw "binary missing: $exe" }

New-Item -ItemType Directory -Path $root | Out-Null
$source = Join-Path $root "source"
$a = Join-Path $root "pc-a"
$b = Join-Path $root "pc-b"
$bare = Join-Path $root "remote.git"
$url = "file:///C:/vcc-git-sync-sandbox/m1/remote.git"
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
[System.IO.File]::WriteAllBytes((Join-Path $source "pic.png"), [Text.Encoding]::ASCII.GetBytes("png-bytes-for-lfs-round-trip-001"))

$copied = Invoke-VccGitSync @("sandbox-copy", "--source", $source, "--destination", $a)
if ($copied.Code -ne 0) { throw $copied.Text }
$inited = Invoke-VccGitSync @("sync", "--repo", $a, "init")
if ($inited.Code -ne 0) { throw $inited.Text }

if ((Invoke-Native git @("init", "--bare", "-b", "main", $bare)) -ne 0) { throw "bare init failed" }

# T1: pc-a push, pc-b clone + mark, pull restores the LFS bytes. No lock ref.
$pushA = Invoke-VccGitSync @("sync", "--repo", $a, "push", "--no-engine-lock", "--remote", $url, "--install-id", $idA, "--host", "pc-a")
Assert-Ok $pushA "synced"
if ($pushA.Text -match "lock oid:") { throw "engine push must not print lock oid" }
$lock = Invoke-GitText @("ls-remote", $url, "refs/vcc-git-sync/lock")
if ($LASTEXITCODE -ne 0) { throw "ls-remote failed" }
if (-not [string]::IsNullOrWhiteSpace($lock)) { throw "lock ref was written: $lock" }

$env:GIT_LFS_SKIP_SMUDGE = "1"
if ((Invoke-Native git @("clone", $url, $b)) -ne 0) { throw "clone failed" }
Remove-Item Env:GIT_LFS_SKIP_SMUDGE
$marked = Invoke-VccGitSync @("sandbox-mark", "--dest", $b, "--source", $bare)
if ($marked.Code -ne 0) { throw $marked.Text }
if ((Invoke-Native git @("-C", $b, "remote", "set-url", "origin", $url)) -ne 0) { throw "set-url failed" }
$pullB = Invoke-VccGitSync @("sync", "--repo", $b, "pull", "--no-engine-lock", "--remote", $url, "--install-id", $idB, "--host", "pc-b")
Assert-Ok $pullB "synced"
if ($pullB.Text -notmatch "lfs: complete") { throw "LFS was not complete`n$($pullB.Text)" }
Assert-SameBytes (Join-Path $a "pic.png") (Join-Path $b "pic.png")
$pngExpect = [Text.Encoding]::ASCII.GetBytes("png-bytes-for-lfs-round-trip-001")
$pngGot = [System.IO.File]::ReadAllBytes((Join-Path $b "pic.png"))
if ($pngGot.Length -ne $pngExpect.Length) { throw "pic.png is not the LFS payload (length $($pngGot.Length))" }
if ((Read-Text (Join-Path $b "Assets\note.txt")) -ne "note`n") { throw "note.txt was not restored" }

# T2: the other direction.
Write-Text (Join-Path $b "from-b.txt") "from-b`n"
$pushB = Invoke-VccGitSync @("sync", "--repo", $b, "push", "--no-engine-lock", "--remote", $url, "--install-id", $idB, "--host", "pc-b")
Assert-Ok $pushB "synced"
$pullA = Invoke-VccGitSync @("sync", "--repo", $a, "pull", "--no-engine-lock", "--remote", $url, "--install-id", $idA, "--host", "pc-a")
Assert-Ok $pullA "synced"
if ((Read-Text (Join-Path $a "from-b.txt")) -ne "from-b`n") { throw "from-b.txt did not arrive" }

# T3: diverge, preview changes nothing, then adopt remote, then adopt local.
Write-Text (Join-Path $a "side-a.txt") "alpha`n"
$pushA2 = Invoke-VccGitSync @("sync", "--repo", $a, "push", "--no-engine-lock", "--remote", $url, "--install-id", $idA, "--host", "pc-a")
Assert-Ok $pushA2 "synced"
Write-Text (Join-Path $b "side-b.txt") "beta`n"
$conflict = Invoke-VccGitSync @("sync", "--repo", $b, "push", "--no-engine-lock", "--remote", $url, "--install-id", $idB, "--host", "pc-b")
Assert-Ok $conflict "paused-conflict"
if ($conflict.Text -notmatch "両方の変更は自動では統合されません") { throw "confirmation text missing`n$($conflict.Text)" }
$headBefore = (Invoke-GitText @("-C", $b, "rev-parse", "HEAD")).Trim()
$preview = Invoke-VccGitSync @("sync", "--repo", $b, "recover", "--no-engine-lock", "--choose", "preview", "--remote", $url, "--install-id", $idB, "--host", "pc-b")
Assert-Ok $preview "paused-conflict"
if ($preview.Text -notmatch "作業ツリーは変えません") { throw "preview did not say it keeps the worktree" }
if ((Invoke-GitText @("-C", $b, "rev-parse", "HEAD")).Trim() -ne $headBefore) { throw "preview moved HEAD" }
if ((Read-Text (Join-Path $b "side-b.txt")) -ne "beta`n") { throw "preview changed side-b.txt" }
$branch = ([regex]::Match($conflict.Text, "conflict: (\S+)")).Groups[1].Value
if ([string]::IsNullOrWhiteSpace($branch)) { throw "conflict branch was not printed" }

$adoptRemote = Invoke-VccGitSync @("sync", "--repo", $b, "recover", "--no-engine-lock", "--choose", "remote", "--confirm", "--remote", $url, "--install-id", $idB, "--host", "pc-b")
if ($adoptRemote.Code -ne 0) { throw $adoptRemote.Text }
if ($adoptRemote.Text -match "phase: paused-conflict") { throw "remote adopt stayed paused`n$($adoptRemote.Text)" }
if ((Read-Text (Join-Path $b "side-a.txt")) -ne "alpha`n") { throw "remote adopt did not take side-a.txt" }
if (Test-Path (Join-Path $b "side-b.txt")) { throw "remote adopt left side-b.txt in the worktree" }
Invoke-GitText @("-C", $b, "cat-file", "-e", "${branch}:side-b.txt") | Out-Null
if ($LASTEXITCODE -ne 0) { throw "rejected side was not kept on the conflict branch" }

Write-Text (Join-Path $a "side-a2.txt") "alpha-2`n"
$pushA3 = Invoke-VccGitSync @("sync", "--repo", $a, "push", "--no-engine-lock", "--remote", $url, "--install-id", $idA, "--host", "pc-a")
Assert-Ok $pushA3 "synced"
$remoteTip = (Invoke-GitText @("-C", $a, "rev-parse", "HEAD")).Trim()
Write-Text (Join-Path $b "side-b2.txt") "beta-2`n"
$conflict2 = Invoke-VccGitSync @("sync", "--repo", $b, "push", "--no-engine-lock", "--remote", $url, "--install-id", $idB, "--host", "pc-b")
Assert-Ok $conflict2 "paused-conflict"
$localTip = (Invoke-GitText @("-C", $b, "rev-parse", "HEAD")).Trim()
$adoptLocal = Invoke-VccGitSync @("sync", "--repo", $b, "recover", "--no-engine-lock", "--choose", "local", "--confirm", "--remote", $url, "--install-id", $idB, "--host", "pc-b")
Assert-Ok $adoptLocal "synced"
if ((Read-Text (Join-Path $b "side-b2.txt")) -ne "beta-2`n") { throw "local adopt dropped side-b2.txt" }
if (Test-Path (Join-Path $b "side-a2.txt")) { throw "local adopt put the rejected file into the worktree" }
if ((Invoke-GitText @("-C", $b, "rev-parse", "HEAD^1")).Trim() -ne $remoteTip) { throw "first parent is not the remote tip" }
if ((Invoke-GitText @("-C", $b, "rev-parse", "HEAD^2")).Trim() -ne $localTip) { throw "second parent is not the local tip" }
Invoke-GitText @("-C", $b, "cat-file", "-e", "${remoteTip}:side-a2.txt") | Out-Null
if ($LASTEXITCODE -ne 0) { throw "rejected remote file is not in the first parent" }
$bareMain = (Invoke-GitText @("--git-dir", $bare, "rev-parse", "refs/heads/main")).Trim()
if ($bareMain -ne (Invoke-GitText @("-C", $b, "rev-parse", "HEAD")).Trim()) { throw "bare main was not updated by the non-force push" }
$lock2 = Invoke-GitText @("ls-remote", $url, "refs/vcc-git-sync/lock")
if (-not [string]::IsNullOrWhiteSpace($lock2)) { throw "lock ref was written: $lock2" }

# A failed push keeps the file and the commit. The missing remote is still under the sandbox.
$bareBefore = (Invoke-GitText @("--git-dir", $bare, "rev-parse", "refs/heads/main")).Trim()
Write-Text (Join-Path $a "keep-offline.txt") "keep-me`n"
$missing = "file:///C:/vcc-git-sync-sandbox/m1/missing.git"
if ((Invoke-Native git @("-C", $a, "remote", "set-url", "origin", $missing)) -ne 0) { throw "set-url to the missing remote failed" }
$offline = Invoke-VccGitSync @("sync", "--repo", $a, "push", "--no-engine-lock", "--remote", $missing, "--install-id", $idA, "--host", "pc-a")
if ($offline.Code -eq 0) { throw "offline push should exit 1`n$($offline.Text)" }
if ($offline.Text -notmatch "phase: pending-push") { throw "expected pending-push`n$($offline.Text)" }
if ((Read-Text (Join-Path $a "keep-offline.txt")) -ne "keep-me`n") { throw "offline push lost the file" }
if ((Invoke-GitText @("--git-dir", $bare, "rev-parse", "refs/heads/main")).Trim() -ne $bareBefore) { throw "offline push moved bare main" }
if ((Invoke-Native git @("-C", $a, "remote", "set-url", "origin", $url)) -ne 0) { throw "set-url back to the bare remote failed" }
# pc-b already updated main with adopt-local. pc-a has not pulled that main, so the retry diverges.
$retried = Invoke-VccGitSync @("sync", "--repo", $a, "push", "--no-engine-lock", "--remote", $url, "--install-id", $idA, "--host", "pc-a")
Assert-Ok $retried "paused-conflict"
if ($retried.Text -notmatch "conflict: (\S+)\s+pushed: true") { throw "conflict branch was not marked pushed`n$($retried.Text)" }
$resent = ([regex]::Match($retried.Text, "conflict: (\S+)")).Groups[1].Value
if ([string]::IsNullOrWhiteSpace($resent)) { throw "conflict branch was not printed" }
$resentRemote = Invoke-GitText @("ls-remote", $url, "refs/heads/$resent")
if ($LASTEXITCODE -ne 0) { throw "ls-remote of the conflict branch failed" }
if ([string]::IsNullOrWhiteSpace($resentRemote)) { throw "conflict branch was not on the remote: $resent" }
Invoke-GitText @("--git-dir", $bare, "cat-file", "-e", "refs/heads/${resent}:keep-offline.txt") | Out-Null
if ($LASTEXITCODE -ne 0) { throw "keep-offline.txt is not on the conflict branch" }
if ((Read-Text (Join-Path $a "keep-offline.txt")) -ne "keep-me`n") { throw "retry lost the file" }
if ((Invoke-GitText @("--git-dir", $bare, "rev-parse", "refs/heads/main")).Trim() -ne $bareBefore) { throw "resend moved bare main" }

# Unity lockfile: pull does not commit. Remove the lockfile afterwards.
Write-Text (Join-Path $b "while-open.txt") "untouched`n"
New-Item -ItemType Directory -Path (Join-Path $b "Temp") -Force | Out-Null
Write-Text (Join-Path $b "Temp\UnityLockfile") "open`n"
$headOpen = (Invoke-GitText @("-C", $b, "rev-parse", "HEAD")).Trim()
$blocked = Invoke-VccGitSync @("sync", "--repo", $b, "pull", "--no-engine-lock", "--remote", $url, "--install-id", $idB, "--host", "pc-b")
if ($blocked.Code -eq 0) { throw "pull while Unity is open should fail" }
if ((Read-Text (Join-Path $b "while-open.txt")) -ne "untouched`n") { throw "open Unity pull changed the file" }
if ((Invoke-GitText @("-C", $b, "rev-parse", "HEAD")).Trim() -ne $headOpen) { throw "open Unity pull created a commit" }
Remove-Item (Join-Path $b "Temp\UnityLockfile")

Write-Host "M1 sandbox checks passed under $root"
Write-Host "D:\ALCOM was not a path in this script."
```

`vrc-get` が PATH に無いとき、上の `synced` でも `resolve: missing-vrc-get` と「vrc-get が PATH にありません」が出る。この手順の `vpm-manifest.json` は `locked` が空なので、欠落フォルダは無く、その警告だけで同期完了になる。PATH にあるときは `--version` だけが走ることがある。`resolve -p` を `D:\ALCOM` に向けない。

空き容量が 2GiB 未満だと、push の前に `disk free ... is below the margin` で止まり、ファイルは commit されない。

`sync push --with-lock` は M0 の確認用で、この手順では使わない。使うと `refs/vcc-git-sync/lock` を作る。

## 未検証

- Forgejo 15.0.11。この M1 はローカルの bare リポジトリだけを使う。独自 ref、トークン、ブランチ保護は M0 の未検証のまま。
- macOS。確認する実機は Windows の PC だけ。
- 本物の Unity プロセスと `-projectPath`。起動の検知は `Temp/UnityLockfile` だけ。
- 本物の `vrc-get` がレジストリからパッケージを展開すること。自動テストの resolve は、指定したフォルダを作るだけのスクリプト。
- 2 台の物理 PC。この手順の pc-a と pc-b は同じディスク上の 2 つの sandbox。
