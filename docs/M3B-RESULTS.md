# M3b の確認結果と Windows の PC での確認手順

M3b は、常駐アプリがエンジンを実際に回して自動同期する段。PR は コア（#10）→ IPC（#11）→ UI の順。判断は `docs/DESIGN.md` の「M3b の範囲」「M3b の IPC 層」に書いた。

## Linux VM で自動テストにしたこと

すべて一時ディレクトリの bare リポジトリと、PC-A・PC-B に見立てた2つのサンドボックスクローンだけを使う。実 ALCOM プロジェクト、ホーム配下のユーザーデータ、Forgejo サーバには触れない。

| テスト（`crates/core/tests/`） | 確認すること |
|---|---|
| `m3b_autosync` 自動 commit/push→相手 pull | 変更後、静かな時間が経つまで送らない。保存のたびにタイマーが戻る。送ったあとロックは解放され、相手は定期 pull で受け取る |
| 同 pull の待機 | 送る変更が待っている間は pull しない。静かになったあと、リモートが進んでいれば取り込む |
| 同 競合 | 通知は1回。止まっている間は何も送らず、通知も増えない。プレビューに PC・変更日時・コミット・変更種別・サイズ。選択が足りなければ実行しない。選んだ側が main に入り、採用しない側は退避ブランチに残る。解決後、相手 PC が追従する |
| 同 別々のファイルの編集 | 自動ではマージしない（競合画面で既定の「片側の変更を反映」を確定すると両方入る） |
| 同 ロック競合 | 他 PC のロック中は送らず、変更はローカルに残り、ロック通知は1回。解放後の再試行で送る。呼び出し側が回避を要求しても同期側は無効にする |
| 同 Unity 起動中（模擬） | `Temp/UnityLockfile` またはプローブがある間は pull・commit・push のどれも走らない。閉じると次の周期で送る・取り込む |
| 同 オフライン | bare を隠すと通知は1回、ローカルの変更は残る。戻すと送る |
| 同 実ウォッチャとワーカースレッド | `notify` が保存を検知して自動で送り、相手が受け取る。`Library` の変更では送らない |
| `m3b_service` | レジストリ経由でオンにした2クローンの自動同期、スイッチをオフにすると停止（ファイルは残る）、競合の通知→ビュー→採用、実プロジェクトは設定に `enabled = true` とあっても始まらない、トークン登録（偽ヘルパー）、トレイ文言 |
| `m3b_credentials`（Unix） | トークンは資格情報ヘルパーに渡り、アプリ側のファイルに残らない。平文 `store` とヘルパー無しは拒否。URL に認証情報・短いトークン等は git を呼ぶ前に拒否 |
| 単体 | 自動起動の登録・解除（Linux の .desktop と macOS の plist の生成、不正なパスの拒否、Windows の Run 値の引用） |

UI（`apps/desktop/ui`）は、`window.__TAURI__` を模擬した Chrome 上で競合画面を描画し、未選択で確定が拒否されること、選択どおりの `conflict_apply` 引数が出ることを確認した。Tauri 本体は Linux でウィンドウを開いていない（ディスプレイが無い）。

この VM では main でも `m1_engine` の LFS 系6件が失敗する（git-lfs 3.6.1 の環境差。CI の ubuntu・windows は緑）。

## Windows の PC で確認すること

