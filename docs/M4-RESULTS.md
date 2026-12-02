# M4 の確認結果と実機での確認手順

M4 は、一覧のスイッチからプロジェクトを取り込む段（DESIGN §10A.4、§15.2）。PR は コア → IPC → UI の順。判断は `docs/DESIGN.md` §22 の「追記（2026-12-01）M4 の範囲」に書いた。

ユーザー決定（2026-12-01）:

- ALCOM の実フォルダは「コピーを作って取り込む」。元のフォルダには書かない。
- サーバーに同名のリポジトリがあれば、設計どおり3択（別の名前で登録／サーバー側を別フォルダに clone／やめる）。
- 取り込みは確認1回で最後まで（検査 → 確認画面 → 「初回送信」で init・雛形・作成・初回送信）。
- clone 先は設定の既定フォルダ＋確認画面で変更できる。

## コア（この PR）

### 自動テスト（`crates/core/tests/m4_onboard.rs`）

すべて一時フォルダの中だけで行う。サーバーは、リポジトリを bare リポジトリとして持つ偽の Forgejo（`ServerApi` の実装）。実プロジェクト、ALCOM のデータベース、本番のサーバーには触れない。

| テスト | 確認すること |
|---|---|
| `plan_is_read_only_and_counts_what_the_first_push_sends` | 確認画面を作る前後でプロジェクトのファイル（`.git` の有無を含む）が1バイトも変わらない。送るファイル数、LFS の件数とバイト数、無視される `Library/`（Unity が作り直すもの）、Unity のバージョン |
| `intake_stops_on_8_1_problems_and_changes_nothing` | Force Text がオフ、`.meta` の無いファイル、`.meta` の無いフォルダで止まる。取り込みを実行しても `blocked` で、`.git` もサーバーのリポジトリもできない（§15.2「§8.1 で止めるべき問題を含むテスト用プロジェクトで、取り込みが止まる」） |
| `offline_server_is_reported_without_changes` | サーバーに届かないときも §8.1 の結果は出し、取り込みは何も書かずに止まる |
| `import_then_clone_round_trip_and_registry` | A の手順が `init → marker → create → commit → push → release` の順。サーバーの `main` がローカルと一致、ロックは残らない、LFS 実体が届く、`Library` は送らない。取り込み後にスイッチをオンにでき、エンジンの状態は ahead/behind 0・ロック無し。一覧②は、このPCでは「ここにある」、相手 PC では「サーバーにあります」。相手 PC で clone → LFS 復元 → ALCOM 登録の案内 → オン。`project_id` だけでも対応付く |
| `t16_same_name_offers_choices_and_overwrites_nothing`（T16） | 他のプロジェクトが同じ名前で登録済み。確認画面で同名と代わりの名前 `avatar-2` を出す。同じ名前（大文字でも）で実行すると `name-taken` で、ローカルのファイルもサーバーの `main` も変わらない。「別フォルダに clone」でも元のフォルダは変わらない。「別の名前」で登録しても既存の `avatar` は変わらない |
| `t17_clone_only_into_empty_folders_and_waits_for_lfs`（T17） | 中身のあるフォルダと Unity プロジェクトの中は拒否し、中身は変えない。サーバーの LFS 実体が無いと `restore-incomplete`（同期完了と出さない、ファイルはポインタのまま）。実体があれば完了し、ALCOM 登録の案内が出る。clone の中に `git lfs install --local` が入っている |
| `t20_first_push_fails_at_each_stage_and_retry_completes`（T20） | LFS 送信の失敗: ロックはサーバーにあり `main` は無い（ロック → LFS の順、LFS より先に `main` を送らない）。`main` の拒否: LFS 実体は届いていて `main` は無い（LFS → `main` の順）。ロック解放の拒否: `main` は届きロックが残るので「途中」。再試行: commit も作成も増えず（commit 1件、作成1回）、ロックは無くなり、作業ツリーはきれい |
| `t20_a_different_main_on_the_server_is_not_overwritten`（T20） | 作成後に別の内容の `main` が入ったリポジトリには送らずに止まり、サーバーの `main` は変わらず、取り込みで取ったロックは解放される |
| `t23_partial_import_resumes_without_duplicates_and_stop_keeps_everything`（T23） | `git init` の後・`project.json` の後・作成の後で止めると「途中」になり、残ったもの（`.git`、`.gitignore`、`project.json`、サーバーのリポジトリ）が出る。一覧の行は「取り込み途中」で、`repo_ready` にならない。「やめる」はファイルもリポジトリも消さない。再開で `init-skipped`・`marker-skipped`・`create-skipped` になり、作成は1回、`project_id` は最初のまま、`.gitignore` の管理ブロックも `.gitattributes` の行も1つだけ |
| `t10_handmade_package_reaches_the_clone_through_the_import`（T10） | 確認画面に手制作パッケージの警告と、VPM で復元するパッケージが「無視」として出る。取り込みで手制作だけがサーバーに入り、clone 先に届く。VPM のものは送らない（vrc-get が無いので clone 側は「同期完了」にならない） |
| `copy_then_import_leaves_the_original_untouched` | 実フォルダの確認画面は書き込みなし。実フォルダそのものの取り込みは安全のため拒否。コピーを取り込んでも元のフォルダは変わらない |
| `server_list_skips_repositories_that_are_not_for_sync` | 空のリポジトリと `project.json` の無いリポジトリは一覧②に出さない。同じ名前のフォルダがあっても、`origin` も `project_id` も違えば「このPCにある」にしない |

