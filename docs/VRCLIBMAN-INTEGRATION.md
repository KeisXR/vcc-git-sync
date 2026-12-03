# VRCLibMan への統合の調査

調べた日: 2026-12-02。VRCLibMan は公開リポジトリ `KeisXR/VRCLibMan` の `main`（`aeffe9d`、2026-11-30、アプリの版 0.9.4）を読んだだけで、何も書いていない。版はそれぞれの `Cargo.lock`・`package-lock.json` で確かめた。ここに書いた VRCLibMan の動きは、ソースを読んだ結果で、実機では動かしていない。

## 0. 統合の形（2026-12-03 に決定）

§3 の案 A（`crates/core` を git 依存で取り込む）のうえで、VRCLibMan の中での置き方を次のように決めた。§4 の 5〜7 と §5.2 は、この決定より前に書いたもので、いまは当てはまらない部分がある（下の「外したもの」）。

- **独立した 1 つの区画として入れる。** 呼び名は「プロジェクト同期」。VRCLibMan にはライブラリのデータを PC 間で移す機能がすでにあり、内部で sync と呼んでいるので、名前を分ける（新しいものは `project_sync`／`ProjectSync…`）。
- **既定では無効。** 設定のスイッチで有効にすると、サイドバーにタブが 1 つ増える。サーバーへの接続、同期するプロジェクトの一覧、状態、競合の解決、過去に戻す、同期の設定は、すべてそのタブの中に置く。
- **無効のあいだは何も動かさない。** `AppService` を作らず、監視も通信もしない。
- **既存の画面や機能には混ぜない。** VRCLibMan のプロジェクト一覧・プロジェクトの詳細・「Unity で開く」・エージェント関連には手を入れない。深い統合は、実装したものを使ってみてから決める。
- **設定の置き場所は今のまま**（§5.3 の `vcc-git-sync` フォルダ）。通知は VRCLibMan の方式に寄せる。

段階: (1) 依存を足してビルドを通し、有効化のスイッチを置く → (2) タブと、アドレス＋合言葉での登録 → (3) タブの中のプロジェクト一覧・同期の開始・サーバーからの受け取り・状態 → (4) 競合の解決・復旧・過去に戻す → (5) 有効なときだけ裏で自動同期を続ける（トレイ・閉じたときの動き）。(5) までは「窓を開いているあいだだけ同期する」。

組み込みで見つかった足りない口は、2026-12-03 に追加だけで足した（`SyncNotice::path`、止められる `spawn_off_retry_loop_until`、ワーカーを起こす `AppService::sync_now`、画面に返す文から「常駐アプリ」を外す。macOS で子にだけ PATH を足す `process::use_standard_tool_dirs`。確かめた状態でだけ過去に戻す `AppService::restore_apply_expecting`（`restore_view` が返した `RestorePlan::head` を渡す。確かめたあとにこの PC の履歴が進んでいたら何もせず、戻す前の同期でほかの PC の変更を受け取ったら戻さずに断る。理由は `RESTORE_HEAD_MOVED_TEXT`・`RESTORE_SERVER_MOVED_TEXT`）。`docs/DESIGN.md` §22 の「追記（2026-12-03）組み込み先のための口」）。

外したもの（使ってみてから決める）: 既存のプロジェクト画面に同期の状態を出すこと、「Unity で開く」を `AppService::launch_unity` に通すこと（§4 の 7）、単体アプリの退役と自動起動の登録の移行。

### 注意点: 既存の「Unity で開く」は同期を通らない

同期オンのプロジェクトを、VRCLibMan の既存の「Unity で開く」（や ALCOM／VCC、Unity Hub）から開くと、サーバーの最新を受け取る前に Unity が開く。同期してから開くのは、プロジェクト同期のタブの中の操作（`AppService::launch_unity`）だけである。

- これは単体アプリでも同じで、ALCOM から直接開けば起きる。統合で新しく増える問題ではない。
- エンジンは Unity が開いているあいだは同期を待ち、閉じたあとに送る・受け取る。別の PC の変更と重なっていれば、そのとき競合として出る（`docs/DESIGN.md` §10.1）。データが黙って失われることはないが、「開く前に最新にする」は保証されない。
- 利用者向けの説明（タブの中の文言や README）には、「最新を受け取ってから開くには、プロジェクト同期のタブから開く」と書く。
- 既存の「Unity で開く」を同期に通すかどうかは、深い統合を決めるときに改めて決める。

## 1. 版の対応表