対象は `C:\vcc-git-sync-sandbox\` 配下のコピーだけ。`D:\ALCOM` と ALCOM のデータには書かない。実プロジェクトのスイッチはグレーのままで、オンにならないこと。

1. **起動とトレイ**: `cargo build --release -p vcc-git-sync-desktop` を実行して起動する。トレイにアイコンが出て、ウィンドウを閉じても残る。ツールチップが「停止中」から、オンにしたあと「同期オン N 件」→「同期済み N 件」へ変わる。
2. **WebView2 の画面**: 一覧のほかに「同期の状態」「通知」「設定」「アクセストークン」が表示され、日本語が崩れない。
3. **自動同期（1台）**: サンドボックスのコピーをオンにし、`Assets` にファイルと `.meta` を保存して約20秒待つと、bare 側の `main` に入る（`git --git-dir=<bare> log -1`）。`Library` 配下の変更では増えない。
4. **2台（または同じ PC のクローン2つ）**: 片方の保存が、もう片方に取得間隔のうちに届く。
5. **Unity 起動中**: `Temp\UnityLockfile` を作る（または本物の Unity で開く）と状態が「Unity 起動中（待機）」になり、HEAD が動かない。閉じるとあとから送られる。本物の Unity プロセスの検知（`-projectPath`、V11）は #16（`feat/unity-process-detect`）と #17 で実装した（lockfile または一致するプロセス）。macOS では本物の Unity 2022.3.22f1 で確かめた（`docs/MAC-RESULTS.md` の 2026-12-01 の項）。
6. **競合**: 両方のクローンで同じファイルを編集して送らせる。通知（Windows のトースト）が1回出る。「競合を解決する」で表に PC・変更日時・コミット・種別・サイズが出る。未選択で確定すると拒否される。選んで確定すると main に反映され、相手が追従する。
7. **ロック**: 片方が `git credential`・CLI の `lock acquire` でロックを持っている間、もう片方は送らず「ロック」通知が1回出る。
8. **オフライン**: bare のフォルダ名を変えると「オフライン」通知。戻すと送られる。
9. **トークン**: Git Credential Manager が設定済みの環境で登録し、「登録済みです」と出る。Windows の資格情報マネージャーに項目ができ、`%LOCALAPPDATA%\vcc-git-sync\` の下のどのファイルにもトークンが含まれない（`Select-String`）。`credential.helper = store` に切り替えると登録が拒否される。登録の確認で GCM のサインイン画面が出ない。
10. **自動起動**: 既定はオフ。チェックすると `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` に `vcc-git-sync`（`"<exe>" --background`）ができ、再ログインでウィンドウなしにトレイだけ起動する。外すと値が消える。
11. **トーストの見え方**: 開発ビルドの通知は発行元が PowerShell と表示されることがある。気になるならインストーラを作る段で扱う。

## 残課題

- ~~Unity のプロセス検知（Windows・macOS）。現状は `Temp/UnityLockfile` のみ。~~ 実装済み（#16・#17。lockfile に加えて `-projectPath` が一致する Unity のプロセスを見る）。macOS では本物の Unity 2022.3.22f1 で確認済み（`docs/MAC-RESULTS.md` の 2026-12-01 の項）。Windows の本物の Unity での確認は残る。
- 別々のファイルの編集が毎回競合画面になる。使ってみて煩わしければ、衝突するパスが無いときだけ自動で採用するオプトインを検討する。
- 同期の対象は起動時の設定ファイルで固定。画面から別の設定ファイルを指定しても同期は切り替わらない。
- 実プロジェクトでの同期は引き続き開かない。
- 競合解決の「別フォルダに取り出す」（V12）や LFS ロックは M5。

## M3b Windows 不具合修正（2026-11-05）

実機報告の別ファイル `/workspace/m3b-windows-results.md` は VM に無かったため、依頼に添付された要約を基に調査した。以下は修正内容と再確認手順であり、Windows の PC の再検証済みを意味しない。

### 原因と修正

| 報告 | 原因・修正 | 自動テスト |
|---|---|---|
| 子プロセスのコンソール窓 | コアの `Command::new` を `process::command` に集約。GUI が起動直後に opt-in した場合だけ、Windows の `CREATE_NO_WINDOW (0x08000000)` を指定する。CLI は opt-in せず従来の起動フラグ・入出力を維持。Git 初期化・設定、資格情報、reg、vrc-get、Unity ランチャーを含む | Windows の `m3b_process` で PowerShell 子プロセスの `GetConsoleWindow() == 0` と stdin/stdout/stderr を検査。CLI 既定は Windows 単体テスト、既存 CLI テストも実行 |
| 競合適用で応答なし | 同期 Tauri コマンドが UI スレッド上で preview → Git/LFS 取得 → 復元 → push を待っていた。ディスク・子プロセスを使うコマンドとトレイ操作を `spawn_blocking` に移動。進行表示と操作無効化、サービスで preview から完了まで重複適用を拒否。非同期化で同時にオンにしたとき設定を取りこぼさないよう、一覧・設定変更も排他 | desktop 単体テストで待機中も別のコマンドが完了すること、service 単体テストで重複拒否と状態参照、UI テストで未選択拒否・適用中・二重送信防止・失敗後再試行 |
| 同一補正コミットで初回競合 | ahead/behind だけで競合と判定していた。両先端の tree OID（全パスの blob とモード）が同じで未記録の実差分が無い場合に限り、`reset --keep origin/main` で同じ内容の履歴へ追従。以前の HEAD は reflog に残る。統合コミットも main への push も作らない | `m3b_autosync::independent_identical_setup_commits_converge_on_push_and_pull`。異なる内容・別ファイル編集が引き続き競合となる既存テストも実行 |
| 一覧の M3a 文言 | スイッチ記録だけの説明を、常駐アプリの自動送信・定期取得に修正 | `m3a_registry` の一覧・変更メッセージの検査 |
| 競合表の日時 | mtime の Z 表記と commit 時刻のオフセット表記をそのまま表示していた。どちらも端末のローカル時刻・同じ書式・タイムゾーン名で表示。通知日時も同じ処理 | Node テストで同じ瞬間の Z / +09:00 が一致し、東京とロサンゼルスで端末の時刻に変わることを検査 |
| 古いエラー | 次の一覧読込・切替・競合表示・適用を始めた時点で前の操作エラーを消す。解決済みプロジェクトの状態メッセージもリセット。通知一覧は履歴なので「通知を消す」までは保持する | UI テストで適用開始時と再試行成功時を検査 |
| push 直後の待機表示 | checkout や EOL 書戻しの監視イベントが新しい編集として扱われていた。プロジェクト単位にイベントをまとめ、実差分が無ければ新しい debounce を開始しない。待機の文言も保存停止待ちと分かるものに変更 | 実ウォッチャのテストで転送後に同じバイトを再保存しても idle のままであること、実編集は送られることを検査 |
| `(+N/-N files)` のずれ | 無視規則・改行補正を適用する前の作業ツリーを数えていた。最終インデックスの NUL 区切り diff を数える。`+` は追加または変更のパス数、`-` は削除のパス数（行数ではない）。rename は追加と削除として数える | `auto_commit_counts_the_final_index_after_preparation` で無視ファイル再生成を除き、追加2・削除2が実コミットの diff と一致することを検査 |

内容が異なる tree は、パスが重ならなくても引き続き競合で停止する。ユーザーの片側採用・ファイル別採用、`main` への force push 禁止、自動マージ禁止の方針は変えない。修正前から一時停止中の競合は、この修正だけでは自動解除しない。

### 自動チェック

- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test --workspace`（CI の ubuntu / windows では除外なし）
- `node --test apps/desktop/ui/app.test.cjs`（CI の両 OS でも実行）

