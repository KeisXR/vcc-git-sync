# M0 結果

この文書は `docs/DESIGN.md` v0.4 の M0（実機検証のための最小実装）について、この作業環境で分かったことと、Windows 実機で人が実行する手順をまとめたもの。`DESIGN.md` は変更していない。

作業環境は Linux（Rust 1.83、Git 2.43、git-lfs 3.8）。Windows の PC では `bd87fe2` で M0 の全項目が合格した。経緯と未検証は末尾の「Windows の PC での検証の結論」にまとめた。途中の再確認（`849f886`、続いて `be27fee`）では、テスト 39 件、LFS 判定、終了コード、lock OID、データ保護は合格し、残っていたのは Packages の分類だけだった。ALCOM は VPM パッケージを `Packages/` 直下に置くため、`packages-lock.json` は `source: embedded` と `version: file:<name>` になる。`vpm-manifest.json` の `locked` にある name と version が `package.json` と一致するフォルダは中身を追跡しない。一致しないもの、`package.json` が読めないもの、マニフェストに無いフォルダは追跡して警告する。この分類の Windows 再確認は、既に SDK をコミットした `MyWorld-recheck2` に対する増分で行う。GitHub Actions は `ubuntu-latest` と `windows-latest` の両方で fmt、clippy、test を走らせる。

## 安全策

同期コマンドは、印の付いたサンドボックスコピー以外では動かない。

