# 本物のプロジェクトで同期を始める（確認手順と結果）

ALCOM の一覧にある本物のプロジェクト1つで、「この場所で同期を始める」を試すための手順。判断は `docs/DESIGN.md` §22 の「追記（2026-12-02）本物のプロジェクトの同期」。

自動テスト（一時フォルダとローカルの bare だけ）では確かめてある。本物のプロジェクト1つでの結果は、末尾の「結果」にある（2026-12-02、CLI で Windows から始めて macOS で受け取り、戻す操作と両向きの同期まで）。

## 前提

- 試すプロジェクトは1つだけ。小さめで、壊れても ALCOM のバックアップから戻せるものを選ぶ。
- **始める前に、ALCOM の「バックアップ」でそのプロジェクトの ZIP を作っておく**（§11。同期はバックアップの代わりにならない）。
- そのプロジェクトを Unity で開いていないこと。Unity Hub と ALCOM も閉じておくと確実（Unity が開いていれば、アプリも CLI も何も書かずに止まる）。
- サーバーのトークンは「repository: 読み書き（write:repository）」と「user: 読み書き（write:user）」が要る（リポジトリを作るため）。ブラウザのサインイン（Git Credential Manager）でもよい。
- 以下、`<プロジェクトのフォルダ>`、`<サーバーのURL>`（例 `https://forgejo.example.test/`）、`<ユーザー名>`、`<リポジトリ名>`、`<このリポジトリ>` は置き換える。

## フォルダに書かれるもの

始める操作がプロジェクトのフォルダに足すのは、次の4つだけ。確認画面と `app plan` に同じ一覧が出る。

| もの | 中身 |
|---|---|
| `.git\` | 新しく作る。Git の履歴、同期の作業記録 `.git\vcc-git-sync\`（取り込みの記録 `onboard.json`、この場所で始めた記録 `real-project.json`、ロックの記録など）、`.git\vcc-git-sync-install-id`、git-lfs のフック |
| `.gitignore` | 無ければ雛形を置く（Library・Temp・Logs・obj・UserSettings と、vrc-get で戻せる Packages を送らない）。既にあれば今の行はそのまま、末尾に `# >>> vcc-git-sync managed …` から `# <<< vcc-git-sync managed <<<` までのブロックを足す |
| `.gitattributes` | 無ければ雛形を置く（画像・音声・FBX などを LFS へ）。既にあれば今の行はそのまま、足りなければ末尾に `/Packages/manifest.json text eol=lf` などを最大3行足す |
| `.vcc-git-sync\project.json` | 無ければ作る（このプロジェクトの ID。サーバーにも送る） |

ほかのファイルは消さず、移動せず、中身も変えない（`Packages` の manifest の改行も変えない）。設定ファイル（Windows は `%LOCALAPPDATA%\vcc-git-sync\config.toml`）には、成功したときにその行の `enabled = true` などが書かれる。ALCOM のデータ（`%LOCALAPPDATA%\VRChatCreatorCompanion\`）には書かない。

次の場合は、何も書かずに止まる（理由が画面か CLI に出る）：Unity が開いている、すでに `.git` がある（別のリモートを向いている場合も、向いていない場合も）、`Assets\` が無い、既存の `.gitignore` が `Library` などを外していない、LFS に入らない 50MB 超のファイルがある、既存の `.gitattributes` に LFS の指定が1つも無い、§8.1 の検査（`.meta` 欠落、Force Text など）、サーバーに同じ名前のリポジトリがある。

## 始める前の記録（任意）

書かれたものが上の4つだけかを、あとで比べられるようにしておく（PowerShell）。

```powershell
$proj = "<プロジェクトのフォルダ>"
$work = "$env:TEMP\real-project-check"
New-Item -ItemType Directory -Force $work | Out-Null
Get-ChildItem -Force $proj | Select-Object Name | Out-File "$work\top-before.txt"
Get-ChildItem -Recurse -File -Force $proj |
  Where-Object { $_.FullName -notlike "$proj\Library\*" } |
  Get-FileHash -Algorithm SHA256 |
  Select-Object Path, Hash | Export-Csv -NoTypeInformation -Encoding UTF8 "$work\hash-before.csv"
```

## CLI での手順

```powershell
cd <このリポジトリ>
cargo build --release -p vcc-git-sync-cli
$exe = "<このリポジトリ>\target\release\vcc-git-sync.exe"
$proj = "<プロジェクトのフォルダ>"

# 1. 一覧で、その行が「未同期（この場所で同期を始めるか、コピーを作って取り込めます）」か見る
& $exe app list

# 2. トークンは環境変数で渡す（引数・履歴に残さない）。GCM のサインインを使うなら、この行と --token-env を省く
$env:VCC_GIT_SYNC_TOKEN = Read-Host -Prompt "token"

# 3. 確認（何も書かない）。「フォルダに書くもの」「止める理由」「送るファイル」を読む
& $exe app plan --path $proj --in-place --server "<サーバーのURL>" --user "<ユーザー名>" --token-env VCC_GIT_SYNC_TOKEN