「上げる前」はこのリポジトリの `a5f6db4`、「上げた後」はこの文書と同じ変更（ブランチ `chore/align-toolchain-with-vrclibman`）。

| 項目 | 上げる前 | 上げた後 | VRCLibMan |
|---|---|---|---|
| Rust（`rust-version`） | 1.83 | 1.90 | 指定なし |
| Rust（CI） | `stable` | `stable`（変更なし） | `stable` |
| `rust-toolchain.toml` | なし | なし | なし |
| edition | 2021 | 2021（変更なし） | 2024 |
| `tauri` | 2.11.6（`=`） | 2.12.7（`~2.12.5`） | 2.12.5（`"2"`） |
| `tauri-build` | 2.6.3 | 2.7.6（`~2.7.4`） | 2.7.4 |
| `tauri-runtime` / `tauri-runtime-wry` | 2.11.3 / 2.11.4 | 2.12.4 / 2.12.5 | 2.12.2 / 2.12.3 |
| `tauri-utils` | 2.9.3 | 2.10.4 | 2.10.2 |
| `wry` / `tao` | 0.55.1 / 0.35.3 | 0.57.4 / 0.37.3 | 0.57.0 / 0.37.1 |
| `tauri-plugin-notification` | 2.3.0 | 2.8.1（`~2.8.1`） | 2.8.1 |
| `notify-rust`（Windows） | 4.18.2 | 4.19.0 | 4.19.0（プラグイン経由） |
| `tauri-plugin-autostart` | 使っていない | 使っていない | 2.7.0 |
| `tauri-plugin-single-instance` | 使っていない | 使っていない | 2.5.4 |
| `tauri-plugin-deep-link` / `dialog` / `opener` / `updater` | 使っていない | 使っていない | 2.6.2 / 2.8.3 / 2.7.2 / 2.14.0 |
| `@tauri-apps/cli` | 2.11.5 | 2.12.6 | 2.12.4（`^2.12.4`） |
| `@tauri-apps/api` | 使っていない（`withGlobalTauri`） | 同じ | 2.12.4 |
| `rusqlite` | 0.31.0 | 0.40.2 | 0.40.2 |
| `tokio` | 1.53.3（`=`） | 1.53.3（固定は外した。上げてはいない） | 1.54.0 |
| `clap`（CLI だけ） | 4.5.23（`=`） | 4.6.10 | 使っていない |
| `uuid` | 1.11.0（`=`） | 1.29.3 | （推移的） |
| `zeroize` | 1.8.2（`=`） | 1.9.2 | （推移的） |
| `ureq` | 2.12.1（`=`） | 2.12.1（固定は外した。2.x の最新） | 使っていない（`reqwest` 0.13.5、native-tls） |
| `notify` | 6.1.1（`=`） | 6.1.1（`=`、据え置き） | 使っていない |

- Tauri の各クレートは `~` で VRCLibMan と同じマイナー版にとどめた。`^` のままだと、すでに出ている 2.13 系に上がる。VRCLibMan が 2.13 に上げたら、こちらも合わせる。
- `notify` を上げなかった理由: 7〜9 で Windows と macOS の監視の実装が変わる。同期オンのままフォルダを移動できること（T18、`docs/DESIGN.md` §22 の 2026-12-01 の追記）は、監視がフォルダをどう開くか（`FILE_SHARE_DELETE`）に依存する。実機で確かめてから上げる。
- `ureq` 3 は API が変わるので上げていない。統合のときに `reqwest` へ寄せるかは §5 で触れる。
- `rusqlite` は、Rust の版の制約で固定していたものではないが、同梱の SQLite を `links = "sqlite3"` で持つので、1つの実行ファイルに 2 つの版を入れられない。統合の前提なので VRCLibMan と同じ 0.40.2 に上げた。使い方（ALCOM のデータベースを `mode=ro` で読む）は変えていない。
- Rust を 1.90 にした結果、clippy の `manual_is_multiple_of` が `crates/core/src/litedb.rs` の 1 か所で出た。同じ意味の `is_multiple_of` に書き換えた（`PAGE_SIZE` は 0 でない定数）。

## 2. VRCLibMan の構成（統合に関係する部分だけ）