- `vcc-git-sync sandbox-copy --source <元> --destination <コピー>` がコピーを作り、隣に `<コピー名>.vcc-git-sync-sandbox.json` を書く。
- コピー先が元パスと同一、または親子関係にあるときは拒否する。比較は一つの正規化（`\\?\` と `\\?\UNC\` を外す、`\` を `/` にする、`.` と `..` を除く、NFC、存在するパスは canonical）で行う。Windows では大文字小文字も同一視する。ドライブのキーは `d:/alcom/x` のように、コロンの直後のスラッシュは一つ。マークには `C:/...` を書き、以前の `\\?\C:\...` も同じディレクトリとして受け付ける。Git に渡すパスも `C:/...` で、`\\?\` は付けない。
- プロジェクト直下の `Library` / `Temp` / `Logs` / `obj`（大文字小文字を問わない）はコピーしない。シンボリックリンクは再作成しない。
- `.git` がファイル（リンクされた worktree の gitdir ポインタ）のときは、コピー側からそのファイルを削除する。元の gitdir を指したままにしない。
- `.git` ディレクトリをコピーしたときは、コピーされたフックを `.git/hooks.vcc-git-sync-disabled` へ移し、`core.hooksPath` は設定しない。`\\?\` 付きの hooksPath は Git for Windows が起動できず、git-lfs がそのフォルダへフックを書くため。ロック ref の push だけ `--no-verify` を付ける。`main` の push には付けない。以前のコピーに `core.hooksPath` や `.git/vcc-git-sync-no-hooks` が残っている場合は、次の `sync --repo` で外す。`init` は `git lfs install --local` で、そのリポジトリだけの LFS フックを `.git/hooks` に置く。
- `sync --repo <パス>` は、そのパスに対応するマークが無いと拒否する。`sync --sandbox-copy <元>` は先にコピーを作り、そのコピーだけを対象にする。
- ALCOM/VCC のファイル（`vrc-get.db`、`vcc.liteDb`、`settings.json`、`settings_v2.json`）は、読む前に一時ディレクトリへ読み取りコピーする。SQLite はコピーを `mode=ro` と `PRAGMA query_only=ON` で開く。元ファイルは `File::open` による読み取り以外では開かない。
- 通常ブランチへの `--force` / `--force-with-lease`、`git pull`、`reset --hard`、`clean`、`--ff-only` の無い merge は、コマンド検査で拒否する。`main` への push は `git push origin main:refs/heads/main` のみ。
- Unity の `Temp/UnityLockfile` が通常ファイルとしてあるあいだは、commit / pull / push / diverge / conflict-save を開始しない。ロック ref の取得・心拍・解放は作業ツリーを変えないので、この検査の対象外。

検証で元の ALCOM プロジェクトを使う場合も、上記のコピーに対してだけ `init` / `commit` / `push` / `pull` を実行する。

## 実装したもの

| 領域 | 内容 |
|---|---|
| `crates/core`（`vcc-git-sync`） | 一覧読み取り、サンドボックスコピー、Git 子プロセス、ロック、初回 push、fast-forward、分岐検出、退避ブランチ、worktree 取り出し |
| `crates/cli`（バイナリ `vcc-git-sync`） | 上を実機で叩く CLI。Tauri は依存していない |
| 一覧の優先順 | ① `vrc-get/vrc-get.db` ② `vcc.liteDb` ③ `settings.json` の `userProjects` ④ `settings_v2.json` ⑤ `--manual`。最初に解析できた取得元を採用する（0 件でも「読めた」ならそれが優先）。使った取得元を出力に含める |
| LiteDB | 自前の最小リーダー。LiteDB 5 / file version 8 のヘッダから `projects` の `Path` / `UnityVersion` / `Type` / `LastModified` / `Favorite` だけを取る。LiteDB 4 は拒否する |
| ロック | `refs/vcc-git-sync/lock`。空ツリーのコミットメッセージが設計どおりの JSON。更新は `--force-with-lease`。取得後に `ls-remote` で着地した OID を確認する |
| 初回 push | ロック取得 → リモート `main` を確認 → 必要なら `git lfs push` → 非 force で `main`。取得時に同じ install が既にロックを持っていると、push の開始で心拍が新しい OID を作る。結果の `lock oid:` とそのサンドボックスが覚えている OID は、その新しい値。解放はその OID で行う。この push のためだけに取ったロックは、成功したときと「履歴が違う」ときに解放する。同じ install id がすでに持っていたロックは消さない。push 自体が失敗したときもロックは残す |
| 分岐 | `ahead` と `behind` が両方あるときは merge も reset もしない。`diverge` はそのとき終了コード 1。`conflict-save` がローカル `main` の先端で `vcc-git-sync/conflict/<install id の16進8桁>/<UTC>-<oid>` を作り、新規ブランチとしてだけ push する |
| 雛形 | `templates/.gitignore` と `templates/.gitattributes` をバイナリに同梱し、`init` で無いときだけ置く。`Library` / `Temp` / `Logs` / `obj` / `UserSettings` を除外。`Packages/*` は除外し、`manifest.json`、`packages-lock.json`、`vpm-manifest.json` だけ戻す。手制作のフォルダと、`package.json` が `vpm-manifest.json` の locked と食い違うフォルダは commit 時に管理ブロックで追跡に戻す |
| Git の出力 | パースに使う stdout / stderr は切らない。4,000 バイトで切るのはエラーメッセージの要約だけ。1,001 ファイルの `status --porcelain` と `lfs-status` で確認する |
| LFS 復元 | `sync lfs-status`。`git lfs fsck`、作業ツリーがポインタでないこと、Git blob のポインタ `size` 行と作業ツリーの長さ、その `oid sha256` と作業ツリーの SHA-256、LFS パスが `git status` に出ないこと。`git lfs ls-files -s` の `(20 KB)` は使わない。一覧があるだけでは complete にしない。未完了のとき終了コードは 1 |
| パッケージ | 既定はマニフェスト 3 ファイルだけを追跡する。判定は `vpm-manifest.json` の `locked` と `dependencies`。`Packages/<name>/package.json` の name と version が `locked` のエントリと一致すれば VPM 管理とし、中身は同期しない。`packages-lock.json` の `embedded` / `file:` は判定に使わない（ALCOM では VPM パッケージもその形になる）。マニフェストに無いフォルダ、`package.json` が無い・読めない、name または version が locked と食い違うフォルダは追跡して警告する。中身を全部追跡するのは `commit --track-packages-content` だけ。次の通常 commit で、すでに索引にある VPM 管理パッケージは索引から外れる（作業ツリーのファイルは残る）。`vrc-get` が PATH に無いときは、復元できない旨を警告する（処理は止めない）。`sync resolve` は印の付いたサンドボックスにだけ `vrc-get resolve -p` を実行し、二つの JSON の SHA-256 が変わったかを出す |

依存は `rusqlite`（SQLite を読むため。bundled）、`serde` / `serde_json`、`sha2`（読み取り前後のハッシュ）、`thiserror`、`unicode-normalization`（パスの NFC）、`uuid`（install id と lock session）、CLI の `clap`。BSON も LiteDB も Git も、外部クレートにはしていない。Rust 1.83 で組むため、`uuid` は 1.11.0、`clap` は 4.5.23 に固定した。より新しい版は edition 2024 や Rust 1.85 を要求する。

## V1〜V13

状態の意味: **実装済み** はこのリポジトリにコードがある。**自動テスト済み** は Linux の `cargo test` で確認した。**実機確認が必要** は Windows または Forgejo 15.0.11 で人がまだ見る必要がある。

| # | 実装 | 自動テスト | 実機 | この環境での結論 |
|---|---|---|---|---|
| V1 独自 ref `refs/vcc-git-sync/lock` の作成・更新・削除 | 実装済み | ローカル bare リポジトリで取得・心拍・解放・他者のロックは消さないことまで確認 | 必要 | Git 2.43 のローカル bare では独自 ref が動く。Forgejo 15.0.11 は未確認。代替（`refs/heads/vcc-git-sync/lock`）には切り替えていない |
| V2 `--force-with-lease`（空の期待値を含む） | 実装済み | 空の期待値での取得、別 OID の拒否、期待 OID での更新・削除、観測 OID が違う奪取の拒否を確認。同時に2プロセスが取得する競合は未実施 | 必要 | 同じ OID の再送は Git が「Everything up-to-date」で成功扱いにする。実装は毎回新しいコミットを作り、その後 `ls-remote` で OID が自分のコミットであることを確認する。Forgejo の receive-pack は未確認 |
| V3 `main` が無いリポジトリへ先にロックを置けるか | 実装済み | push を pre-push フックで失敗させると、ロック ref だけが残り `main` はできない。成功時は `main` を送ったあとロックを消す | 必要 | ローカル bare では、空のリポジトリにロックを先に作れる。既定ブランチの扱いは Forgejo 側が未確認 |
| V4 LFS の明示 push と fetch/checkout の分離 | 一部 | `git lfs ls-files` が空なら `git lfs push` を呼ばないことだけ（この環境には git-lfs がある）。実ファイルの送受信は無し | 必要 | `.gitattributes` に `filter=lfs` があり git-lfs が無いときは `main` を送らない。pre-push フックとの二重実行、トークンでの LFS 認証、`lfs fetch` と `lfs checkout` の分離は未実装・未検証 |
| V5 LFS 復元判定（`fsck`、ポインタ、サイズ、OID） | 実装済み | テキストだけのリポジトリは complete。実体がそろった LFS ファイル（1,001 件、うち 12,345 バイト）は complete。ポインタに戻すと complete にならない。同じ長さで中身が違うと OID 不一致。一覧だけでは complete にしない | 再確認 | 期待サイズは Git blob の `size` 行。`(20 KB)` は使わない。作業ツリーの SHA-256 をポインタの `oid sha256` と比べる。`git lfs fsck` はローカルストアの検査で、作業ツリーがポインタのままでも成功することがある。未完了の CLI は終了コード 1 |
| V6 トークン権限 | 一部 | URL に userinfo や `token=` があるリモートは拒否。トークンは引数にせず `--token-env` の環境変数から読み、`http.extraHeader` で渡す。出力からはトークン文字列を消す | 必要 | `write:repository` や API でリポジトリ一覧が取れるかは未確認。トークンを URL に埋め込まないことだけを自動テストした |
| V7 `vrc-get.db` の読み取り専用 | 実装済み（合成 DB） | テスト用 SQLite の SHA-256 とディレクトリ一覧が読み取り後も同じ。`-journal` / `-wal` / `-shm` を元ディレクトリに作らない。`PRAGMA journal_mode` を結果に含める | 必要 | ユーザー実機にはこの DB が無い、という報告どおり、無い場合は欠落として次の取得元へ進む。実ファイルの列・`SQLITE_BUSY`・ALCOM 起動中の読み取りは未確認 |
| V8 `vcc.liteDb` のコピー読み取り | 実装済み | `crates/core/tests/fixtures/vcc-projects.liteDb`（LiteDB 5、file version 8）から Path / UnityVersion / Type / LastModified を読む。本体と `-log` のハッシュは不変。空でない `-log` は警告 | 必要 | 実機の約 224KB の `vcc.liteDb` では未実行。ログに未反映の書き込みがあると、本体だけのコピーは古いか壊れて見える。その場合は失敗として扱い、`settings.json` へ落ちる。ALCOM を閉じた状態での再実行を推奨する |
| V9 Visible Meta Files の保存場所 | 未実装 | 無し | 必要 | `VersionControlSettings.asset` と `EditorSettings.asset` のどちらに入るかは、実プロジェクトのファイルを見て決める段階のまま |
| V10 `vrc-get resolve` と VPM 判定 | 実装済み（既定はマニフェストのみ） | `packages-lock.json` が `embedded` / `file:<name>` でも、`package.json` の name と version が `vpm-manifest.json` の locked と一致すれば中身を追跡しない。マニフェストに無いフォルダ、name/version の不一致、`package.json` が読めないものは追跡して警告。VPM だけの commit では `Packages` 配下の索引がマニフェスト 3 ファイルだけになる。`--track-packages-content` の次の commit で索引から外し、作業ツリーは残す。サンドボックス以外と Unity 起動中は resolve しない | 再確認 | `be27fee` は lock の `source` で分けていたため、実機のワールドのプロジェクトでは `com.vrchat.base` と `com.vrchat.worlds`（locked は 3.10.4）が追跡された。この版は locked の name/version で分ける。レジストリへ取りに行けるかは見ていない。`vrc-get` が PATH に無いときは警告する。実機の `vrc-get` は元プロジェクトに向けず、サンドボックスの `sync resolve` だけで見る。vrc-get が共有キャッシュを更新することはあり得る |
| V11 Unity 起動検知 | 一部 | `Temp/UnityLockfile` があるとき pull と commit を拒否し、作業ツリーのファイルを変えないことを確認 | 必要 | プロセスの `-projectPath` は見ていない。ロックファイルがシンボリックリンクのときは「開いている」とみなさない（`symlink_metadata` で通常ファイルだけを見る）。追記: プロセス検知は #16・#17 で実装し、macOS では 2026-12-01 に本物の Unity で確認（`docs/MAC-RESULTS.md`） |
| V12 別フォルダへの取り出し | 一部 | `git worktree add --detach` を、リポジトリと重ならない新しいフォルダに対して実行。中への取り出しは拒否。取り出し先は detached HEAD | 必要 | LFS の実体取り出しは付けていない。Windows での worktree は未実行 |
| V13 `main` のブランチ保護とバックアップ | 未実施 | 無し | 必要（人の判断） | サーバー設定は変えていない。force push を拒否する保護は、アプリの検査とは別に Forgejo 側へ入れる価値がある |

## Linux での自動テスト

`cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` をこの環境で実行した。失敗は無い。

`forgejo_lock_roundtrip_when_configured` は `VCC_GIT_SYNC_TEST_REMOTE` と `VCC_GIT_SYNC_TEST_TOKEN` が両方あるときだけロックの取得・心拍・解放を行う。未設定のときは stderr に `skip:` を出して成功扱いで戻る。この環境では未設定なので、Forgejo に対する成功ではない。設定して走らせるときは、中身を消してよい専用リポジトリを使う。既存のロックは奪取しない。テストは `main` を push しない。失敗しても、取れてしまったロックは drop 時に解放を試みる。

Windows の `\\?\`、`d://`、UNC は、OS ではなく文字列の単体テストで確認している。シンボリックリンクの拒否と、pre-push フックで `main` だけ失敗させたときのロック保持は `#[cfg(unix)]`。コピーしたフックを脇へ移すこと、古い `hooksPath` を外すこと、`file://` から `\\?\` を除くことは Linux のテストで確認している。Windows 上の `cargo test` は Actions の `windows-latest` に任せている。

## 実機（Windows）で再確認する手順

`D:\ALCOM\...` と `%LOCALAPPDATA%\VRChatCreatorCompanion` には書き込まない。Unity が開いている別のプロジェクトには触らない。コピー先は `C:\vcc-git-sync-sandbox\` のままにする。以前のコピーは `\\?\` のマークでも普通の `C:\...` で受け付ける。フックの直しは次の `sync --repo` で行う。新しくコピーし直すときは、先に古いコピーを別の名前へ移す。

PowerShell 5.1 では、先にコンソールを UTF-8 にする。成功メッセージは stdout に出る。

```powershell
chcp 65001 > $null
$utf8 = New-Object System.Text.UTF8Encoding $false
[Console]::InputEncoding = $utf8
[Console]::OutputEncoding = $utf8
$OutputEncoding = $utf8

cd C:\vcc-git-sync-work\repo
git pull
cargo test --workspace
cargo build --release
$exe = ".\target\release\vcc-git-sync.exe"

# 一覧。2回実行して、パスの順が同じこと。normalized が d:// ではなく d:/... であること。
# is_valid が空でなく、LiteDB 由来なら (folder) と出ること。
& $exe inspect-db --root "$env:LOCALAPPDATA\VRChatCreatorCompanion"
& $exe list-projects --root "$env:LOCALAPPDATA\VRChatCreatorCompanion"
```

見る点: 1行目が `取得元: vcc.liteDb`。`unchanged: true`。before / after の sha256 が同じ。日本語が文字化けしない。

`be27fee` の再確認で SDK をコミット済みの `C:\vcc-git-sync-sandbox\MyWorld-recheck2` を、作り直さずに使う。`D:\ALCOM` と Unity が開いている別のプロジェクトには触らない。`git ls-files "Packages/*"` は一階層しか見ないことがあり、配下の SDK ファイルが索引に残っていても空に見える。`git ls-files -- Packages` で数える。

```powershell
$copy = "C:\vcc-git-sync-sandbox\MyWorld-recheck2"

# vrc-get が PATH に無い警告は出てよい。
# com.vrchat.base と com.vrchat.worlds は class=vpm、ignored に入る。
# class=unresolved ではない。version は locked の 3.10.4。
& $exe sync --repo $copy packages

& $exe sync --repo $copy commit --message "m0: drop vpm package bodies"

# 追跡ファイル数。手作りの Packages フォルダが無ければ 3。
# PowerShell 5.1 では Lines が 0 になることがあるので、Count も見る。
$tracked = @(git -C $copy ls-files -- Packages)
$tracked | Measure-Object -Line
"count: $($tracked.Count)"
$tracked
$extra = @($tracked | Where-Object {
  $_ -ne "Packages/manifest.json" -and
  $_ -ne "Packages/packages-lock.json" -and
  $_ -ne "Packages/vpm-manifest.json"
})
"non-manifest: $($extra.Count)"
$extra
# non-manifest は 0。com.vrchat.base と com.vrchat.worlds のパスは出ない。
# 作業ツリーの package.json は残る。履歴の古いコミットには SDK が残る。
Test-Path (Join-Path $copy "Packages\com.vrchat.base\package.json")
Test-Path (Join-Path $copy "Packages\com.vrchat.worlds\package.json")
git -C $copy ls-files -- "Packages/com.vrchat.base" "Packages/com.vrchat.worlds"
```

そのコピーが無いときだけ、新しく作る。ロックと LFS は `be27fee` で合格しているので、この増分ではやり直さない。

```powershell
$src = "D:\ALCOM\MyWorld\MyWorld"
$copy = "C:\vcc-git-sync-sandbox\MyWorld-recheck3"
& $exe sandbox-copy --source $src --destination $copy
& $exe sync --repo $copy init
& $exe sync --repo $copy packages
& $exe sync --repo $copy commit --message "m0: sandbox snapshot"
$tracked = @(git -C $copy ls-files -- Packages)
"count: $($tracked.Count)"
$extra = @($tracked | Where-Object {
  $_ -ne "Packages/manifest.json" -and
  $_ -ne "Packages/packages-lock.json" -and
  $_ -ne "Packages/vpm-manifest.json"
})
"non-manifest: $($extra.Count)"
$extra
```

ロック、終了コード、LFS は `be27fee` で合格している。やり直すときだけ、次の変数を置く。`$remoteDir` が無い場合はこの塊を飛ばす。

```powershell
$copy = "C:\vcc-git-sync-sandbox\MyWorld-recheck2"
$remoteDir = "C:\vcc-git-sync-sandbox\remote-recheck2.git"
$bare = (Resolve-Path $remoteDir).Path.Replace('\','/')
$remote = "file:///$bare"
$install = "11111111-1111-1111-1111-111111111111"
```

`.git` ごとコピーしたサンドボックスでロックが通ること:

```powershell
git clone $remote C:\vcc-git-sync-sandbox\clone-recheck-src
& $exe sandbox-copy --source C:\vcc-git-sync-sandbox\clone-recheck-src --destination C:\vcc-git-sync-sandbox\clone-recheck
# core.hooksPath は空。フックは .git\hooks.vcc-git-sync-disabled へ移っている。
git -C C:\vcc-git-sync-sandbox\clone-recheck config --get core.hooksPath
& $exe sync --repo C:\vcc-git-sync-sandbox\clone-recheck lock acquire `
  --remote $remote --install-id 22222222-2222-2222-2222-222222222222 --host PC-B
# cannot spawn \\?\ ... pre-push が出ないこと。
```

分岐の終了コード、LFS、resolve:

```powershell
& $exe sync --repo C:\vcc-git-sync-sandbox\clone-recheck diverge --remote $remote
# 履歴が分岐していれば終了コード 1。ahead と behind は stdout に出る。
echo $LASTEXITCODE

& $exe sync --repo $copy lfs-status
echo $LASTEXITCODE
# 実体がそろっていれば complete: true、checked は git lfs ls-files の行数（前回のコピーでは 139）。
# 途中で切れたパス（Dependenc など）は出ない。未完了なら終了コード 1。

# ポインタのままの clone では complete: false と終了コード 1。
# & $exe sync --repo C:\vcc-git-sync-sandbox\clone-ptr lfs-status

# resolve はサンドボックスだけ。元の D:\ALCOM には向けない。
& $exe sync --repo $copy resolve
# vrc-get が無いときは「was not found」で、コピーの JSON はツール自身は変えない。
# 実行できたときは vpm-manifest.json と packages-lock.json の changed を残す。
```

以前の `C:\vcc-git-sync-sandbox\clone-b` をそのまま使う場合は、新しいバイナリで一度 `sync --repo C:\vcc-git-sync-sandbox\clone-b status` を実行すると `core.hooksPath` が外れる。パスに `\\?\` は付けない。

Forgejo を見るとき（専用の空リポジトリ。トークンは URL に入れない）:

```powershell
$env:VCC_GIT_SYNC_TEST_REMOTE = "https://git.example.invalid/user/vcc-git-sync-m0.git"
$env:VCC_GIT_SYNC_TEST_TOKEN = "<paste into the session, do not commit>"
cargo test -p vcc-git-sync --test m0_safety forgejo_lock_roundtrip_when_configured -- --nocapture

# 同じ確認を CLI で行う場合。main は送らない。
& $exe sync --repo $copy --token-env VCC_GIT_SYNC_TEST_TOKEN lock acquire `
  --remote $env:VCC_GIT_SYNC_TEST_REMOTE --install-id $install --host $env:COMPUTERNAME
# 表示された OID を $oid に入れる。heartbeat は新しい OID を出すので、release にはその新しい値を使う。
& $exe sync --repo $copy --token-env VCC_GIT_SYNC_TEST_TOKEN lock heartbeat `
  --remote $env:VCC_GIT_SYNC_TEST_REMOTE --expect $oid --install-id $install --host $env:COMPUTERNAME
# $oid = heartbeat が表示した OID
& $exe sync --repo $copy --token-env VCC_GIT_SYNC_TEST_TOKEN lock release `
  --remote $env:VCC_GIT_SYNC_TEST_REMOTE --expect $oid --install-id $install --host $env:COMPUTERNAME
Remove-Item Env:VCC_GIT_SYNC_TEST_TOKEN
```

画面にトークンが出ていないことを、失敗時のメッセージも含めて見る。

`init` が雛形と `git lfs install --local` を行う。2台目で Unity を開く確認は、空のフォルダへの clone に限る。元の `D:\ALCOM` は clone 先にしない。`git lfs checkout` のあと `sync lfs-status` が complete になり、終了コード 0 になるかを見る。ポインタのままなら終了コード 1。

## 設計とのずれ

意図して設計より狭く、または安全側に倒したもの。

- SQLite を元ファイルに対して `mode=ro` で開かない。一時コピーを `mode=ro` で開く。元に `-journal` を作らないため。
- `pull` は分岐を検出しても退避ブランチを自動では作らない。`conflict-save` を別に実行する。`main` は reset しない。
- リモート `main` が HEAD の fast-forward でないとき、その push のために取ったロックは解放する。相手の履歴をロックで塞がないため。同じ install id がすでに持っていたロックは、成功しても「履歴が違う」ときも消さない。通信失敗やフック失敗で push 自体が失敗したときは、設計どおりロックを残す。
- このツールが作るコミットの author は環境変数で `vcc-git-sync <vcc-git-sync@localhost>`。`git config` の user.name は変えない。
- サンドボックスコピーは `Library` に加えて `Temp` / `Logs` / `obj` も除外する。Unity のロックファイルや再生成できる生成物をコピーしないため。
- 起動検知はロックファイルのみ。`-projectPath` のプロセス走査は無い。
- 期限切れ（`heartbeat_at` から 30 分）は `stale_suspected` として見せるだけ。自動奪取はしない。奪取は `lock steal --observed <見た OID>` だけ。
- LFS の完了判定は、ポインタの `size` 行と作業ツリーの SHA-256 まで。`git lfs fsck` の対象は git-lfs の既定（ローカルストア）で、`--pointers` は付けていない。`(20 KB)` のような表示用のサイズは比較に使わない。
- Packages の既定は、合意した「マニフェストだけ同期し、中身は各 PC の `vrc-get resolve`」に合わせた。中身を追跡しない条件は、`Packages/<name>/package.json` の name と version が `vpm-manifest.json` の `locked` と一致すること。`packages-lock.json` の `embedded` / `file:` は ALCOM の通常の記録なので、追跡する理由にしない。マニフェストに無いフォルダ、`package.json` が読めないフォルダ、name または version が locked と違うフォルダは安全側で追跡する。中身を追跡するのは `commit --track-packages-content` だけ。`DESIGN.md` §2.1 の「確認できるまで追跡」とは、この合意で違う。
- Git の標準出力はパース用に全文を残す。4,000 バイトで切るのはエラーに載せる要約だけ。
- M1 以降のジャーナル、操作キュー、§8 の取り込み検査、GUI は作っていない。`sync resolve` は観察用で、書き換えを自動では戻さない。

実機の `vcc.liteDb` がこのリーダーで読めなかった場合の提案: リーダーを広げる前に、`inspect-db` の `failed` メッセージとファイルバージョンを残す。file version が 8 以外、またはログが空でないことが理由なら、その PC は設計の代替どおり `settings.json` の `userProjects`（取得元③）と手動追加で M0 の同期確認を続ける。SQLite の Backup API や ALCOM 同梱のリーダーを、このプロセスへ組み込む必要は今のところ無い。

## Windows の PC での検証の結論

対象は `C:\vcc-git-sync-sandbox\` のサンドボックスだけ。`D:\ALCOM` と ALCOM のデータには書いていない。Unity が開いていた別のプロジェクトには触れていない。

| 段階 | 版 | 結果 |
|---|---|---|
| 初回 | `ad2cee1` のあと、`849f886` の前 | パス照合（`\\?\`、`d://`）、コピーしたフック、雛形の未配置、`file://` の `\\?\`、ロックの再入と並びと `is_valid` と `diverge` の終了コード、コンソールの文字コード、LFS の復元判定に不具合があった |
| 再検証 | `849f886` | 上の項目は合格 |
| 再検証 | `be27fee` | テスト 39 件、LFS 判定、終了コード、lock OID、データ保護は合格。Packages だけ不合格。`MyWorld` の `com.vrchat.base` と `com.vrchat.worlds` が `class=unresolved` になり、3,770 ファイルがコミットされた。警告は出ていた |
| 最終 | `bd87fe2` | M0 の全項目が合格。`Packages` の追跡は `manifest.json`、`packages-lock.json`、`vpm-manifest.json` の 3 ファイルだけ。手作りパッケージは `class=local` で追跡。version を変えたパッケージは `class=modified` で追跡。LFS とデータ保護も合格 |

`be27fee` の Packages 不合格の要点: ALCOM / vrc-get は VPM パッケージを `Packages/` 直下に置く。Unity の `packages-lock.json` はそのため必ず `source: embedded` と `version: file:<name>` になる。`be27fee` はその形を「追跡する」に分類していた。`vpm-manifest.json` の `locked` には両方とも 3.10.4 があった。`bd87fe2` は、`package.json` の name と version が `locked` と一致するフォルダを VPM 管理として中身を追跡しない。`packages-lock.json` の `embedded` / `file:` は判定に使わない。マニフェストに無いフォルダ、`package.json` が読めないフォルダ、name または version が食い違うフォルダは追跡して警告する。既に追跡されていた VPM 管理パッケージは、次の commit で索引から外れる。作業ツリーのファイルは残る。

GitHub Actions の `bd87fe2`（`bd87fe257180de3c01de28b46c7724dd27727a32`）は success。push の run `41761022150` と pull request の run `41761027242` の両方で、`ubuntu-latest` と `windows-latest` の fmt、clippy、test が通った。

未検証のまま残すもの:

- Forgejo サーバー上の項目。独自 ref の作成・更新・削除、`--force-with-lease`、LFS のトークン認証、トークン権限。ローカルの bare リポジトリでは確認済みで、Forgejo 15.0.11 には向けていない。
- V13。`main` のブランチ保護とバックアップは、サーバー設定を変えていない。
- macOS。確認した実機は Windows の PC だけ。

## 本番のサーバーの Forgejo での確認（2026-11-08）

上の「未検証のまま残すもの」のうち、Forgejo サーバー上の項目を本番のサーバー（Tailscale 内の HTTPS、API の version は `15.0.11+gitea-1.22.0`）で確かめた。実行したのは Windows の PC で、CLI は `80ce0dd` の release ビルド。サーバーに加えた変更は、検証用の非公開リポジトリ `alice/sync-check` を API で空のまま作ったことだけ。既存のリポジトリ、ブランチ保護、サーバー設定には触れていない。

サンドボックスは `C:\vcc-git-sync-sandbox\server-check\` の A（`sandbox-copy` → `sync init` → `sync commit`）と B（`git clone` → `sandbox-mark`）。中身は `ProjectVersion.txt`、テキストと `.meta`、LFS に入る 300,008 バイトの PNG。install id は A が `1111…`、B が `2222…`。

| # | 結果 | 確認したこと |
|---|---|---|
| V1 | 合格 | `refs/vcc-git-sync/lock` の作成、心拍での更新、正しい期待値での削除。削除後の `ls-remote` は `HEAD` と `refs/heads/main` だけ |
| V2 | 合格 | A の保持中に B の `acquire` は何も書かずに拒否。古い `--observed` での `steal`、持ち主でない B の `release`、古い `--expect` での A の心拍も拒否。古い期待値を付けた `--force-with-lease` の削除を git から直接送ると、Forgejo が `stale info` で拒否してロックは残った。空いた状態で A と B を同時に `acquire` させた 4 回は、毎回ちょうど 1 台だけが取れた。負けた側は `[remote rejected] … (reference already exists)` で、サーバーのロックは毎回勝者の OID と一致した |
| V3 | 合格 | `main` の無い空のリポジトリに A のロックを先に置けた。その状態で API は `empty: true`、`default_branch: main` のまま。続く A の `sync push` で `main` ができ、`empty: false`、`default_branch: main`。push の前から A が持っていたロックは、設計どおり心拍で新しい OID になって残った |
| V4 | 合格 | A の push で LFS 実体が届いた（API の `media` が 300,008 バイト。Git 上は 131 バイトのポインタ）。`init` が置く LFS の pre-push フックと明示の `git lfs push` が両方動いても失敗しない。B は `GIT_LFS_SKIP_SMUDGE=1` で clone し、`lfs-status` はポインタ・サイズ・OID の不一致で終了コード 1。`sync pull` の steps は `fetch, lfs-fetch, lfs-checkout` で、その後の `lfs-status` は complete、SHA-256 は元ファイルと一致 |
| V6 | 合格 | GCM のブラウザ OAuth（Forgejo の共通 OAuth アプリ。GCM に残るのは refresh token だけ）で、clone・fetch・push・LFS・独自 ref・API のリポジトリ作成が通った。別に `write:repository` のトークンを作って GCM を外して試した。API の `/user`・`/user/repos`・`/repos/search`・ファイル取得・リポジトリの作成と削除は通り、`/notifications`・`/admin/users`・`/user/orgs` は `read:notification`・`read:admin`・`read:user` が無いとして 403 だった。Git は資格情報ヘルパーから `username=alice`・`password=<トークン>` で渡すと、エンジンの push（心拍 → LFS 送信 → `main`）と B の pull・LFS 復元まで通った。M1〜M4 に要る権限は `write:repository` だけで足りる |

気づいたこと:

- エンジンの git は `GCM_INTERACTIVE=Never` でも、git が渡す `wwwauth[]` があるので、refresh token から画面を出さずに認証できた。一方、`credentials.rs` の状態確認は `protocol`・`host`・`username` だけで `git credential fill` を呼ぶ。同じ条件で手で試すと「認証情報なし」になった。OAuth でサインインした PC では、同期は動くのにトークン画面が「未登録」と出る可能性が高い（画面での確認はまだ）。
- 同じ条件の `wwwauth[]` が無い `git credential fill` を `GCM_INTERACTIVE` なしで呼ぶと、GCM がサインイン画面を開いて待った。アプリから画面なしの確認以外で `fill` を呼ぶ箇所を作るときは注意する。
- 1 回の操作に 4〜30 秒かかり、初回 push（LFS 300KB を含む）は約 1 分だった。認証のたびに OAuth の更新が走ることが一因と考えているが、トークンとの比較はしていない。
- 同時取得で負けた側のメッセージは git の stderr そのまま（`reference already exists`）。「他の PC が先にロックを取った」と分かる文言にしたほうがよい。
  - 修正（2026-12-01）: 負けた側は「他の PC が先にロックを取りました。このPCは何も書き換えていません。相手: …」になり（git の行は `git:` のあとに残す）、エンジンは `locked` として止まる。以前はエンジンが `lock-ref-unsupported`（独自 ref を push できないサーバー）と誤って分類していた。
- Forgejo の LFS は、ヘッダで渡したトークン（`Authorization: Bearer` と `Authorization: token` のどちらも）を受け付けず、`You must have push access to verify locks` と `batch response: Unauthorized` で拒否する。Git の通常の通信は両方のヘッダで通る。Basic 認証（パスワードにトークン）なら LFS も通る。
- CLI の `--token-env` には二つの問題がある。(1) エンジン系のコマンド（`push`・`pull`・`status` など）では効かない。`open_engine` が `Engine::open(repo.path(), …)` でパスから開き直し、`with_http_token` の設定が落ちる。(2) 効く経路（`push --with-lock`）では `-c http.extraHeader=Authorization: Bearer <トークン>` として子プロセスの引数に入る。観測した git の子プロセス 57 個のうち 26 個のコマンドラインにトークンがそのまま見えた（DESIGN §3.1 違反）。しかも LFS は上の理由で失敗する。環境変数から読む資格情報ヘルパー（`!f() { test "$1" = get && echo username=… && echo "password=$VAR"; }; f`）にすれば、引数にトークンが出ず、LFS も通る。常駐アプリは GCM 経由なので、この問題は CLI の検証用経路だけにある。
  - 修正（ブランチ `codex/cli-token-helper`）: トークンは環境変数 `VCC_GIT_SYNC_GIT_TOKEN` で git に渡し、引数は `-c credential.helper=`（既存のヘルパーを外す）と、その変数名だけを参照するヘルパーの式にした。ユーザー名は固定の `vcc-git-sync`（Forgejo はトークンがあればユーザー名を見ない。`alice`・`vcc-git-sync`・`x` のどれでも `alice` として通った）。CLI は `Engine::open_repo` でトークン付きの `Repo` をそのまま渡す。本番のサーバーで GCM を外して再確認し、エンジンの push（commit → ロック取得 → LFS 送信 → `main` → 解放）と B の pull がトークンだけで通った。push 中に観測した git 関連の子プロセス 186 個、pull 中の 104 個のどれにもトークンは無かった。
- ブラウザでサインインした PC では、トークン画面の状態確認（`username=alice` 付きの `git credential fill`）が GCM に断られ「未登録」になっていた。GCM は、ユーザー名を付けない問い合わせにだけ OAuth の資格情報を返す。修正では、トークンが見つからないときにユーザー名なしでも問い合わせ、見つかれば `signed_in` として「ブラウザでサインイン済みです。トークンの登録は不要です」と出す。画面にサーバーの URL がまだ無いとき（トークンを一度も登録していないとき）は、同期がオンのプロジェクトの `origin`（https のもの）で確かめる。設定には書き込まない。Windows の PC の GCM で、同じ問い合わせ（`GCM_INTERACTIVE=never`）が画面を出さずに答えることを確認した。デスクトップアプリの画面での表示はまだ見ていない。
- システムと global の git 設定を無効にすると、clone しただけのクローン（ローカルに `git lfs install` が無い）では `lfs-checkout` が作業ツリーを書き換えず、エンジンは `lfs-incomplete` で止まった（I-6 どおり）。通常の設定に戻すと復元できた。M4 の clone では `git lfs install --local` を入れておくと、PC の設定に依存しない。
- 時間の比較: `ls-remote` 1 回は OAuth で約 3.4 秒、トークンで約 1.2 秒。

まだ残るもの: V13、macOS（macOS は `docs/MAC-RESULTS.md` で確認した）。検証用リポジトリ `alice/sync-check` は macOS の確認に使えるよう残してある（ロックは解放済み、`main` は `1dd42a7`）。V6 の確認で作った `alice/scope-check` は削除済み。
