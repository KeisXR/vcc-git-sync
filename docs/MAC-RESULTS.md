# MacBook での確認（2026-11-08）

Windows の PC から Tailscale 経由の SSH で MacBook Air（macOS 27.2、Apple Silicon）を操作して確かめた。ソースは `main`（`ff68fb8`）に、このブランチの macOS 修正を足したもの。Rust 1.99.1、Git 2.54.0（Apple）、git-lfs 3.8.1 と vrc-get は Homebrew で入れた。Forgejo は本番のサーバーの `alice/sync-check`。

## 結果

| 項目 | 結果 | 確かめたこと |
|---|---|---|
| ビルド | 修正後に合格 | `main` は `engine.rs` の `free_bytes` で E0308。`statvfs` の `f_bavail` が macOS では `u32` のため。修正後、ワークスペース全体の clippy（`-D warnings`、デスクトップアプリを含む）が通った |
| テスト | 合格 | `cargo test --workspace` が全件通過（単体と統合で計 173 件、Unix 専用の `m3b_credentials` を含む）。所要は約 1 分 |
| ALCOM の一覧（V7・V8・T14） | 合格 | データは `~/.local/share/VRChatCreatorCompanion`（Windows と同じ構成）。`vrc-get.db` は無く、`vcc.liteDb` から 4 件読めた。読み取りの前後で `vcc.liteDb`・`settings.json`・`vrc-get/gui-config.json` のハッシュと更新日時、フォルダの一覧が変わらない。4 件とも外付けボリューム上で、未接続のため `exists=false` |
| T1 Windows → Mac | 合格 | `GIT_LFS_SKIP_SMUDGE=1` で clone、`lfs-status` は未完了、`sync pull`（`fetch, lfs-fetch, lfs-checkout`）で完了。LFS の 3 ファイルの SHA-256 が Windows と一致。約 3 秒 |
| T2 Mac → Windows | 合格 | Mac でテキスト、LFS の画像、日本語名のファイル（`テクスチャ.txt`）を足して `sync push`（commit → ロック取得 → LFS 送信 → `main` → 解放、約 9 秒）。Windows の `sync pull` で 3 ファイルとも SHA-256 が一致し、日本語名は NFC のまま届いた |

Mac の認証は検証の間だけ、トークンを読む一時的な資格情報ヘルパー（`GIT_CONFIG_GLOBAL` で指定し、既存のヘルパーを外す）で行った。キーチェーンには保存していない。

## 気づいたこと

- **checkout に失敗したクローンで、エンジンがファイルの削除を commit した。** git-lfs が PATH に無い状態で clone すると、checkout が途中で失敗して作業ツリーにファイルが無い。その状態で `sync pull` を実行すると、エンジンは無いファイルをユーザーの削除とみなし、`auto: MacBook (+0/-7 files)` をローカルに commit した。pull だったので送信はされていない。`push` だったら相手の PC からもファイルが消える。このとき `orphan-meta`（本体が無く `.meta` だけ残る）の警告が出ていた。Unity は本体と `.meta` を一緒に消すので、本体だけが消えて `.meta` が残る変更は、Unity の外で起きた異常の強い印になる。警告で止めず commit を止める（I-1）ことを提案する。（追記: #22 で、Unity がしない削除（git-lfs が動かない、`ProjectVersion.txt` が無い、`.meta` を残した本体の削除）があると自動 commit を止めるようにした）壊れたクローンは Mac の `~/vcc-git-sync-work/M-failed-clone` に残してある。
- **Windows のブラウザログインは 1 時間ほどで最初の 1 回が失敗する。** GCM が保存した Forgejo の OAuth アクセストークンが期限切れになると、次の git は `Credentials are incorrect or have expired` で失敗する。GCM はそれを捨て、次の呼び出しで refresh token から取り直すので、すぐ再試行すれば通る。常駐アプリでは、この 1 回がエラー通知になる可能性がある。認証エラーのときだけ即座に 1 回再試行すると目立たなくなる。（追記: #22 で、この拒否のときだけネットワークを使うコマンドを 1 回やり直すようにした）
- **Mac の操作は速い。** `ls-remote` は約 0.2 秒（Windows の OAuth 経由は約 3.4 秒）。
- 確認していないもの: Mac でのデスクトップアプリの画面、トレイ、通知、自動起動（LaunchAgents）、キーチェーンへのトークン登録、Unity のプロセス検知（V11）。いずれも画面の操作か Unity の起動が要る。（追記: 2026-12-01 に下の「デスクトップ側の確認」で確かめた。自動起動はログインし直しを除く）