- **全体**: `src-tauri/`（Rust、クレート名 `tauri-app`、ライブラリ名 `tauri_app_lib`、`staticlib`/`cdylib`/`rlib`）と、`src/`（React 19 + TypeScript、Vite 8）。`tauri.conf.json` の `frontendDist` は `../dist`、`beforeBuildCommand` は `npm run build`（`tsc && vite build`）。`withGlobalTauri` は使っていない。CSP は `script-src 'self'` などで厳しい。
- **Tauri の機能**: `tauri` の feature は `protocol-asset`・`unstable`・`tray-icon`。プラグインは `single-instance`（`deep-link` 付き）、`autostart`、`deep-link`（`vrclibman://`）、`dialog`、`notification`、`opener`、`updater`。
- **コマンド**: `lib.rs` の `tauri::generate_handler!` に `commands::*` を並べる。`build.rs` は `tauri_build::build()` だけ（アプリのマニフェストでコマンドを宣言していない）。capability は `core:default`・`opener:default`・`dialog:default` などで、コマンドごとの `allow-*` は使っていない。
- **常駐（`presence.rs`、Linux は `presence_linux.rs`）**: 設定の「バックグラウンドで動かす」がオンのときだけトレイを出す。メニューは「開く」「終了」だけ。オフのときはウィンドウを閉じるとプロセスも終わる。オンのときはウィンドウ（WebView）を破棄してプロセスを残す。Linux はトレイを自前で作る（ayatana）。
- **自動起動**: `tauri-plugin-autostart` に引数 `--vrclibman-autostart` を付けて登録する。バックグラウンドがオンで、かつ「ログイン時に起動」がオンのときだけ有効にする。ログインで起動したときだけウィンドウを開かない。
- **シングルインスタンス**: `tauri-plugin-single-instance`。2つ目の起動は最初のプロセスのウィンドウを出すだけ。
- **通知**: プラグインのほか、Windows は `windows` クレートで直接トーストを出す（`arrival_notice.rs`）。インストール済み（スタートメニューのショートカットがある）ときだけ、`identifier`（`app.vrclibman.desktop`）を AUMID に使う。
- **データの置き場所**: Tauri の `app_data_dir`（`library.sqlite`、サムネイルなど）。
- **Unity プロジェクト一覧**: `unity_projects.rs`。ALCOM / VCC の `settings.json` の `userProjects` と、手で足したフォルダを毎回読む。プロジェクトを開くときは、プロジェクトと同じ版の Unity だけを使う。
- **HTTP**: `reqwest`（native-tls）。ローカルの受信口に `tiny_http`。
- **ライセンス**: MPL-2.0（`LICENSE`、`Cargo.toml` の `license`、`package.json` の `license`、バンドルの `license`）。第三者の告知は `THIRD_PARTY_NOTICES.md`。
- **CI**: Windows・macOS・Ubuntu 22.04（x64・arm）で `stable` の Rust。Node は `lts/*`。リリースは `tauri-action`、更新は `updater`。

## 3. 統合の形の案

### 案 A: `crates/core` を VRCLibMan の依存として取り込み、Tauri コマンドとして公開する（1 プロセス）

VRCLibMan の `src-tauri/Cargo.toml` に `vcc-git-sync = { git = "https://github.com/KeisXR/vcc-git-sync", rev = "…" }`（またはタグ）を足し、いまの `apps/desktop/src/main.rs` がしていること（`AppService` を作って `manage` し、コマンドから `spawn_blocking` で呼ぶ）を VRCLibMan 側の `commands` に移す。画面は React で作る。

- 良い点: プロセスが 1 つで、トレイ・自動起動・更新・シングルインスタンスが 1 組になる。`crates/core` は Tauri に依存しない純粋なクレートで、`AppService` がすでに画面向けの窓口になっているので、取り込む面が狭い。版はこの変更でそろった。ライセンスが同じ。
- 前提・悪い点: 公開リポジトリから git 依存で参照できる必要があるが、2026-12-02 に公開リポジトリ `KeisXR/vcc-git-sync` を出したので前提は満たした。更新のたびに VRCLibMan 側で `rev` を上げる手間は残る。

### 案 B: `crates/core` を VRCLibMan のリポジトリに移し、workspace のメンバーにする（1 プロセス、1 リポジトリ）

案 A と同じ形で、ソースも VRCLibMan に移す（`git subtree` などで履歴ごと）。

- 良い点: 依存の版と CI が 1 か所になる。
- 悪い点: 同期エンジンのテスト（Windows で約 4 分半〜、git と git-lfs が要る）が VRCLibMan の CI に入る。このリポジトリの CI の分け方（Windows の 4 グループ）も移す必要がある。M4〜M5 の作業が続いている間は、2 つのリポジトリで変更がぶつかる。

### 案 C: 別プロセスのまま、VRCLibMan から呼ぶ（2 プロセス）