ほかに、`forgejo` の単体テストで、ローカルの小さな HTTP サーバーに対して次を確かめた: 認証は Basic で毎回付く、URL（リクエスト行）にトークンが出ない、作成の本文が非公開・`auto_init` なし・`main`、409 は「同名」、3xx は追わない、`write:repository` だけのトークンでは `/user` の 403 を資格情報のユーザー名で補い、作成できないと分かる、エラー文にトークンが出ない、届かないサーバーは「オフライン」。`m3b_credentials` に `fill`（資格情報ストアから API 用に取り出す。ユーザー名あり・無しの両方）を足した。

### Docker の Forgejo 15.0.11 で確かめたこと

`crates/core/tests/m4_forgejo.rs` は、環境変数で Forgejo を指したときだけ動く（未設定なら `skip:` を出して成功扱い。CI では動かない）。この Mac（Docker 29.9.2）で `codeberg.org/forgejo/forgejo:15.0.11` を `127.0.0.1` だけに公開して実行し、合格した。

```sh
docker run -d --name vcc-git-sync-m4-forgejo -p 127.0.0.1:38300:3000 \
  -e FORGEJO__database__DB_TYPE=sqlite3 -e FORGEJO__security__INSTALL_LOCK=true \
  -e FORGEJO__server__ROOT_URL=http://127.0.0.1:38300/ -e FORGEJO__server__LFS_START_SERVER=true \
  -e FORGEJO__service__REQUIRE_SIGNIN_VIEW=true codeberg.org/forgejo/forgejo:15.0.11
docker exec -u git vcc-git-sync-m4-forgejo forgejo admin user create --username alice --password <任意> --email alice@example.invalid --must-change-password=false
docker exec -u git vcc-git-sync-m4-forgejo forgejo admin user generate-access-token --username alice --token-name m4 --scopes write:repository,write:user --raw   # → VCC_GIT_SYNC_M4_FORGEJO_TOKEN
docker exec -u git vcc-git-sync-m4-forgejo forgejo admin user generate-access-token --username alice --token-name m4r --scopes write:repository --raw            # → VCC_GIT_SYNC_M4_FORGEJO_REPO_TOKEN
VCC_GIT_SYNC_M4_FORGEJO_URL=http://127.0.0.1:38300/ VCC_GIT_SYNC_M4_FORGEJO_TOKEN=… VCC_GIT_SYNC_M4_FORGEJO_REPO_TOKEN=… \
  cargo test -p vcc-git-sync --test m4_forgejo
```