VM では `cargo test --workspace` は既知の `m1_engine` LFS 系6件のみ失敗した。それ以外を確認するため、同じコマンドに次を付けて全ワークスペースを実行し、成功した。CI の設定にこの除外は入れていない。

```sh
cargo test --workspace -- \
  --skip t1_push_then_clone_pull_restores_lfs_and_writes_no_lock \
  --skip t2_the_other_direction_keeps_bytes \
  --skip t3_conflict_preview_keeps_both_sides_and_both_recoveries_work \
  --skip t3_per_file_choice_keeps_the_side_that_was_not_chosen \
  --skip t10_handmade_packages_sync_and_matching_vpm_bodies_do_not \
  --skip t12_unity_interrupt_classes_do_not_commit_or_continue
```

### Windows の PC での再確認

上の手順と同様、`C:\vcc-git-sync-sandbox\` 配下の使い捨てクローンだけを使う。実プロジェクトには書かない。

1. **窓とボタン**: `cargo build --release -p vcc-git-sync-desktop` とデバッグ版を両方試す。起動・スイッチ切替・定期取得・保存後の送信・競合プレビューと適用・トークン確認/登録/削除・自動起動の登録/解除で、黒いコンソールやフォーカス移動が無いこと。各ボタンを1回押して結果が返ること、トークン入力欄のフォーカスが飛ばないこと。`cargo test -p vcc-git-sync --test m3b_process` も実行する。CLI は通常の端末で `cargo run -p vcc-git-sync-cli -- --help` とサンドボックスの通常操作を実行し、従来の標準出力・標準エラー・終了コード・リダイレクトが使えること。
2. **競合適用の応答性**: 同じ Assets ファイルに異なる変更を作り競合させる。未選択では適用しない。選択して確定すると即座に適用中表示が出て、選択・一括採用・確定・閉じるが無効になる。大きい LFS ファイルや遅い接続で60秒以上かかる場合も、ウィンドウを移動・最小化・復帰でき、「応答なし」にならず、状態・通知の表示が更新されること。連打しても適用は1回、復元・送信後に相手が追従すること。途中で通信を止めた場合はエラー後に操作が戻り、選択が保持されること。ロックで止まった場合も完了扱いで画面を閉じないこと。
3. **新規2クローン**: 同じ main から新しいクローン2つを作り、マークを付け、両方を続けてオンにする。必要なら同じ `.gitignore` 補正を両方に加え、Packages の JSON を片方は CRLF で保存する。両方の設定がオンのまま残り、同一 tree になった場合は競合通知・競合画面を出さず、HEAD がリモートへ追従すること。対照として、同じファイルへ異なる変更、別々のファイルへの変更を各クローンで作ると、従来どおり競合画面でユーザーの確定を待つこと。
4. **文言と日時**: 一覧・トレイ・切替メッセージに M3a や「自動同期はまだ始めません」が無いこと。競合表のこのPCの mtime と相手の commit 日時、通知日時がすべて端末のローカル時刻・同じ書式・タイムゾーン名になっていること（Windows のタイムゾーンを変えて再起動しても追従）。
5. **エラーと待機**: 未選択エラーなどを出したあと、次の競合表示・適用・再読込を始めると前のエラーが消えること。正常 push 後、実差分が無い書戻しだけで「保存が落ち着くまで待機中」に戻らないこと。実際にもう一度保存すれば待機し、落ち着くと送ること。通知履歴は手動消去まで残ってよい。
6. **件数**: Assets にファイルと `.meta` を追加・削除し、自動コミットの件数を `git show --format=fuller --name-status HEAD` と比較する。無視対象のパッケージや Library は数えず、Git が実際に記録した `.gitignore` / `.gitattributes` の変更は数えること。