`vcc-git-sync-desktop` を常駐させたまま、VRCLibMan からは CLI（`vcc-git-sync … --json` 相当）を呼ぶか、ローカルの IPC で問い合わせる。

- 良い点: 今のコードをほぼそのまま使える。
- 悪い点: トレイが 2 つ、自動起動が 2 つ、更新の仕組みが別々に残る。「統合」の利点（1 つのアプリで済む）がほとんど得られない。いまの常駐アプリには外から問い合わせる口が無く、新しく作る必要がある。

### 推奨: 案 A

`crates/core` は最初から「GUI なしでテストできる純粋なクレート」として作ってあり（`docs/DESIGN.md` §14）、画面の層は `apps/desktop/src/main.rs` の約 1,400 行と静的な画面だけ。案 A なら、このリポジトリでエンジンの開発とテストを続けたまま、VRCLibMan は決まった `rev` を取り込むだけで済む。案 B は、エンジンの変更が落ち着いてから（M5 のあと）案 A から移ればよい。案 C は統合の目的に合わない。

案 A の前提だったこのリポジトリの公開は、2026-12-02 に `https://github.com/KeisXR/vcc-git-sync` で済んだ。

## 4. 推奨案で VRCLibMan 側に要る作業

1. `src-tauri/Cargo.toml` に `vcc-git-sync` を足す。`rusqlite` 0.40 系・`tauri` 2.12 系は一致済み。
2. 起動の最初（スレッドを作る前）に `vcc_git_sync::process::add_standard_tool_dirs()` と `vcc_git_sync::process::hide_child_consoles()` を呼ぶ（Finder や LaunchAgent から起動すると PATH に git-lfs が無い。Windows では git の子プロセスの黒い窓を出さない）。（2026-12-03 追記: 組み込み先は同期を起動後に有効にするので、`add_standard_tool_dirs()`（プロセス全体の `set_var`）ではなく、有効にするときに `vcc_git_sync::process::use_standard_tool_dirs()` を呼ぶ。エンジンが起動する子にだけ PATH を足し、プロセスの環境は変えない）
3. `setup` で `AppService::new(registry_options(None, None), current_exe)` を作り、通知のフック（`with_notice_hook`）を付けて `manage` し、`start()` を呼ぶ。同期オフの再試行（`spawn_off_retry_loop`）も今の `main.rs` と同じく始める。
4. §5.1 のコマンドを VRCLibMan の `commands` に移す（重い処理は `spawn_blocking`）。VRCLibMan は `generate_handler!` と `core:default` の capability なので、こちらの `build.rs` の `AppManifest` と `allow-*` は持ち込まない。
5. 画面を React で作る。いまの `apps/desktop/ui/app.js` は `window.__TAURI__` を使う素の JS なので、`@tauri-apps/api` の `invoke` と `listen`（イベント `sync-notice`・`registry-error` など）に書き換える。`app.test.cjs` の回帰テストも移す。
6. トレイ・閉じたとき・自動起動・通知を 1 つにまとめる（§5.2）。
7. VRCLibMan の「Unity で開く」を、同期オンのプロジェクトでは `AppService::launch_unity`（同期してから起動）に通す。同期オンのプロジェクトを同期せずに開くと、設計の不変条件（§10.1、C-01）を破る。
8. `THIRD_PARTY_NOTICES.md` に、`vcc-git-sync` が持ち込む依存（`ureq`・`rustls`・`webpki-roots`・`notify`・`fd-lock`・`sha2` など）を足す。
9. CI に git-lfs を入れる（`crates/core` のテストを VRCLibMan 側でも回す場合）。

## 5. このリポジトリ側で先に整えておくこと

### 5.1 画面が使っている `crates/core` の公開 API

`apps/desktop/src/main.rs` の Tauri コマンドと、呼んでいる `crates/core` の関数（2026-12-02 の `main` 時点。別の担当が同時に変更しているので、統合の直前に取り直す）。