# 4. 始める（plan に出たリポジトリ名を使う）
& $exe app start --path $proj --name "<リポジトリ名>" --in-place --server "<サーバーのURL>" --user "<ユーザー名>" --token-env VCC_GIT_SYNC_TOKEN

Remove-Item Env:VCC_GIT_SYNC_TOKEN

# 5. 行が「同期オン」になったか、エンジンが開けるか
& $exe app list
& $exe sync --repo $proj status
```

`app start` に `--in-place` を付けないと、本物のフォルダには何も書かずに断る。サーバーの URL とユーザー名を常駐アプリの設定で保存してあれば、`--server` と `--user` は省ける。

途中で止まったら（状態が `partial`）、表示された理由を直してから、同じ `app start` を `--in-place` 無しで実行すると続きから再開する。やめる場合は `& $exe app abandon --path $proj`（何も消さず、残ったものを一覧で出す）。

## 画面での手順

1. 常駐アプリの設定で、サーバーの URL・ユーザー名・トークン（またはブラウザのサインイン）を済ませる。
2. 一覧でそのプロジェクトの行を探す。「未同期（この場所で同期を始めるか、コピーを作って取り込めます）」と、「この場所で同期を始める…」「コピーを作って取り込む…」の2つのボタンが出る。
3. 「この場所で同期を始める…」を押す。確認画面の「このフォルダに書くもの」「止める理由」「送るファイル」「送らないもの」を読む（ここまでは何も書かない）。
4. 「この場所で始める（初回送信）」を1回押す。終わると「この場所で同期を始めました。…」と出て、行が「同期オン」になり、「同期の状態」に載る。
5. 途中で止まった場合は、同じ画面が「取り込みの再開」として開き、残っているものが出る。理由を直して「初回送信」を押すと続きから。やめるときは行の「取り込みをやめる」（何も消さない）。

## 始めたあとの確認（任意）

```powershell
Get-ChildItem -Force $proj | Select-Object Name | Out-File "$work\top-after.txt"
Compare-Object (Get-Content "$work\top-before.txt") (Get-Content "$work\top-after.txt")
# 増えたのは .git・.gitignore・.gitattributes・.vcc-git-sync だけ（既に .gitignore 等があった場合はそれ以外の3つ）

$before = Import-Csv "$work\hash-before.csv"
$after = Get-ChildItem -Recurse -File -Force $proj |
  Where-Object { $_.FullName -notlike "$proj\Library\*" -and $_.FullName -notlike "$proj\.git\*" } |
  Get-FileHash -Algorithm SHA256 | Select-Object Path, Hash
Compare-Object $before $after -Property Path, Hash
# 差は .gitignore・.gitattributes・.vcc-git-sync\project.json だけ
```

そのあと、Unity で開いて保存し、閉じてから数十秒で送られること、もう1台で一覧②から clone して開けることを見る（`docs/M4-RESULTS.md` の手順と同じ）。

## 止まったとき・やめるときの戻し方

同期をやめて、始める前のフォルダに戻すには、次を行う。アプリはどれも自動では消さない。

1. 常駐アプリでその行の同期をオフにする（未送信があれば「送信してから止める」か「未送信のまま止める」を選ぶ）。CLI なら `& $exe app disable --path $proj`。
2. 常駐アプリを終了する（トレイの「終了」）。
3. プロジェクトのフォルダから、始める操作が足したものを消す。
   - `.git\`（フォルダごと。Git の履歴と同期の記録。消すとこのPCの未送信のコミットも消えるので、要るなら先に送る）
   - `.vcc-git-sync\`（フォルダごと）
   - `.gitignore`・`.gitattributes`：始める前に無かったなら、ファイルごと消す。前からあったなら、末尾に足されたブロック（`# >>> vcc-git-sync managed` から `# <<< vcc-git-sync managed <<<` まで）と `/Packages/…json text eol=lf` の行だけを消す。どちらだったかは、途中で止まったときの「残っているもの」の一覧か、`.git\vcc-git-sync\onboard.json` の `created`（作ったもの）と `modified`（末尾に足したもの）にある。
4. 設定から行を外す：アプリの一覧で「設定から外す」、または `& $exe app remove --path $proj`（`config.toml` の行だけを消す。ALCOM の一覧にあるので、行は「未同期」に戻る）。
5. サーバーのリポジトリも要らなければ、Forgejo の画面から削除する（アプリはサーバーのリポジトリを消さない）。