## PR #20（`--token-env`）の確認（2026-12-01）

MacBook から Tailscale 経由で本番のサーバーの `alice/sync-check` に対して、PR #20 の release ビルドで確かめた。トークンは `repository` の読み書きだけの新しいもので、環境変数 `VCC_GIT_SYNC_TEST_TOKEN` で渡し、`--token-env VCC_GIT_SYNC_TEST_TOKEN` を付けた。clone は `GIT_LFS_SKIP_SMUDGE=1` と、同じ環境変数を読む一時的なヘルパーで行い、A・B の2クローンを `sandbox-mark` した。

| 操作 | 結果 | 時間 | 観測した git 関連の子プロセス | コマンドラインにトークンがあったもの |
|---|---|---|---|---|
| A `sync pull`（LFS の復元を含む） | 合格、`lfs-status` complete | 約 2 秒 | 24 | 0 |
| A `sync push`（テキスト・LFS の PNG 200,000 バイト・`.meta`） | 合格。commit → ロック → LFS → `main`（`fe48f4c` → `7abefaa`）→ 解放。`ls-remote` は `HEAD` と `refs/heads/main` だけ | 約 7 秒 | 67 | 0 |
| B `sync pull` | 合格、`lfs-status` complete、2ファイルの SHA-256 が A と一致 | 約 3 秒 | 29 | 0 |

- プロセスは `ps -axww` を約 30 ミリ秒ごとに記録した。対照として、トークンをわざと `-c` の引数に入れた `git ls-remote` を同じ方法で記録すると 2 行検出できた。
- 終わったあと、`git credential fill`（本番のサーバー）は資格情報なし、キーチェーンにも本番のサーバーの項目なし。クローンの `.git/config`・ジャーナル・CLI の出力にもトークンは無かった。

## デスクトップ側の確認（2026-12-01）

同じ MacBook で、`main`（PR #20 のマージ後）の release ビルドを使った。プロジェクトは `~/vcc-git-sync-work/pr20/` のサンドボックスだけで、アプリは `VCC_GIT_SYNC_CONFIG` で試験用の設定ファイルを指定して起動した（`~/.config/vcc-git-sync` は作っていない）。

| 項目 | 結果 | 確かめたこと |
|---|---|---|
| キーチェーンへのトークン登録 | 合格 | `CredentialStore` で架空のサーバー `vcc-git-sync-mac-check.invalid` にダミーのトークンを登録すると、`security find-internet-password` で項目が見つかり、`is_registered`・`is_signed_in` が真。`forget` で項目が消えた。osxkeychain は Xcode の git の system 設定から来ている |
| 自動起動（LaunchAgents） | 合格（ログインし直しは未確認） | `Autostart::enable` で `~/Library/LaunchAgents/net.vcc-git-sync.app.plist` ができ、`plutil -lint` が OK、`ProgramArguments` は実行ファイルと `--background`。`disable` でファイルが消えた |
| Unity のプロセス検知（V11） | 合格 | 本物の Unity 2022.3.22f1 を `-projectPath` で起動。1 秒後、`Temp/UnityLockfile` ができる前に `unity process: running`、2 秒後に lockfile も。開いている間、`sync commit` と `sync pull` は `unity is open; refusing to start …` で止まり、HEAD は動かなかった |
| Unity の異常終了 | 設計どおり | SIGTERM で終わらせると約 2 秒で終了し、プロセスは `not found` になったが `Temp/UnityLockfile` が残り、lockfile の判定は `open` のまま（§4.4 の `CrashSuspected`。ツールは消さない）。もう一度開いて AppleScript の `quit` で普通に終了すると lockfile も消え、`sync commit` が通った（Unity が作った `ProjectSettings` と `Packages` の 24 ファイル。`Library` は入らない） |
| ALCOM の一覧（T14） | 合格 | 11/8 と違い `vrc-get/vrc-get.db` があり、そこから 5 件読んだ。一覧の読み取りの前後で `vrc-get.db`・`vcc.liteDb`・`settings.json`・`gui-config.json` のハッシュ、サイズ、更新日時が変わらない |
| 画面・メニューバー・終了 | 合格（目視） | ウィンドウが出て日本語が崩れない。メニューバーにアイコンが出て、ウィンドウを閉じても残る。メニューの「終了」で終わる |
| OS の通知 | **.app でないと出ない** | 下記 |