| コマンド | 呼んでいるもの |
|---|---|
| `project_list` | `registry::list_registry`（`AppService::registry_lock` の下で） |
| `project_enable` / `project_disable` / `project_add` / `project_remove` | `registry::set_enabled`・`add_manual`・`remove_config`、`AppService::statuses`・`notices`・`tray`・`refresh` |
| `sync_status` | `AppService::statuses`・`notices`・`tray` |
| `notices_dismiss` | `AppService::dismiss` |
| `conflict_view` / `conflict_apply` | `AppService::conflict_view`・`conflict_apply` |
| `unity_launch` | `AppService::launch_unity` |
| `recover_view` / `recover_apply` | `AppService::recover_view`・`recover_open` |
| `token_state` / `token_register` / `token_forget` | `AppService::token_state`・`token_register`・`token_forget` |
| `autostart_get` / `autostart_set` | `AppService::autostart`（`autostart::Autostart`） |
| `settings_get` / `settings_set` | `AppService::settings`・`save_settings` |
| `server_set` / `server_projects` / `server_clone` | `AppService::set_server`・`server_projects`・`clone_server` |
| `onboard_plan` / `onboard_run` / `onboard_copy` / `onboard_abandon` | `AppService::onboard_plan`・`onboard_run`・`onboard_copy`・`onboard_abandon` |
| `folder_open` | `registry::list_registry`（開くのは OS のコマンド） |
| `project_switch_off` / `project_switch_on` | `AppService::switch_off`・`switch_on` |
| `project_relocate` | `AppService::relocate_project`・`switch_off`・`switch_on`、`registry::set_enabled` |

ほかに、起動時とトレイで `AppService::new`・`with_notice_hook`・`start`・`inner`・`tray`、`service::spawn_off_retry_loop`・`tray_menu_line`・`notice_title`、`registry::registry_options`・`tray_summary`、`autostart::BACKGROUND_FLAG`、`failure_text::without_detail`、`process::command`・`use_standard_tool_dirs`・`hide_child_consoles` を使う（単体アプリは `add_standard_tool_dirs`）。返す型は `RegistryReport`・`MutationReport`・`ProjectStatus`・`SyncNotice`・`StoredNotice`・`ConflictView`・`EngineReport`・`OnboardReport`・`PlanView`・`RecoverView`・`ServerView`・`CloneOutcome`・`LaunchOutcome`・`SwitchOffReport`・`SwitchOnReport`・`TokenState`・`AutoSettings`。

先に整えるとよいこと:
- 上の関数と型を「画面向けの API」として `service` にまとめ、それ以外を `pub(crate)` にできるか調べる（いまは `lib.rs` が 28 のモジュールをすべて `pub` にしている）。取り込む側が使ってよい面が分かり、`rev` を上げるときの破壊的変更が見える。
- `main.rs` にあるトレイの文言・状態の組み立て（`tray_menu_line` を使う部分など）のうち、Tauri に依存しないものを `crates/core` に寄せる。VRCLibMan で作り直す量が減る。

### 5.2 トレイ・常駐・通知・自動起動でぶつかる点

| 点 | このリポジトリ | VRCLibMan | 統合で決めること |
|---|---|---|---|
| トレイ | いつも出す。ID `main`。メニューはプロジェクトごとの状態と操作、ツールチップは今の状態 | バックグラウンドがオンのときだけ。ID `vrclibman`。「開く」「終了」だけ | 1 つのトレイにまとめる。同期オンが 1 件以上あるときはバックグラウンドの設定にかかわらず出す必要がある |
| 閉じたとき | いつも隠すだけ（同期を続けるため） | バックグラウンドがオフなら終了、オンなら WebView を破棄 | 同期オンが 1 件以上あるときに閉じて終了すると、自動同期が止まる。終了の前に確かめるか、同期オンがあればバックグラウンドを強制する |
| 自動起動 | `crates/core` の `autostart`。Windows は `Run` の `vcc-git-sync`、macOS は `~/Library/LaunchAgents/net.vcc-git-sync.app.plist`、Linux は `~/.config/autostart/vcc-git-sync.desktop`。引数 `--background` | `tauri-plugin-autostart`、引数 `--vrclibman-autostart` | VRCLibMan の仕組みに一本化し、古い `vcc-git-sync` の登録を消す移行を入れる（両方残るとログインで 2 回起動する） |
| シングルインスタンス | 無い（エンジンの排他ロックはプロジェクトごと） | `tauri-plugin-single-instance` | VRCLibMan のものを使う。統合前に両方を動かしたとき、2 つのプロセスが同じプロジェクトの自動同期を動かさないかは未確認（エンジンの排他ロックで直列にはなる） |
| 通知（Windows） | 起動時に `SetCurrentProcessExplicitAppUserModelID` と `HKCU\Software\Classes\AppUserModelId\<identifier>` の登録。`notify-rust` で明示の ID | インストール済みのときだけ `identifier` で `windows` クレートのトースト | どちらかに寄せる。プロセスの AUMID を設定すると、インストーラが作るショートカットとの対応やタスクバーのまとまりが変わる恐れがある（未確認） |
| 通知（macOS） | `.app` から起動したときだけ出る | 同じプラグイン | 差は無い見込み（未確認） |
| `identifier` | `app.vcc-git-sync.desktop` | `app.vrclibman.desktop` | VRCLibMan のものになる。このリポジトリのデータは `identifier` を使っていない（下）ので、移行は自動起動と通知の登録だけ |