Git には、環境変数を読む資格情報ヘルパーを一時的なグローバル設定（`GIT_CONFIG_GLOBAL`、`GIT_CONFIG_NOSYSTEM=1`）で渡す。トークンはコマンドラインに出ない。グローバル設定に LFS のフィルタが無い状態なので、取り込みと clone がそれぞれ `git lfs install --local` を入れていることも同時に確かめている。

| 確認 | 結果 |
|---|---|
| `write:repository` だけのトークン | `/repos/search`・`/repos/{owner}/{name}`（大文字小文字を区別しない）・raw は 200。`GET /user`・`GET /user/repos` は `read:user`、`POST /user/repos` は `write:user` が無いとして 403。確認画面は「write:user を足して」と出して止まり、`.git` もリポジトリもできない。一覧②は動く |
| `write:repository` + `write:user` | 取り込み（非公開・既定ブランチ `main`）、HTTP 越しの初回送信（ロック → LFS → `main` → 解放、ロックは残らない）、同名（大文字）を `name_taken` と判定、一覧②、clone と LFS の復元（バイト一致） |
| push 直後 | Forgejo は push の後処理を裏で行うので、`empty` は少しの間 `true` のまま、raw も 404 になる。一覧②に出るまで数秒かかることがある |

**本番のサーバーで確かめたこと（2026-12-01、この Mac から）**: 同じ `m4_forgejo` を本番のサーバー（Tailscale 内の HTTPS）に向けて実行し、合格した（約10秒）。ユーザーから受け取ったトークンは `GET /user` が 200（`read:user` 以上がある）。非公開リポジトリ `alice/m4-e2e-3ef958c3`（既定ブランチ `main`）を作り、取り込み（ロック → LFS → `main` → 解放、ロックは残らない）、同名（大文字）の判定、一覧②、clone と LFS の復元（バイト一致）まで通った。トークンは環境変数でテストにだけ渡し、使ったあと一時ファイルを消した。`write:repository` だけのトークンでの確認は、本番のサーバーではしていない。リポジトリ `alice/m4-e2e-3ef958c3` は 2026-12-01 にユーザーが削除した。

**M0 との食い違い**: M0 の記録（本番のサーバー）では `write:repository` だけで `/user`・`/user/repos`・作成が通ったとある。同じ 15.0.11 の素の Docker では通らなかった。本番のサーバーで、使うトークンの権限を確かめる必要がある（ブラウザのサインイン＝GCM の OAuth なら制限は無い）。

### 自動チェック

- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test --workspace`（この Mac で全件合格）

## IPC

Tauri のコマンドは `service::AppService` への転送だけ（M3b と同じ）。ディスク・Git・ネットワークを使うものは UI スレッドの外（`spawn_blocking`）で動かし、取り込み・clone・コピーはサービス側で1つずつに限る（重なったらすぐ `Busy`）。`config.toml` の読み書きは `AppService::registry_lock` で1つずつにし、オン／オフ・手動追加・トレイのメニューも同じロックを使う。このロックは設定を書く一瞬だけ取り、コピー・送信・clone の間は持たない（#24 のレビュー。長い取り込みの間も一覧の操作は止まらない）。取り込みには Unity のプロセス検知（V11）も渡す。

| コマンド | サービス | 内容 |
|---|---|---|
| `onboard_plan` | `onboard_plan` | 確認画面。書き込みなし。行の `onboard`（`onboard`／`copy`／`retry`）、サーバーの URL、コピー先や clone 先の候補（clone 先の既定フォルダ／<リポジトリ名>）を返す |
| `onboard_run` | `onboard_run` | サンドボックスの取り込み（途中からの再開も同じ）。完了したら同期オンを記録し、同期を始める |
| `onboard_copy` | `onboard_copy` | 「コピーを作って取り込む」。先に元のフォルダで確認画面と同じ検査をし、止まるならコピーも作らない。コピーを手動追加として一覧に入れてから取り込む |
| `onboard_abandon` | `onboard_abandon` | 「取り込みをやめる」。何も消さない |
| `server_projects` | `server_projects` | 一覧②と、clone 先の既定フォルダ |
| `server_clone` | `clone_server` | 一覧②の1件を clone。対象の1件だけをサーバーに確かめ、無い・同期用ではない（`project.json` が無い）・すでにこのPCにある、をそれぞれの理由で断る。復元（LFS・VPM）まで終わったときだけ同期オンにする。終わらなければ一覧に入れてスイッチはオフ（オンにすると通常の同期が復元を再試行） |
| `server_set` | `set_server` | トークン無しでサーバーの URL とユーザー名だけ保存（ブラウザでサインインする PC 用。どちらも秘密ではない） |
| `folder_open` | — | 「フォルダを開く」（Explorer・Finder）。存在するフォルダの絶対パスだけ。開くプロセスの終了を待つ |

- サーバーの URL は、設定に保存したもの。無ければ、同期オンのプロジェクトの `https` の `origin` のサイト。どちらも無ければ「未設定」と案内する。
- API の秘密は、トークン画面と同じ資格情報ストアから `fill` で読む（ユーザー名は設定のもの）。
- `settings.json` に `clone_root`（clone 先の既定フォルダ。空なら `%USERPROFILE%\vcc-git-sync-projects`／`~/vcc-git-sync-projects`）を足した。設定画面からは絶対パスだけ受け付ける。

自動テスト `crates/core/tests/m4_service.rs`（偽の Forgejo を2台の PC で共有）:

| テスト | 確認すること |
|---|---|
| `import_from_a_row_then_clone_on_the_other_pc` | 一覧の行から確認画面（書き込みなし）→ 取り込み → 行が同期オン。同じ行の再取り込みは拒否。もう1台の一覧②に出て、自分の側では「ここにある」。clone 先の既定フォルダに clone され、同期オン・手動・サンドボックス。clone 後は一覧②から消え、2回目の clone は拒否 |
| `copy_then_import_from_an_alcom_row_keeps_the_original` | ALCOM の行（`vrc-get.db`）は `copy`。元のフォルダの直接取り込みは拒否。コピーして取り込むと、元のフォルダも ALCOM のデータベースも1バイトも変わらず、コピーだけが同期オン |
| `a_stopped_copy_makes_no_copy_and_server_settings_are_checked` | 同名で止まるときはコピーを作らない。URL に認証情報があるサーバー設定は拒否 |

## UI

静的 HTML（`apps/desktop/ui`）に足したもの:

- 一覧の行のボタン: `onboard` が `onboard` なら「取り込む…」、`copy` なら「コピーを作って取り込む…」、`retry` なら「続きから取り込む…」と「取り込みをやめる」。
- 確認画面（取り込み）: リポジトリ名（変更可）、コピー先（コピーのときだけ）、サーバーとアカウント、送るファイル数とサイズ（うち LFS）、Unity のバージョン、止める理由（赤字）、確認してほしい警告、送らないもの（Unity が作り直すもの／vrc-get が復元するもの）、前回残ったもの。止める理由があると「初回送信」は押せない。名前を変えたら「この名前でもう一度確認」を押すまで送れない。同名のときは3択（「別の名前で登録する」は空いている名前で確認し直す、「サーバー側を別のフォルダに clone する」、「やめる」）。実行中はボタンと入力欄を止め、二重に送らない。止まったときは画面を残して再試行できる。
- 「サーバーにあるプロジェクト」: 一覧②を読み込み、行ごとに clone 先（既定フォルダ／<名前>、変更可）と「clone して同期を始める」。終わると、同期をオンにしたかどうか、ALCOM への登録の案内、「パスをコピー」「フォルダを開く」。
- 設定に「clone・コピー先の既定フォルダ」。アクセストークンの欄に「URL とユーザー名だけ保存（ブラウザでサインインする場合）」と、取り込みに要るトークンの権限の説明。

`app.test.cjs`（Node、`window.__TAURI__` を模擬）に足したテスト: 行ごとのボタン、確認画面の表示と1回だけの送信（実行中は全部の操作が止まる）、止める理由と同名のときは送れず別名で確認し直すこと、名前を書き換えたら確認し直すまで送らないこと、コピーの引数（元・コピー先・名前）と途中で止まったときに画面が残ること、一覧②から既定フォルダへの clone と ALCOM の案内・パスのコピー。完了後に一覧を読み直すと結果のメッセージが消えていたので、読み直しの後に結果を出すように直した。

#26 のレビューで直したこと（テストを4件追加、計13件）: コピーの取り込みが途中で止まったら、確認画面をコピー先の「取り込みの再開」に切り替える（元のフォルダで再実行しない）。コピー先・clone 先の欄は、別のプロジェクトを開くと提案し直し、同じプロジェクトでは手で書き換えた値を残す。同名のときは同じ欄を clone 先として出し、「別のフォルダに clone」は実行中に画面を止め、欄の値を使い、終わったら画面を閉じる。clone 後のサーバー一覧の読み直しが失敗しても結果のメッセージを消さない。「取り込みをやめる」は実行中は効かず、開いている確認画面を閉じる。

Tauri の画面そのもの（WebView）はこの Mac では開いていない。

## 実機での確認手順（Windows の PC → macOS の PC）

**事前に了承が要ること**: この手順は本番のサーバーに非公開リポジトリを作る（取り込み1回につき1つ）。確認用の名前（例: `m4-check-<日付>`）を使い、消すかどうかは確認のあとで決める。

準備（両方の PC）:

1. `cargo build --release -p vcc-git-sync-desktop` で起動する。
2. **トークンの権限を確かめる**。Windows がブラウザのサインイン（GCM）なら、アクセストークン欄にサーバーの URL とユーザー名を入れて「URL とユーザー名だけ保存」。トークンを使う PC は、権限に「repository: 読み書き」と「user: 読み書き」があるトークンを登録する（取り込みをしない MacBook は「repository: 読み書き」だけでも一覧②と clone はできるはず。ここも確かめる）。
3. 設定の「clone・コピー先の既定フォルダ」を決める（例: Windows `C:\vcc-git-sync-projects`、Mac は空のまま `~/vcc-git-sync-projects`）。

Windows（取り込み）:

4. ALCOM の実プロジェクトの行が「未同期（コピーを作って取り込めます）」になっている。取り込む前に、元のフォルダと `%LOCALAPPDATA%\VRChatCreatorCompanion\vrc-get\vrc-get.db` のハッシュを記録する（`Get-FileHash`、フォルダは `Get-ChildItem -Recurse | Get-FileHash`）。
5. 「コピーを作って取り込む…」→ 確認画面で、送るファイル数・LFS・送らないもの（`Library/` など）・警告を確かめる。リポジトリ名を確認用の名前にして「この名前でもう一度確認」→「初回送信」。
6. 完了の表示、行が「同期オン」、同期の状態が「同期済み」になる。元のフォルダと `vrc-get.db` のハッシュが4と同じ。コピーのフォルダで `git ls-remote origin refs/vcc-git-sync/lock` が空、`git status` がきれい。
7. §8.1 の確認: サンドボックス（`sandbox-copy` で作り、手動追加）の `Assets` に `.meta` の無いファイルを置いて「取り込む…」。止める理由に `missing-meta` が出て「初回送信」が押せず、`.git` ができない。
8. （任意、T16）別のサンドボックスで同じ名前を入れて確認すると、同名の3択が出て、何も変わらない。

MacBook（clone）:

9. 「サーバーの一覧を読み込む」で、5 のプロジェクトが出る（push の直後は数秒出ないことがある）。
10. clone 先を確かめて「clone して同期を始める」。終わると「同期をオンにしました」と ALCOM の案内が出る。LFS のファイルが Windows と同じバイト（`shasum -a 256`）。
11. 「パスをコピー」→ ALCOM の「既存のプロジェクトを追加」でそのフォルダを選ぶ（1回だけ）。「再読み込み」で出どころが「ALCOM」になる。
12. T1・T2 と同じ確認: Mac の Unity で開いて編集して閉じる → Windows に届く。Windows で編集 → Mac に届く。どちらも Git の手動操作・ブラウザ操作なし。

記録すること: 各手順の結果、かかった時間（初回送信、clone）、トークンの権限での挙動（とくに `write:repository` だけで何ができたか。M0 の記録との食い違いの確認）。