### 気づいたこと

- **`target/release` の実行ファイルを直接起動すると、macOS の通知が出ない。** `tauri-plugin-notification` 2.3.0 は release ビルドで `mac-notification-sys` の `set_application("app.vcc-git-sync.desktop")` を呼ぶが、この識別子のアプリが LaunchServices に無いと設定されず（`LSCopyApplicationURLsForBundleIdentifier` が空）、送り主が無いまま通知は捨てられる。エラーもプラグインの中で捨てられる。`Contents/Info.plist`（`CFBundleIdentifier = app.vcc-git-sync.desktop`）と `Contents/MacOS/vcc-git-sync-desktop` だけの最小の `vcc-git-sync.app` を作り、`codesign -s -` と `lsregister -f` をして `open` で起動すると、許可の確認のあと「[エラー] A 同期できませんでした」が通知センターに出た。Mac で常駐させるには .app にする段（Windows の通知の扱いと同じく、インストーラを作る段）が必要。（追記: #27 で `npm run tauri build` が `vcc-git-sync.app` と `.dmg` を作るようにした。README の macOS の項）通知のアイコンは空白だった（.app にアイコンを入れていない）。
- **Mac では PC 名が `unknown-host` になっていた（このブランチで修正）。** `identity::default_host` は環境変数（`VCC_GIT_SYNC_HOST`・`COMPUTERNAME`・`HOSTNAME`）と `/etc/hostname` だけを見ていた。macOS には `/etc/hostname` が無く、シェルの `HOSTNAME` は export されないので、アプリから起動すると自動コミットのメッセージ（`auto: unknown-host …`）とロックの持ち主の表示が `unknown-host` になる。`gethostname` を使い、mDNS の `.local` を外すようにした。この Mac では、システム設定のコンピュータ名から作った名前になった。
- 認証情報が無いときのエラー通知は git の英語の出力そのまま（`could not read Username for '…': terminal prompts disabled`）。「トークンが登録されていません」のように言い換えると分かりやすい。
  - 修正（2026-12-01）: 認証情報が無い、トークンが拒否された（401/403）、リポジトリが無い（404）、サーバーに届かない、を見分けて日本語の文にした（`crates/core/src/failure_text.rs`）。git の出力は「詳細:」の行に残し、OS の通知には文だけを出す。


## Finder・LaunchAgent の PATH で git-lfs を見つける（2026-12-01）

同じ MacBook（macOS 27.2.1、Apple Silicon、Git 2.54.0（Apple）、Homebrew の git-lfs 3.8.1 と vrc-get 1.9.3）で、`main`（`cb0ecf6`）にこのブランチの修正を足したものを確かめた。`npm ci` → `npm run tauri build` で `vcc-git-sync.app` を作った。プロジェクトはスクラッチの一時フォルダのサンドボックス（`sandbox-mark`）とローカルの bare だけで、アプリは `VCC_GIT_SYNC_CONFIG`（試験用の設定、`settings.json` で debounce 5 秒・定期 pull 30 秒・再試行 10 秒）と `VCC_GIT_SYNC_VCC_ROOT`（空のフォルダ）を指定して起動した。`~/.config/vcc-git-sync` は作られていない。本番のサーバーと ALCOM のデータベースには触れていない。