`git init` の直後に止まり、`.git\` だけがあって「すでに Git リポジトリ（.git）です」と出る場合も、3 の `.git\` を消せば最初からやり直せる。

## 結果

### 2026-12-02：CLI で Windows から始め、macOS で受け取る

プロジェクト（約 1.25GB、6,266 ファイル、うち LFS 733 件・約 0.96GB）1つ。始める側は Windows の PC、受け取る側は macOS の PC。どちらも CLI で行った（画面は使っていない）。

| 手順 | 結果 |
|---|---|
| 始める前の記録 | フォルダのファイル一覧（`Library`・`Logs`・`Temp`・`.git` を除く 11,911 件の、パス・大きさ・更新時刻）を取った |
| CLI：`app plan --in-place` | 止める理由なし |
| CLI：`--in-place` 無しの `app start` が断ること | 記録なし（自動テスト `cli_safety` で確認済み） |
| CLI：`app start --in-place` | 手順 `record-in-place, init, marker, create, commit, push, release` で完了。状態は `synced`、ロックは残らない |
| 画面：「この場所で同期を始める…」の確認画面 | 未確認 |
| 画面：「この場所で始める（初回送信）」 | 未確認 |
| 増えたもの・変わったものの比較 | 始める前後のファイル一覧を突き合わせ、増えたのは `.gitignore`・`.gitattributes`・`.vcc-git-sync/project.json` の3つだけ。もとからあったファイルは大きさも更新時刻も変わらず |
| Unity で保存 → 自動で送られる | 未確認（常駐アプリでの自動同期は試していない） |
| もう1台で clone | macOS の PC で `git clone`（このツールの受け取りではなく git を直接。このときは CLI に受け取りのコマンドが無かった。いまは `app server-list`・`app clone` がある）：44 秒、6,266 ファイル、LFS 733 件すべて実体。全ファイルの SHA-256 を Windows と突き合わせ、5,484 件は一致、782 件（`.meta` 328、`.cs` 287、`.prefab` 56、`.shader` 33、`.anim` 19 ほか）は改行だけが違い（Windows の作業フォルダは CRLF のまま、サーバーと macOS は LF）、CR を除くと全件一致。続けて macOS で `sync resolve`：VPM パッケージ 7 つを 9 秒で復元。手制作のパッケージ 2 つは同期で届いた |
| 戻し方を試した場合 | 記録なし |

気づいたこと（同じ日に直した）：

- 2台目で受け取る CLI のコマンドが無かった。`app server-list`（サーバーにあってこの PC に無いもの）と `app clone --repo <owner/name> --dest <新しいフォルダ>` を足した。中身は画面の「サーバーにあります」と同じで、印・`git lfs install --local`・LFS と VPM の復元・`main` の保護の確認・一覧への追加・ALCOM への登録の案内まで行う。
- `sync resolve` を単独で実行して全パッケージのフォルダがそろっても、`sync status` が `resolve: needed`・phase `resolve-failed` のままだった。`status` はいまの不足を見直し、単独の `resolve` が成功したら保存してある状態も更新するようにした。
- `sync history` の最初の行（取り込みの commit、`import: <PC名> (vcc-git-sync)`）で PC 名が `(不明)` と出た。種類 `import` として PC 名を読むようにした。
- 改行：Windows の作業フォルダの CRLF はそのまま残り、ほかの PC には LF で届く。Git は差分なしと見る（`docs/DESIGN.md` §13）。

### 2026-12-02：戻す操作、`app clone` での受け取り、逆向きの同期

上と同じプロジェクト1つ、同じサーバー（HTTPS）、Windows の PC と macOS の PC。どれも CLI で行い、サーバーへのトークンは環境変数で渡した（`--token-env`）。

| 手順 | 結果 |
|---|---|
| Windows：ファイルと `.meta` を足して送信 → `sync history`／`sync show` → 取り込みの時点に `sync restore --confirm` | 足した2ファイルが消え、戻したこと自体が新しい記録として積まれた。サーバーの `main` と一致、ロックは残らない。本物のサーバー越しの LFS の確認・取得も通った |
| Windows の別フォルダへ、2台目のつもりで `app server-list` → `app clone` | 44 秒で LFS と VPM の復元まで完了、`synced`。サーバーのリポジトリに `main` の保護が無かった（最初の送信が、保護を自動でかける変更より前だったため）ので、受け取りの中で自動でかかった |
| macOS：`app server-list` → `app clone` | 93 秒で完了、`synced`。保護は `protected`（すでにかかっている） |
| 逆向き：macOS でファイルと `.meta` を足して送信 → Windows の本物のプロジェクトで `sync pull` | 届いた |
| 逆向き：macOS で足す前の時点に `sync restore` → Windows で `sync pull` | 足したファイルが消えた。どちらの PC もサーバーと同じ時点で `synced`、ロックは残らない |

保護のかかった `main` に対して、2台の間で、送る・受け取る・過去に戻すが、どちら向きでも通った。

気づいたこと（直していない）：

- CLI の `sync commit --message` で付けた記録は、`sync history` で PC 名が `(不明)` になる（自動の記録と、戻した記録には出る。アプリの通常の使い方では手動の記録は作られない）。
- `app server-list` の「作成」の時刻は UTC の ISO 形式、「更新」はローカル時刻で、書式がそろっていない。

未確認：Unity で開くこと（どちらの PC でも。受け取った側・戻した側で GUID の参照が保たれるか、再インポートの量）、画面からの始め方と受け取り、常駐アプリでの自動同期（Windows の PC の常駐アプリは、保存されているブラウザのサインインが API に 401 で拒否されたので、トークンの登録かサインインのし直しが要る）。