### 5.3 設定ファイルと資格情報の置き場所

- 設定: `%LOCALAPPDATA%\vcc-git-sync\config.toml`（Windows）、`$XDG_CONFIG_HOME/vcc-git-sync/config.toml` または `~/.config/vcc-git-sync/config.toml`（それ以外）。同じフォルダの `settings.json` にアプリの設定（Unity の場所など）。`VCC_GIT_SYNC_CONFIG` で変えられる。Tauri の `app_data_dir` は使っていないので、VRCLibMan に取り込んでも場所は変わらない。統合後もこの場所を使い続けるか、VRCLibMan の `app_data_dir` に移すかは決める点（移すなら移行が要る）。
- プロジェクトごとの状態: 各プロジェクトの `.git/vcc-git-sync/`（`state.json`・`journal.json`・`engine.lock`）。統合で変わらない。
- 資格情報: Forgejo のトークンは `git credential approve`／`fill`／`reject` で git の資格情報ヘルパー（Windows は Git Credential Manager、macOS は osxkeychain など）に置く。アプリ自身はファイルに書かない。VRCLibMan は `keyring` を、退役した機能の鍵を消すためだけに使っている。ぶつかる点は無い。
- ALCOM の一覧: このリポジトリは ALCOM の `vrc-get.db` を読み取り専用で読み、ほかに `vcc.liteDb`・`settings.json` も扱う（`catalog.rs`）。VRCLibMan は ALCOM / VCC の `settings.json` の `userProjects` を読む（`unity_projects.rs`）。主に読む元が違うので、同じプロジェクトが別の名前・別の並びで出る恐れがある。統合の最初は両方を残し、表示を寄せるのは後でよい。

### 5.4 ライセンス

両方とも MPL-2.0。ファイル単位のコピーレフトで、同じライセンスどうしなので組み合わせて問題は無い。取り込むファイルの先頭の MPL の告知はそのまま残す。`vcc-git-sync` が持ち込む依存のライセンス（`notify` 6.1.1 は CC0-1.0、`ureq`・`rustls` などは MIT/Apache-2.0 系）は VRCLibMan の `THIRD_PARTY_NOTICES.md` に足す。依存全体のライセンスの照合（`cargo about` などでの機械的な確認）はしていない（未確認）。

### 5.5 その他

- HTTP クライアントが 2 つになる（こちらは `ureq` + `rustls`、VRCLibMan は `reqwest` + native-tls）。動きはするが、実行ファイルが大きくなる。`reqwest` に寄せるのは統合のあとでよい。
- edition はこちら 2021、VRCLibMan 2024。クレートごとに違ってよいので、統合の妨げにはならない。
- `tauri` の feature はこちら `wry`・`compression`・`custom-protocol`・`tray-icon`、VRCLibMan は `protocol-asset`・`unstable`・`tray-icon`。取り込むのは `crates/core`（Tauri に依存しない）だけなので、feature はぶつからない。

## 6. 未確認のこと

- VRCLibMan と `crates/core` を実際に 1 つのクレートとして組んでいない（依存の解決とビルドが通るかは、版の一致からの見込み）。
- Windows で、プロセスの AUMID の設定と VRCLibMan のインストーラのショートカットの関係。
- 2 つの常駐アプリを同時に動かしたときの動き（統合までの移行期間）。
- VRCLibMan の Linux のトレイ（ayatana の自前実装）に、こちらのトレイのメニュー（プロジェクトごとの状態）を載せられるか。
- 依存全体のライセンスの機械的な照合。
- `notify` 7 以降で、Windows の監視中のフォルダを移動できるか（上げなかった理由の確認）。

## 7. 決めてほしいこと

1. 統合の形（推奨は案 A。公開の前提は 2026-12-02 に満たした）。
2. 統合後の設定の置き場所（今の `vcc-git-sync` フォルダのままにするか、VRCLibMan の `app_data_dir` に移すか）。
3. 同期オンのプロジェクトがあるときの「閉じる」の動き（バックグラウンドを強制するか、確かめてから終了するか）。
4. Windows の通知の出し方をどちらに寄せるか。