| 項目 | 結果 | 確かめたこと |
|---|---|---|
| 修正前の再現（CLI） | 失敗を再現 | `env -i HOME TMPDIR PATH=/usr/bin:/bin:/usr/sbin:/sbin vcc-git-sync sync --repo <サンドボックス> pull --remote <bare> --host t --json` が `git-lfs filter-process: git-lfs: command not found` で失敗。作業ツリーと HEAD は変わらなかった。CLI は意図して変えていないので、今もこの PATH では同じ結果になる |
| `open --env PATH=/usr/bin:/bin:/usr/sbin:/sbin` で起動 | 合格 | `ps eww` でアプリ本体の PATH は最小のまま（起動時の環境）。アプリが起動した git の子プロセスは `PATH=/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/usr/local/bin:~/.cargo/bin`（元の順序のまま後ろに追加）。bare に別のクローンから LFS の画像を足しておくと、自動同期が pull して `state.json` は `phase: synced`・`lfs_state: complete`・`resolve_state: not-needed`（vrc-get が見つかった。見つからなければ `missing-vrc-get`）。画像の SHA-256 が送り元と一致。続けてサンドボックスに LFS の画像と `.meta` を足すと、約 8 秒で自動 commit → ロック → LFS 送信 → `main` → 解放。bare の `lfs/objects` に同じ OID があり、ロックの ref は残っていない |
| launchd から起動（LaunchAgent と同じ経路） | 合格 | スクラッチに置いた plist（`EnvironmentVariables` は `VCC_GIT_SYNC_CONFIG` と `VCC_GIT_SYNC_VCC_ROOT` だけ、PATH は指定しない）を `launchctl bootstrap gui/<uid>` で読み込んだ。`~/Library/LaunchAgents` には置いていない。アプリ本体の PATH は launchd 既定の `/usr/bin:/bin:/usr/sbin:/sbin`、git の子プロセスは上と同じく補われた PATH。新しい LFS の画像を pull して `synced`・`complete`、SHA-256 一致。終わったら `launchctl bootout` で外し、`launchctl list` に残っていない |
| 見つからないときの日本語の理由 | 自動テストで確認 | この Mac では Homebrew を外せないので、実機のアプリでは確かめていない。`crates/core/tests/missing_git_lfs.rs`（Unix のみ）で、PATH を git だけのフォルダにしたテストプロセスから自動同期を回し、状態とエラー通知が「git-lfs が見つかりません（Homebrew で入れてください…）」になること、再試行で通知が重ならないことを確かめた |
| 画面・通知の目視 | 未確認 | 画面は見ていない。ウィンドウ、メニューバー、通知センターの表示は確かめていない |

### 気づいたこと

- **`GIT_LFS_SKIP_SMUDGE=1` で clone したままのサンドボックスは、自動同期では LFS が復元されない。** 自動同期は起動直後を「変更あり」として最初に push を試すが、push は LFS が未完了（`lfs-incomplete`）だと止まり、再試行もまた push なので pull に進まない。状態の文言は `LfsIncomplete: LFS restore is incomplete (…)` の英語。アプリの clone（§10A.4 C）は clone の直後にエンジンの pull を行うので普通の使い方では起きないが、手で clone して登録した場合に起きる。今回の PATH の修正とは関係なく、修正前からある挙動（この確認では `git lfs pull` で復元してから続けた）。
- **自動 commit の PC 名に Tailscale の完全な名前が入った。** この Mac では `gethostname` が `<名前>.<tailnet>.ts.net` を返し、`identity::default_host` は `.local` だけを外すので、`auto: <名前>.<tailnet>.ts.net …` がサーバーへ送られる。tailnet 名を送りたくなければ、最初のドットより前だけを使うのがよい。
