# vcc-git-sync 設計メモ（v0.4）

作成: 2026-11-04（JST）／改訂: 2026-11-04（JST）v0.2、v0.3、v0.4
状態: 設計段階。v0.2 は v0.1 に対するレビュー（Critical C-01〜C-04、High H-01〜H-06、Medium M-01〜M-05）を反映した版。**v0.3 は「ALCOMに登録されたプロジェクトごとに、同期する／しないをUIのスイッチで選べる」仕様を追加した版**（§10A。変更点は末尾 §22 の変更履歴）。**v0.4 は「v0.3 改善勧告書」（Critical 1件、High 3件、整合性5件）を反映し、設計をいったん固定してM0の実機検証に進むための版**（対応方針は §22 の v0.4 の表、M0での確認事項は §15.3）。旧版は `DESIGN_v0.1.md`、`DESIGN_v0.2.md`、`DESIGN_v0.3.md` に残している。

**v0.2 の基本姿勢**: 複雑な分散同期を目指さない。**Windows Desktop と MacBook の2台で、Gitを意識せずに安全にUnityプロジェクトを引き継げること**を主眼にする。判断に迷ったら、①データ保全、②障害時の予測可能性、③運用の単純さ、の順に優先する。

> 表記: 「**未検証（M0で検証）**」「**ソース調査済み、実機はM0で確認**」と書いた項目は、実機（Forgejo 15.0.11、各PCのGit/git-lfs/vrc-get）でまだ確認していない仮定である。M0で確かめるまで断定しない。サーバーへの変更は、この改訂では一切行っていない。

---

## 0. 設計上の不変条件（受け入れ基準）

同期エンジンは、どの状態・どの障害でも次を守る。各章の仕様はこの8条件から導く。違反する実装は不合格とする。

| # | 不変条件 | 主に担保する仕組み |
|---|---|---|
| I-1 | 未同期データを自動的に破棄しない | 自動の `reset --hard`・`checkout -- .`・`clean`・rebase を実装しない（§6, §9） |
| I-2 | 通常ブランチ（`main`）のリモート履歴を force push で上書きしない | `main` への push は常に非force。Forgejo側のブランチ保護（取り込みのときに自動でかける、§6.6） |
| I-3 | 【v0.4改】Unityが開いていると検知している状態では、自動pull・LFS取得・VPM resolveを**開始しない**。実行中にUnityの起動を検知したら、中断できる手順は中断し、中断できない手順は完了させたうえで以降の手順を止め、同期途中で開かれた状態（`OpenUnsynced`）として扱う。※外部からのUnity起動そのものは防げないため、「起動中に一切実行されない」ことまでは保証しない | 各ステップ直前のUnity検知と、実行中の監視・中断区分（§4.4, §7） |
| I-4 | ロック所有権が不明な状態では自動pushしない（【v0.4】初回pushを含む。ロック機構はM2から有効） | push直前の `ls-remote` による所有権確認（§6.3, §10A.4） |
| I-5 | 競合発生時は変更を保全してから自動同期を停止する。【2026-12-04】例外は1つだけ: このPCの側を退避ブランチとして**サーバーに送れた後で**、Unity が閉じていて、ロックを使う設定で、両方のPCが別々のファイルだけを変更し §6.4 の安全規則をすべて満たすときは、ロックの下で `main` を非forceのマージcommitで進めてよい（rebase・reset・force push はしない。退避ブランチは消さない）。1つでも満たさなければ従来どおり保全して停止する | 競合退避手順と安全な自動マージ（§6.4） |
| I-6 | LFS・VPMの復元が完了していない場合は「同期完了」と表示しない | 復元状態の独立管理（§4.1） |
| I-7 | ネットワーク障害が起きても、ローカルで確定した作業を失わない | ローカルcommit優先・送信待ちキュー（§7, §9） |
| I-8 | 同期エンジンが異常終了しても、保留中の操作とGit状態を再確認して復帰できる | 操作ジャーナルと起動時の再点検（§5.3） |

---

## 1. 目的とスコープ

**目的**
ALCOMで管理しているVRChatのUnityプロジェクト（アバター・ワールド）を、Windows DesktopとMacBookの間で、**手動のGit操作もブラウザ操作もなしに**同期する。いまの「ALCOMでバックアップ → ZIP → 転送 → 展開 → Unityを開く」をなくす。

**スコープ内（v0.1から変更なし＋追記）**
- 各PCで動く常駐アプリ（トレイ常駐）。Unityの起動と終了を検知して、pull・commit・pushを自動で行う。
- **【v0.2追加】アプリから「同期してUnityを起動」する導線**（C-01）。これがいちばん確実な引き継ぎ経路になる。
- pullしたあとにVPMパッケージを自動で解決する（`vrc-get resolve`）。
- 同時編集の防止（使用中ロック）と、競合が起きたときの安全な退避と**復帰**。
- 初回の取り込み（既存のALCOMプロジェクトをリポジトリ化して、Forgejoに作成してpush）と、取り込み時の整合性検査（H-04）。
- 2台目のPCでの初回clone。
- **【v0.3追加】ALCOMに登録されたプロジェクトを一覧で読み込み（読み取り専用）、プロジェクトごとに同期する／しないをスイッチで選べること**（§10A）。一覧を読めない場合はフォルダの手動追加で代替する。

**スコープ外（当面）**
- Linuxサーバー上での編集（サーバーはForgejoと、任意でUnity Acceleratorを置くだけ）。
- 3台以上で同時に編集する運用、ブランチを使った並行作業。
- Unityのシーンやプレハブの自動マージ。**競合の自動解消は一切しない。**
- ALCOMやUnity Hubからの起動を止めること（外部アプリの起動は制御できない。検知と警告にとどめる）。
- 【v0.3明記】**ALCOMの機能の再実装**。プロジェクトの作成・一覧への追加と削除・VPMパッケージ管理・Unityバージョン管理はALCOM側の担当とし、同期アプリは作らない（境界は §10A.1）。ALCOM・VCCの設定への書き込みもしない。

**前提**
- サーバー: Ubuntu 24.04。Forgejo 15.0.11 を Tailscale 内の HTTPS の URL（例 `https://forgejo.example.test/`）で稼働中（Tailscale内のみ、LFS有効、SSHは別のポート）。データはサーバーのデータ用ディスクに置く。
- 各PCに Git、git-lfs、vrc-get CLI、Tailscale が入っていること。足りないものは常駐アプリが検出して案内する。
- 通常ブランチは `main` の1本だけ。

**【v0.2追加】Git同期はバックアップではない（H-06）**: 同期は「最新状態を2台で共有する」仕組みで、誤って消した・壊したファイルも同期される。§11 のバックアップ方針を参照。MVPの段階では「ALCOMの手動バックアップをやめてよい」とは案内しない。

---

## 2. 同期対象

| 対象 | 扱い |
|---|---|
| `Library/` `Temp/` `Logs/` `obj/` `UserSettings/` | 同期しない。各PCで再生成する（v0.1どおり） |
| `Assets/` `ProjectSettings/` | すべて同期する。大きなバイナリはGit LFSに入れる（v0.1どおり） |
| `Packages/manifest.json` `packages-lock.json` `vpm-manifest.json` | 同期する（v0.1どおり） |
| `Packages/<VPMで復元できるパッケージ>/` | 同期しない。pullしたあとに `vrc-get resolve` で復元する |
| `Packages/<自作・ローカル・判別不能なパッケージ>/` | **同期する（既定で追跡）**。【v0.2変更】C-04 |
| リポジトリの単位 | 1プロジェクトにつき1リポジトリ（v0.1どおり） |

### 2.1 【v0.2変更】`Packages/` の扱い（C-04）

**v0.1の問題**: 雛形の `.gitignore` が `/[Pp]ackages/*` で一括除外しているため、VPMで取得できない自作パッケージが**警告なしに同期から漏れる**。

**v0.2の方針: 「既定は追跡、VPMで復元できると確認できたものだけ除外」に反転する。** 迷ったら同期する側に倒す（漏れるより、余分に同期するほうが安全）。

1. `.gitignore` の `Packages/` 部分は、アプリが管理する**自動生成ブロック**にする。
   ```gitignore
   # >>> vcc-git-sync managed: VPM packages (自動生成。手で編集しない) >>>
   /Packages/com.vrchat.avatars/
   /Packages/com.vrchat.base/
   /Packages/nadena.dev.modular-avatar/
   # <<< vcc-git-sync managed <<<
   ```
   ブロックの外（自分で書いた行）には触れない。
2. **分類**（commitの前に毎回実行）。`Packages/` 直下の各フォルダを次の3つに分ける。

   | 分類 | 判定 | 扱い |
   |---|---|---|
   | VPM管理 | `vpm-manifest.json` の `locked` に載っていて、かつ登録済み（または `.vcc-git-sync/repos.json` に記録済み）のVPMリポジトリから取得できる | 除外ブロックに入れる |
   | 自作・ローカル | `locked` に載っていない（埋め込みパッケージ、ALCOMの「ユーザーパッケージ」のコピーなど） | 追跡する |
   | 判別不能 | `locked` に載っているが、取得元のリポジトリが見つからない／確認できない | **追跡する＋警告**（「このパッケージはVPMで復元できない可能性があります」） |

   「取得元から取得できるか」の判定方法（`vrc-get` のどのサブコマンドとJSON出力を使うか）は**未検証（M0で検証）**。判定できない間は、すべて「判別不能」として追跡＋警告に倒す。
3. `manifest.json` の `file:` 参照（プロジェクト外のフォルダを指すローカルパッケージ）は同期できないので、検出したら警告する。
4. 初回取り込み時（§12）に、`git status --ignored --porcelain` と `git check-ignore -v` で**無視されるファイルの一覧と理由**を出し、`Assets/` や `Packages/` 配下の無視対象がゼロ件であること（または内容をユーザーが確認したこと）を確かめる。
5. `.gitignore` の例外指定が意図どおり効くこと（ブロック生成後に `git check-ignore` で各フォルダを照合）を、自動テスト（必須テスト10）で担保する。

**トレードオフ**: 管理ブロックの自動生成は実装が少し増える。また、分類ミスでVPMパッケージを追跡してしまうとリポジトリが膨らむ。ただしこれは「容量の無駄」で済み、逆方向の「自作パッケージの消失」より被害が小さい。安全側を選ぶ。

**雛形の扱い**: `templates/.gitignore` はまだv0.1のまま（`/[Pp]ackages/*` 一括除外）。M0で上記の管理ブロック方式に書き換える（この改訂では雛形は変更していない）。

### 2.2 その他（v0.1どおり）
- 雛形は `templates/.gitignore` と `templates/.gitattributes` にある。
- 大きなファイル: テクスチャ（png、psd、tga など）、FBX、blend、音声、動画、`.unitypackage` はLFSに入れる。`.unity`、`.prefab`、`.asset`、`.mat`、`.anim`、`.controller` は、Unityの「Force Text」設定なら通常のGitで差分を取れる。巨大なシーンはLFSに入れる案もある（§14）。
- 任意: サーバーに **Unity Accelerator**（Docker）を置くと、2回目以降のインポートが速くなる。MVPには入れない。

---

## 3. 全体アーキテクチャ

```
[Windows PC]                          [MacBook]
 常駐アプリ (トレイ)                    常駐アプリ (トレイ)
  ├ 起動ランチャー「同期してUnityを起動」 ← v0.2追加
  ├ プロジェクト一覧（同期スイッチ）       ← v0.3追加 §10A
  │   ├ ALCOM一覧リーダー（読み取り専用。取得元はM0で確定）
  │   └ 手動追加（フォールバック）
  ├ Unity監視 (プロセス + Temp/UnityLockfile)
  ├ 同期エンジン (git / git-lfs CLI を呼ぶ)
  │   ├ プロジェクト単位の操作キュー（直列実行） ← v0.2追加
  │   ├ 事前検査（作業ツリー・Git操作中・Unity）  ← v0.2追加
  │   └ 操作ジャーナル（異常終了からの復帰）      ← v0.2追加
  ├ VPM解決 (vrc-get resolve -p <path>)
  └ ロック管理（インストールUUID・条件付きref更新）
        │  HTTPS (Tailscale内)  Git + LFS + Forgejo API（API: リポジトリ一覧・作成。v0.3でM3/M4に使用）
        ▼
 [Linuxサーバー]      Forgejo (repo / LFS)
                      (任意) Unity Accelerator
```

- Gitの操作は、**システムの `git` と `git-lfs` のCLIを子プロセスで呼ぶ**（v0.1どおり）。libgit2やgitoxideはLFSに対応しきれていないため。
- 子プロセスには常に `GIT_TERMINAL_PROMPT=0` を渡し、対話プロンプトで固まらないようにする。
- ファイル監視（`notify`）は、MVPでは途中pushに使わない（M-01）。変更の有無は `git status` で判定する。
- 状態とログは `~/.vcc-git-sync/`（Windowsでは `%APPDATA%\vcc-git-sync\`）に置く。プロジェクトごとの作業状態（ジャーナル、エンジンの排他ロック）は、そのクローンの `.git/vcc-git-sync/` に置く（Gitの追跡対象外）。

### 3.1 認証（M-03 反映）
- 初回のセットアップでForgejoのアクセストークンを受け取り、`git credential approve` に渡してOSの資格情報ストアに保存する。WindowsではGit Credential Manager、macOSでは `osxkeychain` を使う。**アプリ本体はトークンを保存しない**（v0.1どおり）。APIを呼ぶときも `git credential fill` で取り出して使い、使い終わったらメモリから消す。
- 【v0.2】**Git用とAPI用の必要権限を分けて検証する（未検証・M0で検証）**。
  - Git（clone・fetch・push・LFS・独自refの更新）: `write:repository` で足りるかを確認。
  - Forgejo API（リポジトリ一覧、リポジトリ作成 `POST /user/repos`）: `write:repository` だけで足りるか、`read:user` 等が追加で要るかを確認。
  - 足りなければ、権限を最小限だけ足したトークンにする。オンボーディング（M4）までAPIは使わないので、M1〜M3は `write:repository` 単体で動く想定。
  - 【v0.3】M3の一覧（§10A.3）で「サーバーにだけあるリポジトリ」を表示するため、APIの**読み取り**（リポジトリ一覧と `.vcc-git-sync/project.json` の取得）はM3から使う。リポジトリ作成（書き込み）はM4のまま。APIを読めない権限なら、M3では一覧②を出さずに①だけで動かす。
- 【2026-12-02】**暗号化されていない `http://` のサーバー**: トークンを送るのは、`https://` か、ホストが LAN・VPN の中のアドレスや名前に見える `http://`、または利用者がそのサーバーに限って許可した `http://` だけ（§22 の 2026-12-02「HTTP のサーバーとトークン」）。
- 【v0.2】**トークンの露出防止**: URLにトークンを埋め込まない（`https://user:token@...` 形式は禁止）。ログ、診断出力、エラーメッセージ、子プロセスのコマンドライン引数にトークンを出さない。ログ出力時に `Authorization:` ヘッダーとURLのユーザー情報部分を伏字にするフィルタを必ず通す（自動テストで確認）。

### 3.2 インストールID（C-03）
- アプリを初めて起動したとき、**インストール単位のUUID（v4）**を生成し、`~/.vcc-git-sync/install_id` に保存する。ロックの所有者はこのUUIDで識別する。ホスト名は表示用にだけ使う（同名PCや改名で取り違えないため）。
- このファイルはPC間で同期しない。別のPCにコピーしない（コピーすると2台が同じ所有者になる）。

### 3.3 設定ファイル案（`config.toml`）

```toml
[server]
url = "https://forgejo.example.test/"
owner = "alice"               # Forgejo ユーザー名

[sync]
pull_interval_minutes = 10    # Unity 非起動時のポーリング間隔（ベストエフォート）
push_on_unity_exit = true     # MVPの自動pushはこれだけ（M-01）
# idle_push_minutes = 5       # 【v0.2】M5まで無効。途中pushはMVPに入れない
auto_resolve = true           # pull 後に vrc-get resolve
notify = "errors"             # all / errors / none

[lock]
heartbeat_minutes = 5         # ロックの心拍の間隔
stale_minutes = 30            # これを超えたら「期限切れ疑い」。自動奪取はしない

# 【v0.3追加】ALCOMのプロジェクト一覧（§10A.2）
[alcom]
list_source = "auto"          # auto / manual_only。auto は vrc-get.db →（無ければ）vcc.liteDb の順に読み取り専用で読む（§10A.2）
clone_root = "D:/VRC"         # サーバーにだけあるプロジェクトのclone先の既定（Mac では /Users/.../VRC）

[[project]]
name = "avatar-xxx"
path = "D:/VRC/avatar-xxx"    # Mac では /Users/.../avatar-xxx
remote = "https://forgejo.example.test/alice/avatar-xxx.git"
branch = "main"
enabled = true                # 【v0.3】一覧の同期スイッチ。false でも remote 等は残す
source = "alcom"              # 【v0.3】alcom（ALCOMの一覧から） / manual（手動追加・アプリでclone）
project_id = "<UUIDv4>"       # 【v0.3】リポジトリ内 .vcc-git-sync/project.json と同じ値。未取り込みなら空
```

- マシンごとに違う値はパスだけにする。同じリポジトリかどうかは `remote` で判断する（v0.1どおり）。
- 【v0.3】**設定ファイルに保存するのは「ユーザーの選択」だけ**（スイッチ、パス、出どころ、clone先）。状態（同期中、競合、未送信件数など）は保存せず、起動時に §5.3 の再点検で毎回求め直す。ALCOMの一覧そのものも保存しない（読み込むたびに突き合わせる）。
- 【v0.3】ALCOMの一覧にあって、まだ一度もオンにしていないプロジェクトは、設定ファイルに書かない（一覧には表示する）。一度オンにしたものは、オフにしても項目を残す。
- 【v0.3】リポジトリ内に置く `.vcc-git-sync/project.json`（追跡対象）の形式: `{"v":1,"project_id":"<UUIDv4>","created_by":"<host>","created_at":"<UTC>"}`。サーバー上の同期用リポジトリの判別と、ローカルとの対応付け（§10A.2）に使う。

---

## 4. 状態モデルと状態遷移

### 4.1 【v0.2変更】状態は「複数の軸の組み合わせ」で持つ（H-03、【v0.4】Git軸をフラグ化）

1つの状態変数にまとめると「Dirtyかつ Offline かつ Locked」のような組み合わせを表せない。内部では次の軸を別々に持ち、表示用の状態はそこから導く。

| 軸 | 値 |
|---|---|
| Git【v0.4改】 | **独立したフラグと件数の組で持つ**（列挙型1つにしない）：`dirty: bool`（未コミット変更あり）、`ahead: u32`（未送信コミット数）、`behind: u32`（未取得コミット数。最後のfetch時点）、`op_in_progress: Option<種類>`（merge・rebase途中、`index.lock` 残り等）、`head_on_main: bool`。導出：`Clean` = `!dirty && ahead==0 && behind==0 && op_in_progress==None`、`Diverged` = `ahead>0 && behind>0`。例：「未コミット変更あり かつ 未送信2件」= `dirty=true, ahead=2` |
| 復元 | `Complete` / `LfsIncomplete` / `ResolvePending` / `ResolveFailed` |
| Unity | `Closed` / `OpenSynced`（事前同期して起動） / `OpenUnsynced`（事前同期なしで起動・同期途中で起動） / `CrashSuspected`（lockfileだけ残っている） |
| 通信 | `Online` / `Offline` |
| ロック | `Free` / `Mine` / `Other` / `StaleSuspected`（他PCの心拍が途絶） / `Lost`（自分のはずが他に変わった・消えた） / `Unknown`（確認できない） |
| エンジン | `Idle` / `Busy(<操作名>)` / `Paused(<理由>)`（競合・要対応・【v0.3】フォルダなし で自動同期を止めている） |
| 【v0.3追加】登録 | `Unmanaged`（ローカルのみ・一度もオンにしていない） / `Onboarding(<手順>)`（取り込み・clone中） / 【v0.4】`OnboardingPartial(<完了済み手順>)`（取り込みが途中で失敗・中断。ローカルにファイルが作られている） / `Enabled`（スイッチオン） / `Disabled`（スイッチオフ・リポジトリ化済み） / `RemoteOnly`（サーバーにだけある） / `Missing`（設定にあるがフォルダが無い） |
| 【v0.3追加】出どころ | `InAlcom`（ALCOMの一覧にある） / `ManualOnly`（手動追加・アプリでclone、ALCOM未登録） / `NotInAlcom`（以前はALCOMにあったが一覧から消えた） / `AlcomUnreadable`（一覧を読めない。表示用） |

- 【v0.4】以下の各表で `Dirty`・`Ahead`・`Behind`・`Diverged`・`OpInProgress` と書いたものは、上のフラグから導いた条件を指す（同時に複数が真になり得る）。表示は §4.2 の優先順で1つを大きく出し、ほかは詳細に並べる（例：「未送信2件・未コミット変更あり」）。
- 【v0.3】登録が `Enabled` 以外のプロジェクトでは、エンジンは自動操作（fetch・pull・commit・push・心拍）を一切しない。【v0.4】例外は、同期オフ時に通信断で解放できなかったロックの**条件付き解放の再試行だけ**（§10A.5）。`Disabled` の行の状態表示は、ローカルで読める情報（`git status`、未送信件数）だけから作り、ネットワークにはアクセスしない。`RemoteOnly` はサーバーの一覧から作る。

### 4.2 表示用の状態（トレイ）

上から優先して1つだけ大きく表示し、詳細画面ですべての軸を見せる。

| 表示状態 | 条件（概略） | 意味・ユーザーへの表示例 |
|---|---|---|
| Error | エンジン `Paused(エラー)`、Git `OpInProgress` 等 | 手動対応が必要。「同期を止めました：理由…」 |
| Conflict | Git `Diverged` かつ 退避済み | 「両方のPCに別々の変更があります。退避先：…」 |
| LockLost | ロック `Lost` | 「別PCが使用を引き継ぎました。このPCの変更は送信していません」 |
| Locked | ロック `Other` / `StaleSuspected` | 「MacBookで使用中（12分前から）」／「MacBookの応答が35分途絶えています」 |
| Resolving | エンジン `Busy(resolve)` | VPMパッケージを復元中 |
| PullRequired | Git `Behind` | リモートに未取得の変更あり（Unityを開く前に同期が必要） |
| PendingPush | Git `Ahead` | 未送信 N 件（オフラインなら「オフライン・未送信 N 件」） |
| Dirty | Git `Dirty` | 未コミットの変更あり |
| LockUnknown | ロック `Unknown` | ロック状態を確認できない（自動pushを止めている） |
| Offline | 通信 `Offline` | サーバーに接続できない |
| Synced | Git `Clean`、復元 `Complete`、通信 `Online`、ロック `Free`/`Mine` | 同期済み（I-6：復元が未完なら絶対に出さない） |

【v0.3追加】プロジェクト一覧（§10A.3）の行では、登録軸に応じて次を優先して表示する（トレイの全体表示には、同期オンのプロジェクトだけを集計する）。

| 表示状態 | 条件 | 表示例 |
|---|---|---|
| FolderMissing | 登録 `Missing` | 「フォルダが見つかりません」 |
| Onboarding | 登録 `Onboarding` | 「取り込み中：LFS送信 45%」 |
| SyncOff | 登録 `Disabled` | 「同期オフ」（未送信があれば「同期オフ・未送信 N 件」） |
| NotManaged | 登録 `Unmanaged` | オンにできる行だけ「未同期（スイッチで開始）」。オンにできない行は「未同期（このままではオンにできません）」。理由は `switch_reason` |
| Available | 登録 `RemoteOnly` | 「サーバーにあります（MacBook・2日前）」 |
| （上表） | 登録 `Enabled` | v0.2 の表示状態 |

### 4.3 状態遷移図

```mermaid
stateDiagram-v2
    [*] --> Recovering : アプリ起動
    Recovering --> Idle : ジャーナル・Git状態の再点検OK
    Recovering --> Error : 操作途中の状態を検出（自動修復しない）

    state "Idle（Unity閉）" as Idle
    Idle --> Preflight : ポーリング / 「同期してUnityを起動」
    Preflight --> Offline : 接続失敗
    Preflight --> Error : Git操作中・ディスク不足など
    Preflight --> LocalCommit : 未コミット変更あり（H-01）
    LocalCommit --> Preflight : ローカルでcommit済み
    Preflight --> Pulling : Behind かつ fast-forward可
    Preflight --> ConflictSave : Diverged
    Preflight --> Ready : Clean かつ最新
    Preflight --> PushQueue : Ahead（未送信あり）

    Pulling --> LfsFetch
    LfsFetch --> LfsCheckout : 【v0.4】ダウンロードと書き出しを分離
    LfsCheckout --> LfsVerify : 【v0.4】復元完了の検証（§7.1）
    LfsVerify --> Resolving
    LfsFetch --> RestoreIncomplete : LFS取得失敗
    LfsVerify --> RestoreIncomplete : 実体の欠落・不一致
    Resolving --> Ready
    Resolving --> RestoreIncomplete : resolve失敗
    LfsCheckout --> UnsyncedOpen : 実行中にUnity起動を検知（書き出し完了後に停止）
    Resolving --> UnsyncedOpen : 実行中にUnity起動を検知（resolve完了後に停止）
    RestoreIncomplete --> Preflight : 再試行
    Pulling --> UnsyncedOpen : 同期中にUnity起動を検知（以降の手順を中止）
    LfsFetch --> UnsyncedOpen : 同期中にUnity起動を検知（ダウンロードは中断）

    Ready --> LockAcquire : 起動ランチャー経由
    Ready --> Idle : ポーリングのみ
    LockAcquire --> EditingMine : ロック取得 → Unity起動
    LockAcquire --> LockedByOther : 他PCが所有
    LockAcquire --> StaleSuspected : 他PCの心拍が途絶
    StaleSuspected --> LockAcquire : ユーザーが明示的に奪取
    LockedByOther --> Idle : 起動しない
    LockedByOther --> UnsyncedOpen : ユーザーが承知のうえで起動

    Idle --> UnsyncedOpen : ALCOM / Hub から直接起動を検知
    Offline --> UnsyncedOpen : オフラインで起動（ユーザー選択）
    RestoreIncomplete --> UnsyncedOpen : 古い・不完全な状態で起動（ユーザー選択）

    state "Editing（自PCがロック所有）" as EditingMine
    EditingMine --> LockLost : 心拍で他PCの所有を検知
    EditingMine --> ExitCommit : Unity終了
    UnsyncedOpen --> ExitCommit : Unity終了（同期途中起動なら要確認へ）
    UnsyncedOpen --> Error : 同期途中で起動していた → Unity終了後に要確認
    LockLost --> ExitCommitLocal : Unity終了（ローカルcommitのみ）

    ExitCommit --> PushQueue
    PushQueue --> Pushing : ロック所有を再確認できた
    PushQueue --> Offline : 接続失敗（ローカル保持・後で再試行）
    PushQueue --> LockUnknownS : 所有権を確認できない
    Pushing --> Idle : 成功 → ロック解放
    Pushing --> ConflictSave : non-fast-forward で拒否
    Pushing --> PushQueue : LFS送信失敗・通信断（再試行）
    LockUnknownS --> PushQueue : 再接続

    ExitCommitLocal --> Paused
    ConflictSave --> Conflict : ローカルに退避ブランチ作成（接続できればpush）
    Conflict --> Paused
    Offline --> Preflight : 再接続（バックオフ）

    state "Paused（自動同期停止）" as Paused
    Paused --> Preflight : ユーザーが復帰操作（§6.5）
    Error --> Preflight : ユーザーが原因を解消して「再点検」
```

**【v0.3追加】登録軸の遷移（プロジェクトごとの同期スイッチ、§10A）**。上の図は登録が `Enabled` のときだけ動く。

```mermaid
stateDiagram-v2
    [*] --> Unmanaged : ALCOMの一覧・手動追加で発見
    [*] --> RemoteOnly : サーバーの一覧で発見
    Unmanaged --> Onboarding : スイッチON（サーバーに無い→作成・初回push §10A.4 A）
    Unmanaged --> Unmanaged : スイッチON→同名リポジトリがあり対応付け不可→「やめる」（§10A.4 B）
    RemoteOnly --> Onboarding : スイッチON（clone・LFS・resolve §10A.4 C）
    Onboarding --> Enabled : 完了（復元 Complete）
    Onboarding --> Unmanaged : 検査NG・キャンセル（ファイル作成前。ローカルは変更前のまま）
    Onboarding --> OnboardingPartial : 【v0.4】ファイル作成・リポジトリ作成後に失敗／キャンセル（自動ロールバックしない）
    OnboardingPartial --> Onboarding : 再試行（完了済みの手順は確認して飛ばす §10A.4 A）
    OnboardingPartial --> Unmanaged : 「取り込みをやめる」（作成済みのファイル・空リポジトリは残す。一覧を表示）
    Enabled --> Disabled : スイッチOFF（Unity閉・Idle時のみ。未送信はローカルに保持、ロックはCASで解放 §10A.5）
    Disabled --> Resuming : スイッチON
    Resuming --> Enabled : ジャーナル再点検＋事前検査＋fetch、分岐なし
    Resuming --> ConflictSaveR : 履歴が分岐（§6.4 の競合退避へ。登録は Enabled、エンジンは Paused）
    ConflictSaveR --> Enabled
    Enabled --> Missing : フォルダが見つからない
    Disabled --> Missing : フォルダが見つからない
    Missing --> Enabled : 新しい場所を指定（remote/project_id 一致）
    Missing --> [*] : 一覧から外す（設定の項目だけ削除）
```

### 4.4 Unityの検知（v0.1どおり＋追記）
- **ファイル**: Unityは編集中、プロジェクト内に `Temp/UnityLockfile` を作る。Windowsではこのファイルが排他ロックされているので、開けるかどうかで判定できる。macOSでは、異常終了するとファイルが残ることがある。
- **プロセス**: Windowsでは `Unity.exe`、macOSでは `Unity.app/Contents/MacOS/Unity` を探し、コマンドライン引数の `-projectPath` を見て、どのプロジェクトを開いているかを特定する。Rustでは `sysinfo` クレートで取れる。【実装メモ】今回の実装は依存を増やさず、外部コマンド（Windows は PowerShell の `Get-CimInstance Win32_Process`、macOS / Linux は `ps -axww -o pid=,args=`）で一覧を取る（`crates/core/src/unity.rs`）。「開いている」は lockfile がある、またはプロセスが見つかった場合で、一覧の取得失敗は「不明」として lockfile だけで判定する。lockfile だけ残り Unity がいない状態は 30 秒後に `unity-crash-suspected` として止めたまま通知する（ツールは lockfile を消さない）。一覧は PC 単位でキャッシュし（待機中 30 秒、実行中の監視 2 秒、各ステップ直前は都度）、失敗後は 60 秒待つ。
- 判定: プロセスがある、または（Windowsで）lockfileが排他ロックされていれば「開いている」とする。プロセスがなくlockfileだけが残っている場合は `CrashSuspected` として扱う。
- 監視の間隔は2〜5秒のポーリングで十分。
- 【v0.2】**pull・LFS取得・resolve の各ステップの直前に、必ずUnityの検知をやり直す**（I-3）。ポーリングの結果を使い回さない。
- 【v0.4】**確認と実行の間の競合（I-3の保証範囲）**: 直前に確認しても、その直後に外部（ALCOM・Unity Hub）からUnityが起動される可能性は残る。そこで次の3段で扱う。
  1. **開始前の確認**: 各ステップの直前に再検知し、開いていれば開始しない。
  2. **実行中の監視**: 同期操作の実行中も、Unity監視は2秒間隔で動かし続け、起動を検知したらプロジェクトに「同期途中で起動」の印を付ける（ジャーナルにも記録）。
  3. **中断の区分**: 次の表に従う。

  | 手順 | 中断 | 理由・扱い |
  |---|---|---|
  | fetch、`git lfs fetch`（オブジェクトのダウンロードのみ） | **中断できる**（子プロセスを終了） | 作業ツリーに触れない。`.git` 内の一時ファイルは次回の実行で再利用・破棄される |
  | `git merge --ff-only`（作業ツリーの更新）、`git lfs checkout`（実体の書き出し） | **中断しない**（完了を待つ） | 途中で止めると作業ツリーが中途半端になるため。完了後に以降の手順を止める |
  | `vrc-get resolve` | **中断しない** | パッケージの展開途中で止めると `Packages/` が壊れ得るため。完了後に止める |
  | commit、`main` へのpush、ロックのCAS | **中断しない** | 短時間で、途中終了のほうが状態を予測しにくい |
  | 未着手の後続手順 | 実行しない | 印が付いたら開始しない |

  4. **同期途中で開かれたときの復旧**: 印の付いたプロジェクトは `OpenUnsynced`（同期途中）になる。Unity終了後は**自動commitしない**。§5.2 の事前検査をやり直し、`git status` の差分を表示したうえで、ユーザーに「同期をやり直す」（未完了だった LFS checkout・resolve を再実行。どちらも冪等）か、「この状態を変更として記録する」（通常のローカルcommit）を選ばせる。Unityの `Library` の再インポートが必要になる場合がある旨を表示する（§9、§21）。
- 【v0.2】`-projectPath` のパス比較は、正規化（大文字小文字・区切り文字・macOSのUnicode正規化・シンボリックリンク解決）してから行う。
- 【追記（2026-12-04）】ファイル監視の知らせのパスも同じ考え方で、登録したパスと、そのシンボリックリンクを解決した実際のパスの両方で比べる（macOS の FSEvents は実際のパスで知らせるため。`/var/...` で登録したプロジェクトの知らせが `/private/var/...` で届いて捨てられ、送信が定期の取得まで遅れていた）。Windows は監視したフォルダの下のパスで知らせるので、登録したパスだけで比べる。

---

## 5. 実行制御

### 5.1 【v0.2追加】プロジェクト単位の直列実行（H-02）

- プロジェクトごとに**操作ワーカーを1つだけ**持ち、fetch・pull・LFS取得・resolve・commit・push・ロック操作はすべてそのキューを通して直列に実行する。
- 同じ種類の要求がキューに溜まったら1つにまとめる（例：再接続イベントやポーリングが10回来ても fetch は1回）。
- **プロセスをまたぐ排他**: `.git/vcc-git-sync/engine.lock` をOSのファイルロック（Rustの `fd-lock` 等）で保持する。M1のCLIとM3の常駐アプリが同時に同じプロジェクトを操作しないようにするため。取れなければ「別の同期処理が実行中」として何もしない。
- 心拍（ロック更新）もこのキューに入れる。ただし長いLFS転送の最中に心拍が遅れないよう、**ロック操作だけは優先レーン**にする（同じワーカー内で、Git本体の操作と同時には走らせないが、転送の合間に割り込める）。LFS転送中に心拍が送れない場合は、転送を中断しない（§6.3で `stale_minutes` を心拍間隔より十分長くしている）。
- 複数プロジェクトの同時転送は、MVPでは1件までにする（回線とディスクの負荷を予測しやすくするため）。

**トレードオフ**: 並行実行より遅くなるが、2台・個人利用では体感差は小さい。競合状態のバグを根本からなくせる利点のほうが大きい。

### 5.2 【v0.2追加】事前検査（H-01）

pull・commit・push の前に、毎回次を検査する。どれか1つでも安全と判定できなければ、その操作をしない。

| 検査 | 方法 | NGのときの動作 |
|---|---|---|
| Git操作の途中ではない | `.git/` の `MERGE_HEAD`、`rebase-merge/`、`rebase-apply/`、`CHERRY_PICK_HEAD`、`REVERT_HEAD`、`index.lock` | Error。自動で削除・中断しない（ユーザーが手で操作していた可能性があるため） |
| 未コミット変更 | `git status --porcelain=v2 --branch -uall` | §7 の「ローカルcommit」へ（pullの前にまず確定させる） |
| 未送信コミット・分岐 | `git rev-list --left-right --count origin/main...main`（fetch後） | Ahead→push待ち、Diverged→競合退避 |
| HEADが `main` 上 | `git symbolic-ref HEAD` | 別ブランチ・detachedならError（ユーザー操作中とみなす） |
| Unityが閉じている | §4.4 | 開いていればpull・resolveをしない |
| 関連プロセス | ALCOM・vrc-get が起動中か | MVPでは**警告のみ**（記録して続行）。ALCOMは常時開いていることが多く、止めると不便すぎるため。resolve直後に `git status` を取り直して変化を確認する |
| ディスク空き | 取得予定のLFSサイズ＋余裕（例：2GB） | 不足ならError |
| 前回操作の残り | 操作ジャーナル（§5.3） | 再点検してから続行 |

### 5.3 【v0.2追加】操作ジャーナルと異常終了からの復帰（I-8）

- 複数ステップの操作（同期・起動前同期・終了時commit/push・競合退避）を始める前に、`.git/vcc-git-sync/journal.json` に「操作名、開始時刻、現在のステップ、実行前の `HEAD` と `origin/main` のOID、ロックの想定値」を書く。ステップが進むたびに更新し、完了したら消す。
- アプリ起動時（`Recovering`）に、ジャーナルが残っていれば次を行う。
  1. §5.2 の事前検査をやり直す。
  2. ジャーナルの各ステップを**冪等に再判定**する。例：「push途中」ならfetchして、リモートの `main` が自分のコミットを含むかで成功／未完を判定する。「ロック取得途中」なら `ls-remote` で自分のUUIDかを確かめる。
  3. Git操作の途中状態（`index.lock` 等）が残っていれば、自動では直さずErrorにする。`index.lock` については、Gitのプロセスが存在しないことを確認したうえで「削除してよいか」をユーザーに聞く。
- 送信待ちの退避ブランチ（§6.4）もジャーナルに記録し、再起動後に送信を再開する。

---

## 6. コンフリクト・ロック戦略

### 6.1 方針（v0.1の推奨「B＋A」を維持し、詳細を補強）

| 案 | 仕組み | 長所 | 短所 |
|---|---|---|---|
| A. ロックなし＋競合ブランチに退避 | fast-forwardできなければ退避ブランチを作って通知 | 実装が最小。サーバーの機能に依存しない | 二重編集そのものは防げない |
| B. プロジェクト単位のロックをGitのrefで持つ | 独自refに所有者情報を書いたコミットを条件付き更新 | 追加サーバー不要。相手のPCからも見える | Unityの起動そのものは止められない。オフラインでは取れない |
| C. Git LFSのファイルロック | `lockable` と `git lfs lock` | ファイル単位 | 読み取り専用化がUnityの保存とぶつかる |

**推奨: B（協調的な排他）＋ A（安全網）**。ただし v0.2 では次のように位置づけを明確にする（C-03）。
- **ロックは「協調的な排他」にすぎない。** ロックの確認と `main` へのpushは別コマンドなので不可分ではなく、確認直後に所有者が変わる競合は原理的に残る。
- **最終的な履歴保護は「`main` への non-fast-forward push をサーバーが拒否すること」で担保する。** 非forceのpushである限り、他PCのコミットを上書きすることはない。ロックは「競合をなるべく起こさない」ため、non-ffの拒否は「起きても失わない」ため、と役割を分ける。
- Cは将来、巨大なシーンだけに使う候補にする（v0.1どおり）。

### 6.2 【v0.2変更】ロックrefの仕様（C-03）

- ref名: `refs/vcc-git-sync/lock`（独自の名前空間）。
  - **未検証（M0で検証）**: Forgejo 15.0.11 が `refs/heads/`・`refs/tags/` 以外の独自refの作成・更新・削除を受け付けるか。受け付けない場合の代替は `refs/heads/vcc-git-sync/lock`（ブランチとして見えるが動作は同じ）。
- 中身: 空のツリーを持つコミット。メッセージにJSONで次を書く。
  ```json
  {"v":1,"owner":"<install_id UUID>","host":"pc-a","session":"<UUIDv4>",
   "acquired_at":"2026-11-04T08:00:00Z","heartbeat_at":"2026-11-04T08:05:00Z","app":"0.1.0"}
  ```
  （時刻はUTCで保存し、表示時にJSTへ変換する）
- **取得方法は通常のfetch設定に依存しない**。所有者の確認は `git ls-remote origin refs/vcc-git-sync/lock` でOIDを読み、中身が必要なときだけ `git fetch origin +refs/vcc-git-sync/lock:refs/vcc-git-sync-remote/lock` で明示的に取る。
- **すべての書き込みは条件付きref更新（compare-and-swap）**で行う。

| 操作 | コマンド（概略） | 条件 |
|---|---|---|
| 取得 | `git push --force-with-lease=refs/vcc-git-sync/lock: origin <新commit>:refs/vcc-git-sync/lock` | refが**存在しない**こと（leaseの期待値が空） |
| 心拍（更新） | `git push --force-with-lease=refs/vcc-git-sync/lock:<自分が最後に書いたOID> origin <新commit>:refs/vcc-git-sync/lock` | 自分が最後に書いた値のままであること |
| 解放 | `git push --force-with-lease=refs/vcc-git-sync/lock:<自分のOID> origin :refs/vcc-git-sync/lock` | 同上 |
| 奪取（ユーザー操作のみ） | `git push --force-with-lease=refs/vcc-git-sync/lock:<観測した他PCのOID> origin <新commit>:refs/vcc-git-sync/lock` | ユーザーが見た時点の値のままであること |

- **未検証（M0で検証）**: Forgejo 15.0.11 で `--force-with-lease`（期待値が空＝存在しないこと、を含む）が上表どおりに拒否・成功するか。サーバー側（receive-pack）で旧値の照合が行われ、2台が同時に取得しようとしても片方だけが成功することを、実機で確認する。
- ロックrefへの更新は性質上「force」になるが、これは `main` ではないので I-2 には反しない。`main` には `--force` も `--force-with-lease` も**使わない**。

### 6.3 【v0.2変更】所有権の確認と期限切れ（C-03）

- **心拍**: Unityを開いている間、`heartbeat_minutes`（5分）ごとに更新する。
- **push直前の再確認**: `main` へのpushの直前に必ず `ls-remote` でロックのOIDを読み、「自分が最後に書いたOID」と一致する場合だけpushする。
  - 一致 → push（非force）。
  - 別の値・消えている → ロック `Lost`。自動pushを止め、ローカルcommitだけ残す。
  - 読めない（通信断） → ロック `Unknown`。自動pushを止める（I-4）。
- **心拍で他PCの所有を検知した場合**（CASが失敗し、中身が他のUUID）: ロック `Lost`。**このPCの自動pushを止める**。Unityは止められないので、「このPCの変更は送信されません。Unityを閉じたら対応を選んでください」と通知する。自分で取り返す（再奪取）ことはしない。
- **期限切れ**: 相手の `heartbeat_at` から `stale_minutes`（30分）を超えたら「**期限切れ疑い（StaleSuspected）**」として表示するだけにする。**自動では奪取しない。** 通信断や MacBook のスリープで心拍が止まっているだけで、相手のUnityは開いたままかもしれないため。
- **奪取はユーザーの明示操作のみ**: 「MacBookの応答が35分途絶えています。MacBookでUnityを閉じたことを確認できる場合だけ、使用を引き継いでください」と表示し、ボタンで奪取する。奪取の前に `main` をfetchして最新化する。
- **Unity終了時（ロック所有中）**: commit → push → ロック解放、の順。pushに失敗したときはロックを**解放しない**（未送信の変更があることを相手に示すため）。【v0.4】ただしこれは**同期オン中の再試行期間に限った一時的な保持**で、無期限には保持しない。一覧の「詳細」に「ロックを解放（未送信はこのPCに保持）」を置き、同期をオフにしたとき（§10A.5）と同じ手順で、ユーザーがいつでも解放できる。
- **Unityを開いていないときのpush**（オフライン中に溜まった未送信など）: 一時的にロックを取得 → push → 解放、とする。ロックが他PCにある間は送らない（相手の作業中に `main` を進めると、相手の終了時に競合になるため）。
- 【追記（2026-12-05）】ロック取得後に `main` を再 fetch して分岐・先行を確かめ直してから送り、`main` の push が non-fast-forward で拒否された場合もエラー通知にせず再 fetch・一時ロック解放のうえ `behind` として通常の pull・自動マージ・競合退避へ進める。Unity が閉じている間の一時送信ロック（セッションロックおよび終了直後の引き継ぎ中を除く）は、`behind`・競合停止へ進むときも通常の送信後解放（オフライン時は解放待ち記録）で解放する。競合で一時停止している間に解放待ちが残った場合は、Unity が閉じていれば定期の確かめ直しのたびに解放を再試行する。

- 【v0.4】**未送信の有無とロックは別に管理する**。未送信はGit軸の `ahead`（ローカルの事実）で表し、ロックは「いま誰が編集中か」だけを表す。未送信を相手に知らせるためにロックを使い続けない。未送信のまま解放した後に相手が `main` を進めた場合は、こちらの同期再開時に分岐として §6.4 の競合退避に入る（データは失われない）。
- 【v0.4】「意図的に他PCでの編集を防ぎたい」用途（使用予約など）は、同期スイッチやロックの副作用では実現しない。必要になれば別機能として検討する（MVP外、§17）。

【2026-12-04】**セッションロック**（実装）。ロックrefとCASの書き込みは §6.2 のものをそのまま使い、「誰が解放するか」だけが一時ロックと違う。
- **取る時**: 常駐アプリ（`ProjectSyncer`）は Unity が閉→開になったときに取る（`Engine::acquire_session_lock`）。「同期して Unity を起動」は pull より前に取る（§10.1）。ロックファイルだけが残っている間（`LockfileOnly`）も、異常終了の疑い（30秒）までは開いているものとして扱い、取る。
- **心拍**: 開いている間、`heartbeat`（既定5分、テストで短縮可）ごとに、自分が最後に書いたOIDに対するCASで更新する（`heartbeat_session_lock`）。異常終了の疑いになったら心拍は送らない（相手から見て期限切れ疑いになる）。通信断は何も変えずに次の間隔で再試行する。
- **他PCが持っていた**（開いたとき `locked` / `stale-suspected`）: 一覧の行に相手のPC名・最後の心拍・期限切れ疑いかを出し（`ProjectStatus` の `lock_owner`・`lock_heartbeat_at`・`lock_stale`）、ロック通知を1回出す。Unity を閉じたらローカルcommitだけを作り（`switch_off_commit`）、自動では送らない。相手のロックが外れたら（再試行間隔ごとに `ls-remote` で確かめる）、ふだんの同期で送る。分岐していれば §6.4。
- **失った**（心拍のCASが失敗し、他PCのもの・消えている）: `session_lock_lost` を `state.json` に記録し、通知を1回出す。閉じたらローカルcommitだけ。アプリを再起動しても止めたまま。利用者が確かめた操作（`AppService::acknowledge_lock_lost`）でだけ再開する。取り返しはしない。
- **オフライン**（開いたときに読めない）: ロックは不明（行の `phase` は `lock-unknown`）として、Unity は止めない。閉じたらふだんの同期（push直前の確認は I-4 のとおり）。
- **閉じた時**: 送るものがあればセッションロックを一時ロックに戻し（`end_session_lock`）、次のpushが送ってから解放する。送るものが無い・競合で止まっているときは、その場で解放する（`release_session_lock`）。
- **起動したのに Unity が開かなかった**ロック（エディタが起動直後に落ちた、アプリを再起動した）は、Unity が閉じたまま `launch_grace`（既定120秒）が過ぎたら一時ロックに戻し、次のpushが解放する。
- **奪取**は `Engine::takeover_stale_lock(observed_oid)` / `AppService::takeover_lock` だけ。利用者に見せたOIDに対するCASで、相手の心拍が `stale_after_ms` を超えているときに限る。生きているロック・変わったロック・読めないロックは何も書かずに断る。`main` は送らない。

**トレードオフ**: 自動奪取をやめたので、相手PCが本当に落ちたときはユーザーの操作が1回増える。代わりに「スリープ中のMacBookの作業を、Windowsが知らずに上書きする」事故を防げる。2台・個人利用では、この1手間は許容範囲と判断した。

### 6.4 【v0.2変更】競合時の退避（C-02）

**競合の定義**: fetch後に、ローカル `main` とリモート `main` の両方に、相手にないコミットがある状態（`Diverged`）。push時の non-fast-forward 拒否、起動前同期、ポーリングのいずれかで検出する。

**手順（この順で行い、途中で失敗したらそこで止める）**
1. **未コミット変更を保全する**: 作業ツリーに変更があれば、ローカルの `main` に通常の自動commitとして確定する（`auto: conflict-save <host> <時刻>`）。作業ツリーのファイルには触れない（ブランチの切り替えもしない）。
2. **一意な退避ブランチをローカルに作る**: `git branch vcc-git-sync/conflict/<install_idの先頭8桁>/<UTC時刻 YYYYMMDDTHHMMSSZ>-<短縮OID> main`。既存の名前と重なったら連番を付ける。
3. **接続できればリモートにpushする**: `git push --force-with-lease=refs/heads/<退避ブランチ>: origin <退避ブランチ>`（新規作成のみ。既存のブランチは上書きしない）。
   - 接続できなければ、ローカルへの退避だけで完了とし、送信待ちとしてジャーナルに記録する。再接続したら自動で送る（これは `main` ではないのでロック不要）。
4. **自動同期を一時停止する**: そのプロジェクトのエンジンを `Paused(競合)` にする。ポーリング、自動pull、自動pushを止める。ローカルの `main` は分岐したまま残す（`reset` しない）。
5. **通知する**: 「Windows と MacBook の両方に別々の変更があります。このPCの変更は `vcc-git-sync/conflict/...` に退避しました（送信済み／未送信）。相手の変更：<相手の最後のコミットの時刻とホスト>」。
6. もう一方のPCは、fetch時にリモートに新しい退避ブランチがあることを検知したら「相手のPCで競合が起き、退避されています」と通知する（同期は止めない）。【2026-12-04 実装】同期済みで終わった周のあと、定期取得の間隔ごとに `ls-remote origin refs/heads/vcc-git-sync/conflict/*` で見る（`Engine::peer_conflicts`）。自分の install_id の先頭8桁のものは除く。見たブランチは `.git/vcc-git-sync/seen_peer_conflicts.json` に記録し、**初めて見るとき**（新しいクローン・アプリの更新後）は、あるものを記録するだけで通知しない。新しく現れ、`main` に含まれていないものを1回だけ `peer-conflict` 通知にする（`key` はブランチ名。例「相手の PC（MacBook）で競合が起き、変更は退避されています。相手の PC で解決すると、ここにも届きます。この PC では何もしなくて大丈夫です。」）。ブランチの中身は `refs/vcc-git-sync-remote/conflict/…`（ブランチではない専用の場所）に取得して、PC名とmainに含まれるかを読む。通知したブランチが `main` に含まれる（相手が解決した）か消えたら、通知を取り下げる（`Tick::retract` → `AppService` の通知の記録から消す）。

**安全な自動マージ（2026-12-04）**: 手順3の後（退避ブランチを**サーバーに送れた**後）、次をすべて満たすときだけ、両方の変更を自動でまとめる（`EngineOptions::auto_merge`、既定オン）。
- Unity が閉じている（エンジンの検知 `auto-merge`）。ロックを使う設定である。作業ツリーに退避後の変更が無い。
- マージベースからの両側の変更（`diff --name-status --no-renames`）について:
  1. 両方が同じパスを変えていない（同じ内容への変更でも数える）。
  2. アセットとその `.meta`（フォルダ `D/…` とフォルダの `D.meta` を含む）を別々のPCが変えていない。
  3. 片方が消したフォルダの中を、もう片方が追加・変更していない。まとめた結果に同じ名前のファイルとフォルダができない。
  4. まとめた結果に、大文字と小文字だけが違うパス（フォルダを含む）が無い。
  5. 両方が新しく追加した `.meta` の GUID が重ならない。
  6. 変わったパスがすべて通常のファイルである（シンボリックリンク・サブモジュールが無い）。
- まとめ方は §6.5 ④ のファイルごとの採用と同じ: 一時インデックスで「このPCの `HEAD` に相手の変更だけを足した」木を作り、`commit-tree -p origin/main -p HEAD`（相手の先端が第1親）、`merge --ff-only` で進め、ロックの下で非forceで送り、LFS と VPM の確認をする。メッセージは `auto: merge <host> <時刻> (+N/-M files) parent <oid>`、履歴では `auto-merge`（`HistoryEntry::auto_merged`、画面では「自動でまとめた」）。結果は `synced`・`auto_merged: true` で、停止も通知もしない。
- **保留**（後でもう一度試す。`state.json` の `auto_merge_retry`）: 退避ブランチがまだ送れていない、Unity が開いている、ロックが確かめられない。常駐アプリは Unity を閉じたとき・停止の再確認ごとに `Engine::retry_auto_merge` を呼ぶ。その間に増えた変更は、まとめる前に新しい退避ブランチへ送る。
- **断る**（規則に反する）: 理由を `messages` に出し（「自動ではまとめませんでした: …」）、従来どおり `paused-conflict`。
- Unity が開いている間に競合になった場合、`Conflict` 通知は Unity を閉じるまで出さない。閉じたら自動マージを試し、まとめられれば何も言わず、まとめられなければ1回だけ通知する。

**しないこと**: 自動の `reset --hard`、rebase、上の規則を外れたマージ、`main` へのforce push、退避ブランチの自動削除。

### 6.5 【v0.2追加】競合からの復帰（C-02）

Unityが閉じていて、作業ツリーがクリーンなときだけ選べる。どちらを選んでも、**両方の変更は履歴に残る**（失われない）。【v0.4】ただし**内容が統合されるわけではない**。採用しなかったPCの変更は最新のファイルには反映されず、退避ブランチ（または履歴）からの取り出しが必要になる。この点を実行前の確認画面で必ず示す（下記）。

| 選択肢 | 動作 | 結果 |
|---|---|---|
| ① 相手（リモート）の状態を採用 | このPCの変更は退避ブランチに保存済みであることを確認してから、`main` をリモートの `main` に合わせる（`git switch main` の状態で `git reset --keep origin/main`。`--keep` は未コミット変更があれば失敗するので安全側） | 相手の状態で続行。このPCの変更は退避ブランチから後で取り出せる |
| ② このPCの状態を採用 | `git commit-tree <退避ブランチ>^{tree} -p origin/main -p <退避ブランチ>` で「中身はこのPC、親は両方」のコミットを作り、`main` をそこへ進めて通常のpushをする（fast-forwardなのでforce不要） | このPCの状態で続行。相手の変更は履歴（`origin/main` 側の親）に残る |
| ③ あとで決める | 何もしない。`Paused` のまま | 自動同期は止まったまま |
| ④ ファイルごとに選ぶ | `sync recover --choose per-file --plan <JSON> --confirm`。マージベースに対する両側の差分からツリーを作り、`git commit-tree <新しいツリー> -p origin/main -p HEAD` のあと fast-forward して非forceで push する（②と同じ2親。force は使わない） | 選んだ中身で続行。採用しない側は退避ブランチ（第2親）と相手の先端（第1親）と LFS に残る |

**【v0.4追加】実行前の確認画面（①②④で必須。確認なしに作業ツリーを切り替えない）**
- **採用するPCと採用しないPC**を名前で示す（例：「採用：MacBook（11/04 08:20 JST の状態）／採用しない：このPC（Windows Desktop、11/04 08:31 JST の状態）」）。
- **このPCのファイルに起きる変更**を一覧表示する。①なら `git diff --name-status HEAD origin/main` の結果を「変更される／削除される／追加（復元）される」に分けて出す。②ならこのPCのファイルは変わらないことを示し、代わりに「相手PCで次回同期したときに変わるファイル」（`git diff --name-status origin/main <退避ブランチ>`）を出す。件数が多いときは先頭と件数を出し、全件はログに保存する。
- 「**両方の変更は自動では統合されません**。採用しない側の変更は、最新のファイルには入りません」と明記する。
- **復旧経路**を示す。採用しない側の状態は、①ならこのPCの退避ブランチ `vcc-git-sync/conflict/...`、②なら復帰コミットの1つ目の親（相手の `main` の先端。OIDを表示し、コミットメッセージにも記録）にある。一覧の「詳細」の「**退避した状態を別フォルダに取り出す**」で、その状態を別フォルダに展開できる（`git worktree add --detach <フォルダ> <ref>` と `git lfs checkout`。プロジェクトのフォルダには触れない）。取り出した別フォルダは同期の対象にしない。
- ユーザーが「内容を確認して実行」を押すまで、`reset --keep` も `commit-tree` も実行しない。

- ①②④は、退避ブランチがリモートに送信済みのときだけ選べる（ローカルにしか無い状態で `main` を動かさない）。オフライン中は③のみ。
- 実行後に§5.2の事前検査をやり直し、`Clean` かつ `origin/main` と一致したら `Paused` を解除して自動同期を再開する。
- ファイルの中の行単位の統合は対象外。④はパス単位で、どちらかの PC のファイル全体を採る。行の中を混ぜるときは、従来どおり「別フォルダに取り出す」で両方を並べ、ユーザーが手で移す（移した結果は通常の変更として同期される）。

**【2026-11-04追加】④ ファイルごとの採用**

競合時はファイル単位で、どちらを採用するかを選ばせる。見せるメタデータは PC、変更日時、コミット、変更種別、サイズなど。UI は M3 のアプリが担当する。土台は M1 の CLI テキストプレビューと、同じ内容の JSON である。エンジンと CLI は、その UI がそのまま読める JSON を出す。競合で止まったとき、`EngineReport.files` の各要素は次の通り。

| フィールド | 内容 |
|---|---|
| `path` | リポジトリ相対パス |
| `conflict` | 両方の結果が違うとき `true`。片側だけの追加・変更・削除は `false` |
| `local` / `remote` | その側に変更が無いときは `null`。あるときは下のオブジェクト |
| `host` | コミット件名 `auto: <host> ...` から取った PC 名。取れなければ空 |
| `kind` | `追加` / `変更` / `削除` |
| `commit` | そのパスを最後に触ったコミット ID |
| `message` | そのコミットの件名 |
| `committed_at` | コミッター日時（ISO-8601） |
| `mtime` | この PC の作業ツリーにファイルが残っていて、削除ではないときだけ。それ以外は `null` |
| `size` | 削除は `null`。LFS ポインタならポインタの `size`。それ以外は blob のサイズ。1024 バイトを超える blob はポインタとみなさない |
| `lfs` | その blob が LFS ポインタなら `true` |

比較の基準は `origin/main` と `HEAD` のマージベース。リネーム検出は使わない（追加と削除のまま出す）。symlink と gitlink は選ばせず、作業ツリーは変えない。

プランは `{"choices":[{"path":"...","take":"local"}]}` か、同じ要素の配列。`take` は `local` か `remote`。`conflict: true` のパスはプランに必須。片側だけのパスは、プランに無ければ変わった側を使う。プランで逆を指定すれば、その片側の変更は採らない（ベースのまま）。`--confirm` が無いときはプランの検査だけ行い、index も作業ツリーも変えない。

ツリーは一時 index（`GIT_INDEX_FILE`）で `read-tree`（マージベース）→ `update-index` → `write-tree` し、本番の index には書かない。その後の2親コミットと非force push は②と同じ。ロックが既定で有効なときは、作業ツリーを動かす前にロックを取り、push 直前にもう一度確認する。ロックを取れなければ作業ツリーは変えない。

**トレードオフ**: ①②③に加え、④でパス単位の選択ができる。ファイルの中の行を混ぜる統合はしない。どの選択でも、採用しない側は履歴と LFS に残る。【v0.4】「履歴に残る＝内容も統合される」と誤解されないよう、確認画面で変わるファイルと復旧経路を必ず見せる。

**終了コード（CLI。実装の `engine_exit_code` と一致）**

phase の終了コードである。Unity 起動中、HEAD が `main` 以外、整合性で commit できない、などの Error は phase ではなく終了コード 1（`Error::Incomplete` だけ 2）である。

| コマンド | 0 | 1 | 2 |
|---|---|---|---|
| `sync status` | 常に 0 | | |
| `sync pull` / `sync push` / `sync resume` | `synced`、`paused-conflict`、`idle`、`no-remote-main`、`behind`、`recorded` | `pending-push`、`offline`、`resolve-failed`、`lfs-incomplete`、`open-unsynced`、`lock-unknown`、`lock-lost`、`lock-ref-unsupported`、`stale-suspected`、`locked`、`release-pending` | `sent-resolve-incomplete` |
| `sync launch` | `ready_to_launch` が true | それ以外。ロックや競合で起動しないときも 1 | 使わない |
| `sync recover` | preview、確認前の `paused-conflict`、確認前の `open-unsynced`、復帰が済んだとき | 上の未完了 phase。ただし確認前の `open-unsynced` は 0 | `sent-resolve-incomplete` |

`paused-conflict` の 0 は、設計どおり止まったという意味で、送信できたという意味ではない。`pending-push` と `resolve-failed` は 1。2 は「`main` への送信は成功し、この PC の resolve は未完了」だけに使う。

`Packages/manifest.json` か `Packages/vpm-manifest.json` が JSON として読めない（壊れている）ときも、送信と取得は Error にしない（2026-12-02）。locked のフォルダがそろっているかを確かめられないので、欠落と同じ扱いにする：`resolve_state` は `packages-unreadable`、push で `main` を送れたら `sent-resolve-incomplete`（`pushed: true`、終了コード 2）、pull は取り込んだうえで `resolve-failed`（終了コード 1）。最後のメッセージは「（送信は済んでいます。）Packages のファイルを読めません（JSON が壊れています）。…詳細: <パーサーの文>」。常駐アプリの通知は、送れた場合は「送信しました（確認が必要です）」、受け取った側（`resolve-failed` かつ `resolve_state == "packages-unreadable"` かつ `merged` が真）は「取得しました（確認が必要です）」（本文に「取得は済んでいます。」を添える）、それ以外は従来の「同期できませんでした」で、vrc-get が無いせいにはしない。UTF-8 の BOM は壊れたものとはみなさず、読む（#36）。

**判断（2026-11-04、実機のあとに安全側で固定）**

- `--no-engine-lock` は取得・心拍・解放をしない。相手のロック、または読めないロックがあるときは、既定で `main` を送らず終了コード 1 にする。抜け道は `--allow-locked-push` だけで、このフラグはエンジンロックがオフのときだけ有効である。警告を出し、push は非 force のまま、相手のロックは消さない。エンジンロックがオンのときは、このフラグを付けても通常の拒否が勝つ。
- 表示するロックは、操作の終わりにリモートを読み直す。ref が無いときは `lock_state: free` と空の oid であり、保存済みの `other` は残さない。
- ②（この PC を採用）はロックを取得しない。相手のロック、または読めないロックがあるときだけ、作業ツリーを動かす前に拒否する。
- bare リポジトリは `git init --bare -b main` が必須。`-b main` が無いと clone の既定が `master` になり、全操作が「HEAD は main ではない」で止まる。メッセージに作り方を出す。
- `--json` はサブコマンドの前でも後でも受け付ける。
- 初回 push が `synced` になったあとの `unpushed` は、送ったあとに数え直して 0 にする。競合で止まった報告には、存在する HEAD と `origin/main` を出す。

### 6.6 サーバー側の保護（2026-12-02 実装）
- Forgejo の `main` にブランチ保護をかけ、アプリに不具合があっても I-2（`main` を force push で上書きしない）がサーバー側で守られるようにする。ロック ref（`refs/vcc-git-sync/lock`）と退避ブランチ（`vcc-git-sync/conflict/…`）には保護をかけない。
- **かける時点**: 取り込み（§10A.4 A）でリポジトリを作った直後、初回送信の前（空のリポジトリにかけても初回送信は通る。`docs/SERVER-RESULTS.md`）。取り込みの再試行でも毎回かけ直し、すでにある規則は成功として扱う。
- **呼ぶ API**: `POST /api/v1/repos/{owner}/{repo}/branch_protections` に `{"rule_name":"main","enable_push":true,"apply_to_admins":true}`。`201` は成功、`403 Branch protection already exist` も成功。通常の（fast-forward の）push は通り、`main` への強制 push と削除はだれにも拒否される（Forgejo 15 の API には、保護されたブランチの強制 push を許す項目が無い）。トークンは `write:repository` で足りる（持ち主として）。
- **かけられなかったとき**（権限が無い、古い Forgejo で API が無い、通信の失敗）: 取り込みは止めない（サーバーの保護は二重の守りで、I-2 はアプリ側の非 force の push が守る）。報告の `warnings` と画面・CLI に「`main` の保護をかけられませんでした（理由）。…サーバーの画面で、`main` への強制 push を禁じる設定（ブランチ保護）をしてください」と出し、手順に `protect-failed` を残す。黙って握りつぶさない。
- **2台目（clone）**: clone の後に `GET …/branch_protections` で確かめ、`main` の規則が無ければかける（自動化の前に作ったリポジトリや、取り込みでかけられなかったリポジトリを、別の PC が加わった時点で守るため。かける内容は1台目と同じで、利用者が選んだ同期の前提そのものなので、確認なしでかける）。確かめられない・かけられないときは、clone は続け、警告を出す。`CloneReport.protection` は `protected`（もとからあった）・`protect`（いまかけた）・`unknown`。
- **フォルダのサーバー**（CLI の `--local-server`、テスト用）: bare リポジトリに `update` フックを置き、`refs/heads/main` の non-fast-forward と削除を拒否する。ほかの ref は通す。すでに別の `update` フックがあれば置き換えずに警告にする。
- Web 画面で利用者が規則を消した場合や、既存の規則の中身（`enable_push` など）が違う場合は直さない（`PATCH` は使わない）。

---

## 7. 【v0.2追加】各操作の前提条件と失敗時の動作

すべての操作は §5.1 のワーカーで直列に実行し、開始前に §5.2 の事前検査を通す。「Unity閉」は直前に再検知した結果を指す。【v0.4】実行中にUnityの起動を検知したときの中断の可否は §4.4 の表に従う。

【v0.4】**ロック条件のフェーズ差**: 下表の「ロック `Mine`」「直前の `ls-remote` でロックが自分のOID」という前提は、ロック機構を実装する **M2 から有効**になる。M1（CLI・ロックなし）では、これらの前提を省略し、`main` への非force pushとサーバーのnon-ff拒否だけで保護する（M1のテストはこの前提で期待結果を書く。§15.1）。

| 操作 | 前提条件 | 実行内容（概略） | 失敗時の動作 |
|---|---|---|---|
| **fetch** | 他の操作が実行中でない | `git fetch --prune origin +refs/heads/main:refs/remotes/origin/main`（明示的なrefspec） | 通信失敗→`Offline`、何も変更しない。バックオフ（1分〜最大30分）で再試行 |
| **ロック確認** | なし（読み取りのみ） | `git ls-remote origin refs/vcc-git-sync/lock`、必要時のみ明示fetch | 失敗→ロック `Unknown`。自動pushを止める |
| **ローカルcommit** | Unity閉（終了直後を含む）、Git操作中でない、HEADが `main`、commit前検査（§8.2）に重大な問題がない | `.gitignore` 管理ブロックを再生成 → `git add -A` → `git commit -m "auto: <host> <時刻> (+N/-M files)"` | 検査NG→commitせずError（ファイルはディスク上にそのまま残る）。commit失敗→Error。ファイルには触れない |
| **pull（fast-forward）** | Unity閉、作業ツリーがクリーン（未コミットは先にcommit済み）、Git操作中でない、ローカル `main` が `origin/main` の祖先、ディスク空き十分 | `GIT_LFS_SKIP_SMUDGE=1 git merge --ff-only origin/main`（LFSの実体取得は次の手順で分けて行い、失敗原因を区別する） | ff不可→§6.4の競合退避。Gitが上書きを拒否→Error（何も変えない）。途中で異常終了→次回起動時にジャーナルから再点検 |
| **LFS取得**【v0.4改】 | pull直後、Unity閉、通信可 | ①`git lfs fetch origin main`（ダウンロードのみ。中断可）→ ②Unity再検知 → `git lfs checkout`（作業ツリーへの書き出し。中断しない）→ ③§7.1 の復元検証 | 復元 `LfsIncomplete`。「同期完了」を出さない（I-6）。再試行。起動ランチャーからは「不完全な状態で起動」を強い警告付きでのみ選べる。`git lfs ls-files` の表示だけで完了と判定しない |
| **VPM resolve** | LFS取得完了、Unity閉、`Packages/*.json` が変わった／`locked` のフォルダが欠けている | `vrc-get resolve -p <path>`。終了後に `git status` を取り直し、追跡ファイルが変わっていないか確認 | 復元 `ResolveFailed`。Gitの状態は戻さない（pull済みのまま）。「not found」なら未登録リポジトリの補完を**確認付きで**提案（M-04）。追跡ファイルが変わったら記録して `Dirty` にする（次回commit対象。M0で発生有無を検証） |
| **LFS送信** | ローカルcommit済み、通信可、ロック `Mine`（一時取得・【v0.4】初回push時の取得を含む。M2以降） | `git lfs push origin main`（Git本体のpushより**前に**明示的に実行） | 失敗→Git本体のpushをしない。原因を「LFS送信失敗」として記録。`PendingPush` で再試行（H-05） |
| **push（main）** | LFS送信成功、直前の `ls-remote` でロックが自分のOID（M2以降）、fetch後にローカル `main` が `origin/main` の子孫（【v0.4】初回pushでは「リモートに `main` が無い」ことを `ls-remote` で確認。§10A.4 A） | `git push origin main:refs/heads/main`（**非force**。`+` も `--force*` も付けない） | non-ff拒否→§6.4。通信断→`PendingPush`、ローカルは保持、ロックは解放しない。所有権を確認できない→pushしない（`LockUnknown`）。認証失敗→Error |
| **ロック取得** | 通信可、ロックrefが存在しない | §6.2 の条件付き作成 | 他PCが所有→`Locked`（起動ランチャーならユーザーに選ばせる）。通信失敗→`Unknown` |
| **心拍** | ロック `Mine` | §6.2 の条件付き更新 | CAS失敗で他UUID→`Lost`、自動push停止。通信失敗→再試行（`Unknown` 表示。Unityは続行） |
| **ロック解放** | push成功、または【v0.4】同期オフ・ユーザーの明示解放（未送信はローカルに保持）。ロック `Mine` | §6.2 の条件付き削除（期待値は自分が最後に書いたOID。他PCのロックは消えない） | CAS失敗（値が他PCのもの）→何もしない（他PCのロックを解除しない）。通信失敗→「解放待ち」としてジャーナルに記録し、接続時に再試行（同期オフ中でもこの再試行だけは行う）。それまでは他PCに `StaleSuspected` と見え、明示操作でのみ奪取できる |
| **ロック奪取** | ユーザーの明示操作、通信可 | §6.2 の条件付き更新（観測値を期待値に） | 値が変わっていた（相手が復帰した等）→失敗として表示し、最新の状態を見せ直す |
| **退避ブランチ送信** | 退避ブランチがローカルにある | §6.4 手順3 | 通信断→送信待ちに残す。同名が既にある→名前を変えて再試行（上書きしない） |
| **【v0.4追加】初回push** | 取り込み手順（§10A.4 A）の中、リポジトリ作成済み、通信可 | ロック取得（M2以降）→ `ls-remote` でリモートの `main` を確認 → LFS送信 → push（非force）→ ロック解放 | §10A.4 A の手順5の表に従う。失敗時はローカルcommitを保持し、`OnboardingPartial` で再試行（既存データは上書きしない） |
| **【v0.4追加】同期再開（オフ→オン）** | 登録 `Disabled`、Unity閉 | ジャーナル再点検 → §5.2 事前検査 → fetch → `ahead`・`behind` で分岐確認 | 分岐→§6.4 の競合退避。`ahead` のみ→通常のpush手順（ロック取得から）。`behind` のみ→通常のpull。通信断→オンにはするが `Offline` で待つ |

- 自動 commit のメッセージの `(+N/-M files)` の `+N` は追加・変更されたファイル数（削除以外）、`-M` は削除されたファイル数である（`git_ops::staged_file_counts`）。内容が変わっただけのファイルも `+N` に含まれる。

**H-05 補足（LFS）**
- `git lfs install` によるpre-pushフックが各クローンで有効かを、M1の起動時点検で確認する（`.git/hooks/pre-push` に `git lfs pre-push` があるか、`git lfs env`）。ただし、フックの有無に頼らず、上表のとおり `git lfs push` を明示的に先に実行する。**未検証（M0で検証）**: フックと明示実行が二重になっても問題ないこと、Forgejo 15.0.11 のLFSでトークン認証による送信・取得ができること。
- commit前に、LFS対象のパターンに一致するのにLFSポインタになっていないファイルがないかを確認する（`git lfs ls-files` と `.gitattributes` の照合。方法の詳細はM0で確定）。

### 7.1 【v0.4追加】LFSの復元完了の判定

`git lfs ls-files` の一覧表示だけでは、実体がすべて正しく取得・書き出しされたとは断定しない。次の**3つすべて**を満たしたときだけ、復元軸を `Complete`（LFS部分）にする。

1. **ローカルのオブジェクトが揃っていて壊れていない**: `git lfs fsck`（ローカルのLFSストアにある、HEADが参照するオブジェクトのハッシュを検証）が成功する。
2. **作業ツリーがポインタのままではない**: HEADのLFS対象ファイル（`git lfs ls-files -l` でOIDとパスを取得）それぞれについて、作業ツリーのファイルがLFSポインタの書式（`version https://git-lfs...` で始まる小さなテキスト）ではなく、サイズがポインタ記載のサイズ（`git lfs ls-files -s`）と一致する。
3. **作業ツリーに差分が出ていない**: LFS対象パスについて `git status --porcelain` に変更が出ない（書き出しの不整合がない）。

- 2のハッシュまで照合するか（大きいファイルでは時間がかかる）は、サイズ照合で足りるかを含めて**未検証（M0で検証）**。`git lfs fsck --pointers` 等のオプションの有無と挙動は、各PCに入る git-lfs のバージョンで確認する。
- 判定に失敗したファイルは一覧で表示し、再取得（`git lfs fetch` → `git lfs checkout`）を提案する。

---

## 8. Unityプロジェクトの整合性検査

### 8.1 【v0.2追加】初回取り込み時の検査（H-04・M-05）

| 検査 | 方法（概略） | NGのとき |
|---|---|---|
| Visible Meta Files | `ProjectSettings/VersionControlSettings.asset`（`m_Mode`）または `EditorSettings.asset`。**どちらに入っているかはUnity 2022.3の実ファイルで確認（M0）** | 取り込みを止め、設定変更を案内 |
| Force Text | `ProjectSettings/EditorSettings.asset` の `m_SerializationMode: 2` | 同上 |
| `.meta` の対応 | `Assets/` 配下のすべてのファイル・フォルダに `.meta` があり、`.meta` だけが残っていないこと | 欠落は取り込みを止める（GUID参照が壊れるため）。孤立 `.meta` は警告 |
| 大文字小文字だけが違う名前 | 追跡対象のパスを小文字化して重複を検出 | 取り込みを止める |
| Unicode正規化の差 | NFC/NFDで同一になる名前の重複、NFD名の検出 | 重複は止める。NFDは警告（macOSでは `core.precomposeunicode=true`） |
| Windowsの予約名・禁止文字 | `CON` `PRN` `AUX` `NUL` `COM1-9` `LPT1-9`、`<>:"|?*`、末尾のピリオド・空白 | 取り込みを止める（Windowsでcloneできなくなるため） |
| 長いパス | プロジェクトルートからの相対パスが一定長（例：180文字）を超える | 警告（Windowsは `core.longpaths=true` を設定。Unity側の制限もあるため） |
| シンボリックリンク | 追跡対象にシンボリックリンクがないか | 取り込みを止める（MVPでは非対応） |
| 改行コード | `.gitattributes` が置かれているか、`core.autocrlf` の値 | `.gitattributes` が無ければ配置。`core.autocrlf=false` を推奨値としてリポジトリ単位で設定 |
| Unityのバージョン | `ProjectSettings/ProjectVersion.txt` と、各PCのUnity Hubに入っているエディタ | 相手PCに無いバージョンなら警告 |
| VPMで復元できない依存 | §2.1 の分類 | 「判別不能」を一覧表示して確認を求める |
| 無視されるファイル | §2.1 の4 | 内容を表示して確認を求める |
| 大きな非LFSファイル | 例：50MB超でLFS対象外 | 警告し、`.gitattributes` への追加を提案 |

### 8.2 commitのたびの検査（軽量版）
- §2.1 の分類と管理ブロックの再生成、`.meta` の欠落（今回追加されたファイルのみ）、大文字小文字の衝突、予約名、シンボリックリンク、大きな非LFSファイル。
- 重大（`.meta` 欠落、大文字小文字の衝突、予約名、シンボリックリンク）なら**commitしない**。ファイルはディスク上にそのまま残るので失われない。警告のみの項目はcommitする。
- 止めたときの通知・行の表示・CLI のエラーには、平易な日本語の原因と対処を出し（`failure_text::integrity_message`）、内部コード（`missing-meta: Assets/…` など）は `\n詳細: ` 以降と `--json` に残す。OS の通知には詳細を省いた文だけを出す。

---

## 9. 失敗時の扱い（v0.1の表を更新）

| 状況 | 動作 |
|---|---|
| オフライン（Tailscaleが切れている、サーバーが落ちている） | commit はローカルで続ける。push は、指数バックオフ（1分から最大30分）で再試行する。トレイに「オフライン・未送信 N 件」と表示する。ロックは `Unknown` として扱い、自動pushはしない（再接続して所有権を確認してから送る） |
| push直前のネットワーク切断 | ローカルcommitは残る。ロックは解放しない。再接続後、fetchしてリモートに自分のコミットが届いていたか確認し（届いていればpush済みとみなす）、未達なら再送する |
| push が拒否された（non-fast-forward） | 【v0.2変更】v0.1の「pullし直してからpush」はやめる。ローカルに未送信コミットがある状態でリモートが進んでいるのは分岐なので、§6.4の競合退避へ進む |
| LFSのアップロード失敗 | 本体のpushも中止して再試行する。LFSの実体がないコミットをリモートに作らない。「LFS送信失敗」と「Git push失敗」を区別して記録する |
| LFSの取得失敗 | `LfsIncomplete`。同期完了と表示しない |
| `vrc-get resolve` の失敗 | 通知を出して、「Unityを開く前に要確認」と表示する。未登録のリポジトリが原因であれば、補完を**確認付きで**提案する |
| 作業ツリーが壊れている、操作途中の状態 | `.git/index.lock` が残っている、rebase中、などを検出したら、そのプロジェクトの自動処理を止めて通知する。勝手に直さない |
| ディスクの空き不足 | pullとresolveの前に確認する |
| アプリの異常終了 | 再起動時にジャーナルから再点検（§5.3） |
| 同期処理中にUnityが起動された | 【v0.4】中断の可否は §4.4 の表に従う（ダウンロードだけの手順は中断、作業ツリーを書き換える手順と resolve は完了を待つ）。それが終わった時点で、以降の手順（LFS取得・resolve）を中止し、`OpenUnsynced` として「同期の途中でUnityが開かれました。Unityを閉じてください」と通知する。Unity終了後は**自動commitしない**で要確認にする（取得途中のファイルをUnityが読んだ可能性があるため）。ユーザーが内容を確認したら同期を再開する（復旧手順は §4.4 の4） |
| ロックを失った（Lost） | 自動pushを止める。Unity終了時はローカルcommitだけして `Paused`。ユーザーに「相手の状態を確認してから続行」を案内。相手がpush済みなら、続行時に分岐として§6.4へ |
| 通知の方針 | 成功は表示しない（トレイの表示だけ）。警告とエラーはOSの通知で出す。ログは日ごとに切り替えて7日間保存する（トークンは伏字） |

---

## 10. 【v0.2変更】Unityの起動経路と事前同期（C-01）

### 10.1 アプリ経由：「同期してUnityを起動」（推奨経路）
トレイのメニューとプロジェクト一覧に「同期してUnityを起動」を置く。【v0.3】同期スイッチがオン（登録 `Enabled`）のプロジェクトにだけ表示する。オフのプロジェクトは、ALCOMやUnity Hubから通常どおり開く（同期アプリは何もしない）。

1. 事前検査（§5.2）。未コミット変更があれば先にローカルcommit。
2. ロック確認。他PCが所有していれば「MacBookで使用中です」と表示して、「起動しない（推奨）」「承知のうえで起動（このセッションは自動pushしない）」を選ばせる。`StaleSuspected` なら奪取の選択肢も出す（§6.3）。【2026-12-04】`LaunchOutcome` に相手のPC名・最後の心拍・期限切れ疑いか（`lock_owner`・`lock_heartbeat_at`・`lock_stale`）を入れ、理由の文に名前と時刻を出す。「終わったら起動」（`AppService::start_wait_launch`）を選ぶと、同期中のワーカーが `wait_launch_poll`（既定10秒）ごとに `ls-remote` でロックを見て、外れたらふだんの起動（この手順の3以降）を自動で行う。待つ間の行は `state: waiting-launch`・`waiting_launch: true`・「<host> の終了を待っています。終わり次第、自動で同期して Unity を開きます。」。始める前に、同期が始まっている・この PC で Unity が開いていない・エディタが見つかる、を確かめる。`cancel_wait_launch`、サービスの停止、スイッチのオフ、この PC で Unity が開かれたら待つのをやめる。奪取は `AppService::takeover_lock`（§6.3）。
3. ロック取得（CAS）。【v0.4】手順2・3はロック機構を実装するM2から有効（M1の `sync launch` はロック無しで手順1・4〜6だけを行う）。**pullより先に取る**。取ってからpullすれば、その後に相手が `main` を進めることはない（相手はロックがないと自動pushしない）。【2026-12-04 実装】`Engine::launch` はセッションロックを pull の前に取る（他PCのものなら何も取得せずに `locked` / `stale-suspected` で返す。オフラインなら止めずに pull に進み、pull が理由を言う）。この起動で取ったロックは、エディタを起動して切り離したとき（常駐アプリ）だけ保持し、それ以外の終わり方（失敗・起動しない・エラー）では解放する。
4. fetch → 必要ならpull（ff-only）→ LFS取得 → 必要ならresolve。分岐していれば§6.4へ進み、起動しない。
5. すべて成功したら、`ProjectVersion.txt` のバージョンのエディタ（VRCLibManの `unity.rs` でUnity Hubの記録から探す）を `-projectPath <path>` 付きで起動する。Unity状態は `OpenSynced`。
6. **失敗したとき**は、理由（オフライン／LFS取得失敗／resolve失敗など）を示して選ばせる。
   - 「再試行」
   - 「古い（または不完全な）状態のまま起動」→ `OpenUnsynced`。トレイに「未同期で起動中」と常に表示する。取得したロックは保持する（オフラインで取れなかった場合は `Unknown`）。
   - 「起動しない」→ 取得したロックを解放する。
- 【追記（2026-12-05）】「終わったら起動」の待機中に安全な自動マージが保留（`auto_merge_waiting`）になっただけでは待機を消さず、ロックが外れたら自動マージを済ませてから起動する。自動ではまとめられない競合などで一時停止したときは待機をやめ、行に「Unity の自動起動は中止しました。」と出す（OS の通知は一時停止そのものの知らせ 1 件だけにする）。起動直前の取得で初めて競合が分かった場合も同じ扱いにする。

### 10.2 ALCOM・Unity Hubから直接起動した場合（従来の検知・警告方式を維持）
- 【v0.3】以下は同期オンのプロジェクトだけが対象。同期オフのプロジェクトをALCOMから開いても、検知も警告もしない。
- 起動を検知したら一度だけ fetch とロック確認をする。リモートが進んでいれば「別PCの変更が未取得のまま開きました。Unityを閉じて、アプリから起動し直すことをおすすめします」と警告する。開いている最中にはpullしない（I-3）。
- ロックが空いていれば取得する。他PCが所有していれば `Locked` を表示し、このセッションの自動pushはしない（ローカルcommitのみ）。
- Unity状態は `OpenUnsynced`（リモートが進んでいた場合）または `OpenSynced`（検知時点で最新だった場合）。**事前同期できたかどうかを必ず区別して表示する。**

**トレードオフ**: ALCOMの「開く」ボタンの代わりにこのアプリから開く、という習慣の変更が要る。代わりに、引き継ぎの確実性は大きく上がる。ALCOMから開いても壊れはしない（警告が出るだけ）ので、移行は段階的でよい。

---

## 10A. 【v0.3追加】プロジェクトごとの同期スイッチ

> 章番号は v0.2 からの参照（§11 以降）を変えないため、新しい章を「10A」とした。

**要件**: ALCOMに登録されているプロジェクトを一覧で読み込み、プロジェクトごとに「同期する／しない」をUIのスイッチで選べるようにする。オンにしたものだけを自動同期の対象にする。

### 10A.1 ALCOMとの境界（ALCOMの機能は再実装しない）

| 機能 | 担当 | 同期アプリ側の扱い |
|---|---|---|
| プロジェクトの新規作成・テンプレート選択 | **ALCOM** | 作らない |
| プロジェクトの一覧への追加・削除（登録・登録解除） | **ALCOM** | 作らない。一覧は**読むだけ**（§10A.2）。登録は「ALCOMで1回手動」と案内する |
| VPMパッケージの追加・削除・更新、VPMリポジトリの管理 | **ALCOM** | 作らない。pull後の `vrc-get resolve`（§12）と、不足リポジトリの確認付き補完（§12.1）だけを行う |
| Unityエディタのバージョン管理・インストール | **ALCOM／Unity Hub** | 作らない。`ProjectVersion.txt` のエディタを探して起動するだけ（§10.1） |
| プロジェクトのバックアップ（ZIP） | **ALCOM** | 作らない。MVP期間中は使い続けてもらう（§11） |
| 同期対象の選択（スイッチ）、同期状態の表示、同期してUnityを起動、競合の通知と復帰、サーバーのリポジトリ作成・clone | **同期アプリ** | この章と §10 で定義 |

- 同期アプリは、ALCOM・VCCの設定ファイルやデータベースに**一切書き込まない**。ALCOMの画面操作（UI自動化）もしない。
- ALCOMでプロジェクトを削除・移動しても、同期アプリはローカルのファイルもサーバーのリポジトリも消さない（§10A.6）。

### 10A.2 ALCOMのプロジェクト一覧の取得（読み取り専用）

**取得元: ソース調査済み、実機はM0で確認。**（2026-11-04 JST、vrc-get／ALCOM のソースを調査した結果を反映。macOSのパスは推測を含む）

| 優先 | 取得元 | 内容 | 状態 |
|---|---|---|---|
| ① 主 | **ALCOM専用のSQLite `vrc-get.db`** | Windows: `%LOCALAPPDATA%\VRChatCreatorCompanion\vrc-get\vrc-get.db`。macOS・Linux: `$XDG_DATA_HOME/VRChatCreatorCompanion/vrc-get/vrc-get.db`（未設定なら `~/.local/share/VRChatCreatorCompanion/vrc-get/vrc-get.db`）。**macOSでも `~/Library/Application Support` ではない**（macOSは推測） | ソース調査済み、実機はM0で確認 |
| ② 予備 | **VCC共有の `vcc.liteDb`**（LiteDB、コレクション `projects`） | ALCOMを一度も起動していないPC（`vrc-get.db` が無い）向け。**SQLiteとは別の方式**で、整合性を確かめながらコピーしてから `vrc-get-litedb` クレートのパーサーで読む（下記「② の読み方」） | ソース調査済み、実機はM0で確認 |
| ③ フォールバック | フォルダの手動追加 | 下の「フォールバック」のとおり | 常に使える |

**① `vrc-get.db` の読み方**
- SQLiteのURI `file:<パス>?mode=ro` で**読み取り専用**に開く（rusqlite の `SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_URI`）。書き込み・`PRAGMA` による設定変更・マイグレーションはしない。
- 【v0.4】**ファイルを単純コピーしない**。SQLiteは稼働中のファイルをそのままコピーすると、書き込み途中や（WALモードなら）`-wal` に未反映の変更を取りこぼした不整合なコピーになり得る。原則は元のファイルへの読み取り専用接続で、1回の読み取りを1つの読み取りトランザクション（`SELECT` 1回）で行う。コピーが必要になった場合（例：読み取り専用接続が環境上の理由で開けない）は、読み取り専用接続から **SQLite Backup API**（rusqlite の `backup`）で一時ファイルに複製し、その複製を読む。`immutable=1` は使わない（変更中のファイルを不変とみなして誤読するため）。
- 【v0.4】**ジャーナルモード**: ソース調査では `vrc-get.db` は既定のジャーナル設定（ロールバックジャーナル）で、WALは使っていない。実機での確認は M0（`PRAGMA journal_mode` の**読み出しのみ**。設定は変えない）。もしWALだった場合も読み取り専用接続のまま読む。WALの読み取りには `-shm` が必要で、環境によっては読み取り専用接続が開けないことがあるが、その場合も書き込み可能で開き直すことはせず、Backup API の複製か、②・③へのフォールバックにする。
- `SQLITE_BUSY`（ALCOMが書き込み中）のときは、短い間隔で待って再試行する（busy timeout、例：合計5秒まで）。それでも読めなければ規則3（下記）のとおり前回の一覧で続ける。
- 読むテーブルは `projects`。使う列: `path`、`display_name`、`type`（8=アバター、7=ワールド、0=不明。それ以外も「不明」扱い）、`is_valid`、`unity_version_with_revision`、`last_modified`、`favorite`。
- **ALCOMの更新対策**: 開くたびに `PRAGMA table_info(projects)` で列を確認し、必須の `path` が無ければ①を使わずに②→③へ切り替える。`path` 以外の列が無い場合は、その項目を空欄にして表示する。想定外の列は無視する。
- `is_valid = 0` の行は「そのPCに実体が無い」ものとして扱う。一覧には「このPCにフォルダがありません（ALCOMの記録のみ）」と薄く表示し、スイッチは出さない（サーバーにリポジトリがあれば、一覧②の「取り込み可能」で扱う）。
- `path` は §4.4 と同じ方法で正規化してから、設定ファイルやほかの取得元と比較する。

**【v0.4追加】② `vcc.liteDb` の読み方（LiteDB）**
- LiteDB には SQLite の Backup API に当たる仕組みが無いので、**読み取り専用・共有モードでファイルを一時フォルダへコピー**し、コピーだけを `vrc-get-litedb` で解析する。元のファイルを直接ライブラリで開かない（LiteDB本体が書き込み・ロックを行う可能性があるため）。Windowsでは読み取り＋書き込み共有を許す開き方にし、VCC・ALCOM側の書き込みを妨げない。
- **整合性の確認**: コピーの前後でサイズと更新日時を比べ、変わっていたら少し待って再試行する（最大3回）。解析に失敗したら、その回は読み取り失敗として扱う。
- LiteDB のログファイル（同じフォルダの `-log` 付きのファイル）に未反映の変更が残っている場合、本体ファイルだけのコピーは最新でない可能性がある。ログファイルが存在して空でなければ、一覧に「最新でない可能性があります」と表示する（M0で、VCC・ALCOMの起動中・終了後にログファイルがどうなるかを確認）。
- ② は ① が無いPC向けの予備なので、読み取れなければすぐ ③（手動追加）に切り替える。

**使わないもの（理由）**
- `vrc-get vcc project list`: 通常の配布版には入っていない（`experimental-vcc` 機能が必要）。しかも実行すると `settings.json`・`vcc.liteDb`・`vrc-get.db` に**書き込む**ため、読み取り専用の要件に反する。
- `vrc-get-vpm` クレートの `ProjectManagement` の組み込み: 書き込みとロックを伴うため不可。
- `vrc-get info project`: 1つのプロジェクトの中身を見るためのもので、一覧は取れない（pull後の検証用途 §12 には引き続き使う）。

**ALCOMへの登録**: 引き続き**手動で1回**（§10A.4 C、§17）。同期アプリは `vrc-get.db` にも `vcc.liteDb` にも書き込まない。

**読み取りの規則（取得元によらず守る）**
1. **読み取り専用で開く**。【v0.4改】SQLite（①）は読み取り専用接続で直接読み、コピーが必要なときは Backup API を使う（単純なファイルコピーはしない）。LiteDB（②）は整合性を確認しながらコピーしてから読む。どちらも、書き込み・ロック取得・マイグレーションをする可能性があるライブラリやモードでは開かない。ALCOM・VCC側のデータベースへの書き込みやマイグレーションは、どんな場合も行わない。
2. 取得するのは**一覧の表示と突き合わせに要る項目だけ**（①なら上記の列）。その他の項目は使わない。
3. 読めない・形式が想定外・ファイルが無い場合は、**エラーにせず**「ALCOMの一覧を読めませんでした（手動追加は使えます）」と表示し、前回読めた一覧と手動追加分で動き続ける。同期そのものは止めない。
4. 読み込むタイミング: アプリ起動時、一覧画面を開いたとき、「再読み込み」ボタン。常時監視はしない（MVP）。
5. 得たパスは §4.4 と同じ方法で正規化し、フォルダの存在と `ProjectSettings/ProjectVersion.txt` の有無を確認する。

**突き合わせ（ALCOMの一覧 × 設定ファイル × サーバー）**
- ローカルのフォルダと設定ファイルの `[[project]]` は、**正規化したパス**で対応付ける。
- ローカルのフォルダとサーバーのリポジトリは、フォルダが既にGitリポジトリなら **`origin` のURL**、そうでなければリポジトリ内の `.vcc-git-sync/project.json` の `project_id` で対応付ける。**名前が同じだけでは自動で結び付けない**（別物を上書きしないため。§10A.4 B）。
- サーバー側で「同期用のリポジトリ」を見分ける方法: Forgejo API でユーザーのリポジトリ一覧を取り、既定ブランチに `.vcc-git-sync/project.json` があるものだけを対象にする。**未検証（M0で検証）**: この取得に要るトークン権限（§3.1）。

**フォールバック: フォルダの手動追加（仕様）**
- 一覧画面の「フォルダを追加」から、OSのフォルダ選択ダイアログで選ぶ（tauri-plugin-dialog）。
- 受け付ける条件: `Assets/` と `ProjectSettings/ProjectVersion.txt` があること。条件を満たさなければ追加しない（理由を表示）。`Assets/` の内側や、すでに一覧にあるフォルダは拒否する。
- 追加したものは設定ファイルに `source = "manual"` として保存する。ALCOMの一覧から読めたものと同じ一覧に並べ、出どころを「手動」と表示する。
- 後でALCOMの一覧が読めて同じパスが見つかったら、`source = "alcom"` に切り替える（同期の設定はそのまま）。
- 手動で追加したものを「一覧から外す」と、設定ファイルの項目だけを消す。フォルダ・`.git`・サーバーのデータには触れない。同期がオンのものは、先にオフにしないと外せない。

### 10A.3 プロジェクト一覧UI

1つの画面に、次の2つのグループを並べる。

**① このPCのプロジェクト**（ALCOMの一覧＋手動追加）。1行に次を表示する。

| 列 | 内容 |
|---|---|
| 同期スイッチ | オン／オフ。切り替えられないときはグレーにして理由をツールチップで出す（下記） |
| 名前・パス | ALCOMの表示名（無ければフォルダ名）、パス（短縮表示） |
| 出どころ | 「ALCOM」／「手動」／「ALCOMの一覧にありません」 |
| 状態 | §4.2 の表示状態（同期済み、同期中、使用中、競合、オフライン、エラーなど）に、v0.3で追加した「同期オフ」「取り込み中」「フォルダが見つかりません」を加えたもの |
| 最終同期 | 最後に同期が完了した時刻（JST表示） |
| 未送信 | 未コミットの有無、未送信コミット N 件 |
| 操作 | 「同期してUnityを起動」（同期オンかつ状態が許すときだけ）、「詳細」（全軸の状態、直近のログ、競合の復帰 §6.5、【v0.4】ロックの明示解放 §6.3、退避した状態の取り出し §6.5） |

**② サーバーにあって、このPCにまだ無いプロジェクト**（取り込み可能）。名前、最終更新（コミット時刻・ホスト）、サイズ目安（取得できれば）、スイッチ（オンでclone、§10A.4 C）。

**スイッチを切り替えられない条件**
- そのプロジェクトでUnityが開いている（§4.4で検知）。終了後に切り替えられる。
- そのプロジェクトの操作が実行中（`Busy`）。完了後に切り替えられる（実行中の操作は中断しない）。
- オンにする操作のうち、サーバーへの接続が必要なもの（リポジトリ作成・clone・初回push）は、オフライン中は選べない。すでにリポジトリ化済みのプロジェクトをオンに戻すのはオフラインでもでき、接続後に同期を始める。

### 10A.4 スイッチをオンにしたときの動作

オンにする前に確認ダイアログで「何が起きるか」を示す。どのケースでも、**ローカルのファイルを上書き・削除しない**、**サーバーの既存リポジトリを上書きしない**。

**A. ローカルにあり、サーバーにリポジトリが無い（初めての取り込み）**
1. 確認ダイアログ: 「このプロジェクトをサーバーに登録して同期を始めます」。リポジトリ名の候補（フォルダ名から生成。英数字・`-`・`_` に変換）を表示し、変更できる。
2. §8.1 の取り込み時検査。止めるべき問題があれば、ここで止めて理由を表示する（スイッチはオフに戻る）。
3. フォルダがまだGitリポジトリでなければ `git init -b main`、雛形の `.gitignore`（§2.1の管理ブロック方式）と `.gitattributes`、`.vcc-git-sync/project.json`（`project_id` のUUID、作成ホスト、作成日時）を置く。既にGitリポジトリなら、`origin` が無く、HEADが `main` で、操作途中でないことを確認する（それ以外は取り込まずに案内する）。
4. Forgejo API で**非公開**リポジトリを作成する（`POST /user/repos`）。同名のリポジトリが既にあれば作成せずに B へ進む。【v0.4】作成したリポジトリのIDとURLを、ジャーナル（`.git/vcc-git-sync/journal.json`）と設定ファイルの `remote` に記録し、`origin` に設定する。
5. **初回push案内**: 送信するファイル数、LFS対象の件数と合計サイズ、無視されるファイルの一覧（§2.1の4）を表示し、ユーザーが「初回送信」を押してから、次の順（5-1〜5-6）で行う。時間がかかる旨と進捗を表示する。【v0.4改】**通常のpushと同じ安全性を確保する**（ロックを使う。例外は設けない。ただしM0で下記の制約が見つかった場合の代替を後述）。
   1. ローカルcommit（初回コミット）。
   2. **ロック取得**（§6.2 の条件付き作成。新しいリポジトリなのでロックrefは存在しないはず。存在すれば他PCが触っているので止める）。
   3. **リモートの初期化状況の確認**: `git ls-remote origin refs/heads/main`。
      - 無い → 初回pushとして続行。
      - あり、かつ自分の初回コミット（またはその子孫）と一致 → 前回の初回pushは成功していた。pushを飛ばして 5-6（ロック解放）へ。
      - あり、かつ一致しない → **上書きしない**。pushせずに止め、「サーバーのリポジトリに別の内容があります」と表示して §10A.4 B の選択肢を出す。
   4. LFS送信（`git lfs push origin main`）。
   5. Git本体のpush（`git push origin main:refs/heads/main`、非force。リモートに `main` が無ければ新規作成、あれば非ffで拒否されるので上書きは起きない）。
   6. ロック解放（条件付き削除）。
   - 失敗したとき: ローカルcommitは保持する（I-7）。LFS送信やpushの失敗は `OnboardingPartial` として記録し、再試行は 5-2 から（ロックは失敗時も保持したまま再試行する。取り込みをやめる場合は条件付きで解放する）。通信断でロックを取得できなかった場合は、何も送らずに再試行待ちにする。
   - **代替（M0の結果しだい）**: Forgejo 15.0.11 が、まだ `main` の無い空のリポジトリへの独自ref（ロックref）の作成を受け付けない、または既定ブランチの扱いがおかしくなる場合に限り、初回pushだけ「`main` の作成 → 直後にロック取得」の順にする。この例外が安全な根拠は、(a) リポジトリは今この手順で作ったばかりで、(b) 他PCは `main` 上の `.vcc-git-sync/project.json` が見えるまで同期対象として表示できない（§10A.2）ため、`main` が作られる前に他PCが編集・pushすることはない、(c) それでも `main` へのpushは非forceなので、万一先に作られていれば拒否されて手順3の「一致しない」に入る、の3点。
6. 成功したら `enabled = true` を保存し、登録を `Enabled` にして通常の同期対象にする。ロックは解放済み、`origin/main` とローカル `main` は一致しているので、通常同期は `Clean` から始まる。

**【v0.4追加】途中で失敗・中断した取り込み（`OnboardingPartial`）**
- **自動ロールバックはしない**。手順3以降に失敗すると、ローカルには `.git/`（`git init` した場合）、`.gitignore`、`.gitattributes`、`.vcc-git-sync/project.json`、`.git/vcc-git-sync/` が残る。サーバーには空（または初回pushの途中）のリポジトリが残り得る。この事実を失敗時の画面に一覧で表示する。
- 再試行では、ジャーナルに記録した完了済みの手順を**確認してから飛ばす**（冪等にする）：`.git` があり `origin` が記録どおりなら init と雛形配置を飛ばす（雛形は既存の内容を上書きせず、管理ブロックだけ再生成）、記録したリポジトリIDのリポジトリがサーバーにあれば作成を飛ばす、リモートの `main` は 5-3 で確認する。
- 「取り込みをやめる」を選んだ場合も、作成済みのファイルとサーバーのリポジトリは消さない（プロジェクトのファイル自体には何も変更していない）。残ったものの一覧と、手で消す場合の対象を表示する。登録は `Unmanaged` に戻る。

**B. ローカルにあり、サーバーに同名のリポジトリがあるが、対応付けられない**
- ローカルの `origin` も `project_id` も一致しない場合は、**自動で結び付けない**。「サーバーに同じ名前のリポジトリがあります」と表示し、次から選ばせる。
  - 「別の名前で新しく登録する」→ A の手順。
  - 「サーバー側を正として、別のフォルダにcloneする」→ C の手順（このPCのフォルダはそのまま残す）。
  - 「やめる」。
- 一致する場合（以前このPCで同期していて、オフにしていた等）は、オンに戻すだけ。同期の前に §5.2 の事前検査と fetch を行い、分岐していれば §6.4 に従う。

**C. サーバーにだけある（他のPCで登録されたもの）**
1. 一覧②の行でスイッチをオンにすると、clone先のフォルダを選ばせる。既定は設定の `clone_root`（§3.3）の下の `<リポジトリ名>`。**存在しないか空のフォルダだけ**を受け付ける（中身があるフォルダには展開しない）。
2. clone → LFS取得 → `vrc-get resolve` を行い、§4.1 の復元軸が `Complete` になるまで「同期完了」と表示しない（I-6）。不足するVPMリポジトリは §12.1 の確認付き補完。
3. 完了したら `enabled = true`、`source = "manual"` で設定に保存し、**ALCOMへの登録を案内する**（自動化しない。§17）。「ALCOMを開いて『既存のプロジェクトを追加』でこのフォルダを選んでください」と表示し、「パスをコピー」「フォルダを開く」ボタンを付ける。この登録はこのPCで1回だけでよい。
4. 次に一覧を読み込んだとき、ALCOMの一覧に同じパスが見つかれば出どころを「ALCOM」に切り替える。登録しないままでも同期は動く（ALCOMから開けないだけ）。
5. 【2026-12-02】CLI では `vcc-git-sync app server-list`（一覧②。書かない）と `vcc-git-sync app clone --repo <owner/name> --dest <新しいフォルダ>`。中身は画面と同じ関数（`service::server_listing`・`service::clone_listed`・`service::record_clone`）で、1〜3 の確かめ・印・LFS と `vrc-get resolve`・一覧への追加・復元が終わったときだけのスイッチのオンまで同じ。`--server`・`--user`・`--token-env`・`--allow-plain-http`・`--local-server` は `app start` と同じ扱い（`--token-env` のトークンは clone と復元の fetch に、clone の URL が `--server` と同じサイトのときだけ渡す）。復元が終わらなければ、次にすること（`app enable`、VPM だけなら `sync --repo <フォルダ> resolve`）を出して 0 以外で終わる。

### 10A.5 スイッチをオフにしたときの動作

**オフは「このPCでの自動同期を止める」だけ。ローカル・サーバーのどちらのデータも削除しない。**

- 止めるもの: そのプロジェクトのポーリング、自動pull、自動commit・push、心拍、Unity起動・終了時の自動処理、「同期してUnityを起動」ボタン（一覧には残る）。
- 消さないもの: ローカルのファイル、`.git`、`.git/vcc-git-sync/`（ジャーナルを含む）、未送信のコミット、退避ブランチ、サーバーのリポジトリとLFSオブジェクト、設定ファイルの項目（`enabled = false` にして `remote` などは残す）。
- **未コミットの変更があるとき**は、オフにする前にローカルcommitする（§7。Unityは閉じている前提）。未コミットのまま残さない。
- **未送信の変更があるとき**は、オフにする前に「このPCに未送信の変更が N 件あります（最終：<時刻>）」と明示して選ばせる。サービスが返す `message` は件数だけの文で、時刻は含めない。最後の未送信コミットの時刻は `last_commit_at`（ISO 8601）で別に返し、画面（`app.js` の `switchOffText`）が競合の画面・通知と同じ書式（ローカル時刻とタイムゾーン名。例：`2026/12/01 20:47:05 JST`）に整形して括弧の中に出す。
  - 「送信してから止める（推奨）」→ 通常の push 手順（§7）を1回実行し、成功したら止める。失敗したら止めずに理由を表示する（「未送信のまま止める」を選び直せる）。
  - 「未送信のまま止める」→ 何も送らずに止める。未送信のコミットはローカルの `main` にそのまま残る（`reset` しない。I-1）。行に「同期オフ・未送信 N 件（このPCに保持）」と表示し続ける。
  - 「やめる」→ オンのまま。
- **【v0.4改】ロックの扱い**: 同期オフでは、未送信の有無にかかわらず、このPCが持っているロックを**条件付きで解放する**（§6.2 の解放。期待値は自分が最後に書いたOIDなので、他PCのロックを誤って消すことはない）。同期オフの操作で他PCの利用を妨げないためである。
  - CAS失敗（ロックがすでに他PCのものになっている）→ 何もしない。
  - 通信できない → 「解放待ち」としてジャーナルに記録し、接続できたときに解放を再試行する（同期オフ中に行うネットワーク操作はこれだけ。§4.1）。それまで他PCには `StaleSuspected` と見え、明示操作でのみ奪取できる（v0.2 の動作のまま）。
  - 未送信の存在は、ロックではなくGit軸の `ahead` で管理する（§6.3）。相手PCには伝わらないが、相手がその間に `main` を進めても、こちらの同期再開時に分岐として検出し、競合退避に入るのでデータは失われない。
  - 他PCでの編集を意図的に防ぎたい場合の仕組みは、同期スイッチとは別の機能として扱う（MVP外、§6.3・§17）。
- `Paused(競合)` のプロジェクトもオフにできる。退避ブランチと競合の情報は残り、オンに戻したときに §6.5 の復帰から再開する。
- 実行中の操作があれば中断しない。完了を待ってから止める（§10A.3）。
- オンに戻したときは、§5.3 のジャーナル再点検と §5.2 の事前検査をしてから同期を再開する（オフ中に手でGit操作されていた場合に備える）。【v0.4】続けて fetch し、`ahead`・`behind` で履歴の分岐を確認する（§7「同期再開」）。分岐していれば §6.4 の競合退避に入り、`Paused(競合)` として §6.5 の復帰を案内する。分岐が無く未送信だけなら、通常どおりロックを取得してpushする。
- サーバーのリポジトリを削除する機能は、MVPには入れない。

### 10A.6 ALCOM側でプロジェクトが削除・移動されたとき

| 状況 | 動作 |
|---|---|
| ALCOMの一覧から消えたが、フォルダはある | 何も消さない。出どころを「ALCOMの一覧にありません」と表示し、同期の設定はそのまま（オンなら同期を続ける） |
| フォルダが見つからない（移動・削除された） | そのプロジェクトを `Paused(フォルダなし)` にして通知する。「新しい場所を指定」（同じ `remote`・`project_id` のフォルダならパスを付け替える）か「一覧から外す（設定の項目だけ消す）」を選ばせる。サーバーのデータには触れない |
| ALCOMで同じパスに別のプロジェクトが登録された | `origin` または `project_id` が設定と一致しなければ同期しない。Error として表示する |

### 10A.7 UIの範囲と、UIなし（トレイ常駐のみ）案との比較

**v0.3（v0.4も同じ）で作るUIは次の5つだけ**（ALCOMのような管理画面は作らない）。
1. **トレイ**: アイコンの色で全体の状態（§4.2）。メニューに、同期オンのプロジェクトごとの状態と「同期してUnityを起動」、一時停止、一覧を開く。
2. **プロジェクト一覧**: §10A.3。同期スイッチ、状態、取り込み可能なリポジトリ。
3. **「同期してUnityを起動」**: §10.1。一覧とトレイの両方から使える。
4. **通知と復帰**: 競合・エラー・ロック喪失の通知（§9）と、復帰の選択（§6.5、§10A.6）。
5. **設定**: サーバーURL、トークンの登録（§3.1）、`clone_root`、通知の詳しさ、自動起動。

| 観点 | ① 最小UI（トレイ＋一覧＋設定）**推奨** | ② UIなし（トレイ常駐のみ） |
|---|---|---|
| 同期する／しないの選択 | 一覧のスイッチで選べる（今回の要件を満たす） | 設定ファイルの `enabled` を手で編集。トレイのメニューに切り替えを並べる程度は可能だが、未登録プロジェクトの取り込みはできない |
| ALCOMの一覧の利用 | 読み込んで並べられる | 読み込んでも見せる場所がない |
| オン時の取り込み・clone（§10A.4） | 確認ダイアログと初回push案内を出せる | 対話ができないので、CLIか設定ファイルの手作業になる（「手動のGit操作をなくす」目的から外れる） |
| 競合の復帰（§6.5） | 詳細画面で選べる | 通知から開くダイアログだけ。詳しい情報は出しにくい |
| 実装量 | 画面は2つ（一覧・設定）＋ダイアログ。VRCLibManのデザインと設定画面の型を流用できる | 最小。画面を作らない |
| 向いている段階 | M3以降の常駐アプリ | M1・M2のCLI検証期間（`sync` CLIと設定ファイルで足りる） |

**判断**: 要件（プロジェクトごとのスイッチ、ALCOMの一覧の利用、オン時の取り込み）を満たせるのは①だけなので、①を採用する。ただし同期エンジンはGUIに依存しない（§14）ので、M1・M2は②相当（CLI＋設定ファイル）で検証し、M3でトレイと一覧を載せる。

> 【追記 2026-11-04 / M3a】M3a のオン／オフは設定ファイルの `enabled` を変えるだけにする。Git コマンド、ネットワーク、ロックの解放、`git init`、リモート作成はしない。§10A.5 の条件付きロック解放は、常駐の同期ループを入れる段階まで延期する。切り替えられる条件と設定ファイルの場所は §22 の M3a 追記。

> 【追記 2026-12-01】§10A.5（オフ時の commit・未送信の確認・ロックの条件付き解放・解放待ちの再試行・オンに戻したときの分岐確認）と §10A.6（フォルダなしの一時停止とパスの付け替え）を常駐アプリに入れた。判断は §22 の「同期スイッチのオフ・オンとフォルダの移動」。

---

## 11. 【v0.2追加】バックアップ方針（H-06）

- Git同期はバックアップの代替にならない。誤削除・破損も同期され、LFSの古いオブジェクトもサーバー1か所にしかない。
- **推奨（未実施・サーバー変更のため要了承）**: Forgejoのリポジトリ、LFSオブジェクト、設定（Forgejo のデータのフォルダ一式）を、**別の物理ディスク**へ世代管理付きでバックアップする（例：`forgejo dump` または一時停止してのスナップショットを、restic等で日次・30日保持）。保存先はM0で決める（候補：別のサーバーのストレージ、外付けディスク）。Forgejo のデータと同じディスク内に置くのは、ディスク故障に対してバックアップにならない。
- 各PCのクローンは「部分的な複製」にはなるが、LFSは現在のコミット分しか持たないので、バックアップとしては数えない。
- MVP（M3まで）は、ALCOMの手動バックアップを**やめないで**と案内する。リストア手順を1回試したら（M5）、置き換えを検討する。
- 【追記 2026-12-02】**過去の状態に戻す操作**を入れた（§22 の「過去の状態に戻す操作」、手順と試行の結果は `docs/RESTORE-RESULTS.md`）。`main` の履歴の一覧、ある時点といまの差分、その時点（全体か、選んだファイル・フォルダ）に戻す。戻した結果は新しい commit として積んで普通に送り、履歴は書き換えない。戻す前の未 commit の変更も、先に commit して送る。これで「誤って消した・壊したファイルを、履歴にある時点から取り戻す」ことは、このアプリだけでできる。ただし次の点は変わらないので、上の方針（サーバーのデータを別ディスクへ世代管理付きで）は残す。①履歴はサーバー1か所と各PCのクローンにしかなく、サーバーのディスクが壊れれば、各PCに無い LFS の実体（各PCは使った時点の分しか持たない）は戻せない。②履歴に入るのは commit された時点（Unity を閉じたとき・保存のあと）だけで、その間の状態は無い。③`Library`・VPM のパッケージ本体（`Packages/` の追跡していないフォルダ）は履歴に無い（パッケージは `vrc-get resolve` で入れ直す）。ALCOM の手動バックアップは、サーバーのバックアップ先が決まるまで続けてもらう案内のままにする。

---

## 12. vrc-get resolve 連携（v0.1どおり＋M-04）

vrc-get のソースを確認した（GitHub `vrc-get/vrc-get` master、2026-11-04時点。crates.io 上の vrc-get は 1.9.3、vrc-get-vpm は 0.0.17）。

- `vrc-get resolve [-p|--project <PATH>] [--offline] [--no-update]`
  - 「ロックされた全パッケージを（再）インストールする」コマンド。`Packages/vpm-manifest.json` の `locked` に書かれたバージョンをそのまま入れる。依存関係にしか書かれていないパッケージも解決する。
  - `--project` を省略すると、カレントディレクトリか、その親からプロジェクトを探す。常駐アプリでは必ず `-p` を付ける。
  - `--offline` はローカルのキャッシュだけを使い、`--no-update` はリポジトリのキャッシュを更新しない。
  - resolve には確認のプロンプトがないので、非対話で実行できる。失敗すると終了コード1と、stderrにメッセージが出る。`vrc-get install`（引数なし）も同じ動作になる。
- 補助: `vrc-get info project -p <PATH> --json-format 1` で、Unityのバージョンとパッケージの一覧をJSONで取れる。pullしたあとの検証に使える。
- **注意点**
  - パッケージの取得元のリポジトリは、**PCごとに登録されている必要がある**。vrc-get とALCOMは同じ設定フォルダ（`VRChatCreatorCompanion`）を共有する。
  - 初めからVRChat SDKが入っていないプロジェクトは、resolve では何もしない。この場合は `vrc-get install com.vrchat.avatars`（または `com.vrchat.worlds`）が必要になる（Issue #2542）。
  - resolve は **Unityを閉じている間にだけ**実行する（I-3）。
  - Rustの vrc-get-vpm クレートの直接組み込みは、APIが不安定なのでMVPではしない。
  - 【v0.2・未検証（M0で検証）】resolve が `vpm-manifest.json` や `packages-lock.json` を書き換えることがあるか（書き換えると毎回 `Dirty` になり、余計な競合の原因になる）。

### 12.1 【v0.2変更】不足するVPMリポジトリの補完（M-04）
- リポジトリ一覧（`vrc-get repo list`）をリポジトリ内の `.vcc-git-sync/repos.json` に記録しておく案は維持する。
- ただし、**記録されたURLを無条件に `vrc-get repo add` しない**。不足分を「名前・URL・どのパッケージに必要か」とともに表示し、ユーザーが確認してから追加する。httpsのURLだけを対象にする。
- 一度承認したURLは、そのPCの承認済み一覧に入れ、次回からは確認を省ける。

---

## 13. Windows / Mac の差異（v0.1どおり＋M-05）

| 項目 | Windows | macOS |
|---|---|---|
| Unityのプロセス | `Unity.exe`。引数の `-projectPath` | `.../Unity.app/Contents/MacOS/Unity`。引数は同じ |
| lockfile | `Temp/UnityLockfile` が排他ロックされるので判定に使える | 排他ロックではないので、プロセスの確認を優先する |
| 自動起動 | レジストリの `HKCU\...\Run`（tauri-plugin-autostart） | LaunchAgent（同プラグイン） |
| 資格情報 | Git Credential Manager（Git for Windowsに同梱） | `osxkeychain` |
| 通知 | トースト通知 | 通知センター（初回に許可が必要） |
| Gitの注意 | `core.longpaths=true`。改行は `.gitattributes` で統一 | `core.precomposeunicode=true`（日本語のファイル名対策） |
| ファイル監視 | ReadDirectoryChangesW | FSEvents（`notify` クレートで共通化できる。MVPでは途中pushに使わない） |
| 【v0.2】スリープ | デスクトップなので少ない | **蓋を閉じると心拍が止まる**。Windows側には `StaleSuspected` と出るが、自動奪取しないので安全。表示文言で「スリープ中の可能性」を伝える |

- ファイル名の大文字と小文字は、両OSとも既定では区別しない。ただしLinuxのサーバー側は区別するので、大文字か小文字だけが違うファイルの衝突を、commit前にチェックする（§8）。
- Unicode正規化、予約名、長いパス、シンボリックリンク、改行コードは §8.1 で検査し、必須テストとは別にクロスプラットフォームの検査用テストを用意する（M-05：採用）。
- 【2026-12-02 実機】雛形の `* text=auto eol=lf` は、サーバーに送る中身（blob）を LF にそろえるだけで、本物のプロジェクトをその場で始めたとき（§22 追記）の Windows の作業フォルダは書き換えない。そのため、そのフォルダのテキスト（`.meta`・`.cs`・`.prefab` など）は CRLF のまま残り、ほかの PC には LF で届く。Git は両方を差分なしと見るので、同期にも競合にもならない（ファイルのハッシュを PC 間で比べると改行の分だけ違う。`docs/REAL-PROJECT-RESULTS.md`）。

---

## 14. 実装言語・基盤（v0.1から変更なし）

| 候補 | 評価 |
|---|---|
| **① Tauri v2（Rust）＋ VRCLibMan の骨組みを流用** | **第一候補。** 配布、自動更新、CI、デザインがすでに揃っていて、Win/Macでの配布実績もある。同期エンジンは新しいRustモジュールとして書く |
| ② Go の単体バイナリ（systray） | 単純な常駐ツールなら最も早く作れる。ただし画面、更新、署名、CIをゼロから作ることになる |
| ③ Python | 試作は速い。ただし常駐アプリとしての配布が重い |

### VRCLibMan（`KeisXR/VRCLibMan`、master `732cfea`）から流用できるもの・できないもの

**そのまま流用できる**
- Tauri v2、Vite、React 19（TS）の雛形と、ビルド設定（`tauri.conf.json`、OSごとの conf、`Info.plist`、アイコン）。
- プラグイン: `autostart`、`single-instance`、`updater`、`dialog`、`opener`（`lib.rs`）。
- CIとリリース（`.github/workflows/ci.yml`、`release.yml`、`finalize-updater.yml`）、更新の仕組み（`docs/updater.md`）。
- デザイン一式（`src/styles.css`、`docs/design`）。
- 【v0.3】設定画面のカテゴリナビ、折りたたみサイドバー、狭い窓のレイアウト（§10A.7 の一覧・設定画面に使う）。`dialog` プラグインは手動追加のフォルダ選択（§10A.2）に使う。
- `unity.rs`: Unity Hubの記録からエディタのバージョンとパスを検出する処理。§10の起動とバージョンチェックに使う。
- rusqlite: 同期履歴の保存に使える（ジャーナルは障害時に人が読めるよう、JSONファイルにする）。

**参考として使えるが、作り直しが必要**
- `presence.rs` と `presence_linux.rs`: トレイとバックグラウンド常駐の仕組み。メニューの内容（プロジェクトごとの状態、同期してUnityを起動、競合の復帰、一時停止）は新しく作る。
- `remote_sync.rs`: 60秒ごとのループ。定期処理の参考のみ。

**新規に作る（同期エンジン `sync_engine` クレート）**
- Unityのプロセスとlockfileの監視（`sysinfo`）。
- git と git-lfs のCLIラッパー、事前検査、操作キュー、ジャーナル、ロック（CAS）、競合退避と復帰。
- vrc-get の呼び出しと、確認付きのリポジトリ補完。
- 資格情報（`git credential`）、Forgejo APIクライアント（M3でリポジトリ一覧、M4で作成）。
- 【v0.3】ALCOM一覧リーダー（読み取り専用、取得元はM0で確定）、ローカル・設定・サーバーの突き合わせ（§10A.2）、登録軸の状態管理（§4.1）。
- 整合性検査（§8）、`.gitignore` 管理ブロックの生成（§2.1）。
- エンジンはTauriに依存しない純粋なRustのクレートにして、GUIなしで自動テストする。GUIは状態を購読するだけにする。

**判断**（v0.1どおり）: VRCLibManをテンプレートにして新しいリポジトリを作る。VRCLibManへの組み込みは非推奨。

---

## 15. 【v0.2変更】段階的な実装計画と完了条件

v0.1ではロックがM3だったが、安全な自動同期の前提なのでM2に前倒しする。常駐アプリ（GUI）はその後に回す。

### 15.1 必須の安全性テスト（12件）

各テストで、**正常終了だけでなく、失敗したときに作業データが残ること（I-1/I-7）と、状態表示が正しいこと**を確認する。M1・M2はGUIに依存しない自動テスト（ローカルのbareリポジトリと、Dockerで立てたテスト用Forgejo 15.0.11）で行う。ネットワーク断はプロキシで遮断して再現し、Unityは `-projectPath` を持つダミープロセスと `Temp/UnityLockfile` で模擬する。実機の2台（Windows・MacBook）での確認はM0とM3で行う。

| # | テスト | 期待する結果 | 実施段階 |
|---|---|---|---|
| T1 | WindowsからMacへの正常同期 | Mac側でLFS・VPMまで復元され `Synced`。Unityで開ける | M0（手動）、M1（自動）、M3（実機） |
| T2 | MacからWindowsへの正常同期 | 同上 | M0、M1、M3 |
| T3 | 両PCで異なるコミットを作成した場合の競合 | 後からpushした側が退避ブランチを作って送信し `Paused`。両方のコミットがリモートに残る。§6.5の①②どちらでも復帰でき、データが残る。【v0.4】M1では確認画面の内容（変わるファイル一覧・採用しない側の取り出し先）をCLIのテキスト出力で確認し、GUIの確認画面はT22（M3）で確認する | M1 |
| T4 | push直前のネットワーク切断 | ローカルcommitが残り `PendingPush`。再接続後に重複なく送信される。【v0.4】ロックが解放されないことの確認はロック機構のあるM2で行う（M1にはロックが無い） | M1（ロックの確認はM2） |
| T5 | LFSアップロード途中の失敗 | Git本体のpushが行われない。リモートにLFS実体のないコミットができない。「LFS送信失敗」と記録 | M1 |
| T6 | ロック所有PCの異常終了 | 相手PCには `StaleSuspected` と表示されるが、**自動奪取されない**。所有PCの再起動時、ジャーナルから復帰し未コミット変更がローカルcommitされる | M2 |
| T7 | 心拍停止後のロック奪取 | ユーザー操作でのみ奪取できる。奪取時に相手が復帰して値が変わっていればCASが失敗する | M2 |
| T8 | ロック喪失後の旧所有者によるpush試行 | 旧所有者は所有権の再確認で `Lost` となり、pushしない。仮にロック確認をすり抜けても、`main` へのpushはnon-ffで拒否され、競合退避になる（上書きは起きない） | M2 |
| T9 | Unity終了後に未コミット変更が存在するケース | pullの前にローカルcommitされる。リモートも進んでいれば競合退避。変更は失われない | M1 |
| T10 | VPMで取得できない自作パッケージの同期 | 自作パッケージが追跡され、相手PCに届く。判別不能なものは警告が出る。`.gitignore` の除外が意図どおり効く | M1 |
| T11 | Git操作中のアプリ異常終了と再起動 | 再起動時にジャーナルから再点検し、二重pushや取りこぼしがない。`index.lock` 等が残ればErrorで止まり、自動では消さない | M1 |
| T12 | 同期処理中にUnityが起動された場合 | 【v0.4改】§4.4 の中断区分どおりに動く：`git lfs fetch` 中なら中断、`merge --ff-only`・`git lfs checkout`・resolve 中なら完了後に停止。以降の手順は実行されず、`OpenUnsynced` を表示。Unity終了後に自動commitされず、「同期をやり直す／この状態を記録する」が選べる。各手順の直前・最中・直後に起動を発生させて確認する | M1 |

**【v0.3追加】プロジェクト選択のテスト（6件）**

| # | テスト | 期待する結果 | 実施段階 |
|---|---|---|---|
| T13 | スイッチをオフにした後の保全 | 【v0.4改】オフ後、そのプロジェクトに対して、ロックの「解放待ち」の再試行以外のGitコマンド・ネットワークアクセスが実行されない（エンジンのログで確認）。ローカルのファイル、`.git`、未送信コミット、退避ブランチ、サーバーのリポジトリがオフ前と同一。未送信ありで「未送信のまま止める」を選んでも、ロックは条件付きで**解放される**（オフラインなら接続後に解放される） | M3 |
| T14 | ALCOMの一覧の読み取り専用性 | 一覧を読み込んだ前後で、取得元のファイル（またはDB）のハッシュと更新日時が変わらない。ALCOMが使用中（ロック中・書き込み中）でも読み込みが失敗するだけで、ALCOM側に影響しない。【v0.4】`vrc-get.db` を単純コピーしていないこと、`-journal`・`-wal`・`-shm` を作成・変更していないこと、`PRAGMA journal_mode` の実測値を記録すること | M0（Windows・Macの実機で `vrc-get.db` と `vcc.liteDb` を確認）、M3（自動） |
| T15 | 一覧を読めないときのフォールバック | 取得元が無い・壊れている・形式が違う場合に、エラーで止まらず「手動追加は使えます」と表示し、手動追加したプロジェクトが通常どおり同期される。条件を満たさないフォルダ（`ProjectVersion.txt` 無し、重複、`Assets/` の内側）は追加されない | M3 |
| T16 | 同名リポジトリがサーバーにある場合のオン | 対応付けできないとき、ローカル・サーバーのどちらも変更されず、選択肢（別名で登録／別フォルダにclone／やめる）が出る。どれを選んでも既存リポジトリが上書きされない | M4 |
| T17 | サーバーにだけあるプロジェクトのclone | 存在しないか空のフォルダにだけcloneされ、中身があるフォルダは拒否される。LFS・resolveの完了まで「同期完了」と出ない。完了後にALCOM登録の案内が出る | M4 |
| T18 | ALCOM側での削除・移動 | ALCOMの一覧から消えてもファイルとサーバーのデータは消えない。フォルダが無くなったら `Paused(フォルダなし)` になり、パスの付け替え後に同期を再開できる | M3 |

**【v0.4追加】改善勧告への対応のテスト（6件）**

| # | テスト | 期待する結果 | 実施段階 |
|---|---|---|---|
| T19 | 未送信を残して同期オフ → 他PCで編集 → 再開 | オフ時にロックが条件付きで解放され、他PCはロックを取得して編集・pushできる（`StaleSuspected` の奪取を求められない）。このPCの未送信コミットはローカルに残る。オンに戻すとfetchで分岐を検出し、§6.4の競合退避に入り、両方のコミットが残る。他PCのロック取得後にこのPCが解放を再試行しても、他PCのロックは消えない | M3（自動はM2のエンジンで先行） |
| T20 | 初回push の途中失敗と再試行 | ロック取得→LFS送信→push→解放の順で実行される。LFS送信・push・解放の各段階で失敗させても、ローカルcommitが残り、再試行で重複・上書きなく完了する。リモートに別内容の `main` があると、pushせずに止まる。完了後は `Clean`・ロック無しで通常同期に移る | M4 |
| T21 | ALCOM起動中のDB読み取り | ALCOMが書き込み中（`SQLITE_BUSY`）でも待機・再試行し、DBを壊さず、失敗時は前回の一覧・手動追加で動き続ける。`vcc.liteDb` をコピー中に更新された場合は再試行し、解析失敗は読み取り失敗として扱う | M0（実機）、M3（自動・模擬） |
| T22 | 競合復帰の確認画面 | ①②の実行前に、採用する／しないPC、変わる・消える・戻るファイルの一覧、「自動では統合されない」旨、採用しない側の取り出し先が表示される。確認前に作業ツリーが変わらない。「別フォルダに取り出す」で採用しなかった側の状態（LFS実体を含む）を開ける | M3 |
| T23 | 取り込みの部分失敗 | `git init`・雛形配置・リポジトリ作成の各段階の後で失敗させると `OnboardingPartial` になり、残ったファイルが表示される。再試行で完了済み手順が飛ばされ、雛形が二重に追記されない。「取り込みをやめる」でもファイル・リポジトリが消されない | M4 |
| T24 | LFSの復元判定 | 作業ツリーにポインタのままのファイル、サイズの合わないファイル、ローカルストアの壊れたオブジェクトをそれぞれ作ると、`LfsIncomplete` になり「同期完了」が出ない。すべて正常なら `Complete` | M1 |

追加の自動テスト（必須12件とは別）: Forgejo上での独自ref・`--force-with-lease` の挙動、トークンがログに出ないこと、§8.1 の各検査（大文字小文字、NFC/NFD、予約名、長いパス、シンボリックリンク）。

### 15.2 フェーズ

| 段階 | 内容 | 完了条件 |
|---|---|---|
| **M0 手動検証** | 1プロジェクトを手動でリポジトリ化、push、2台目でclone、LFS、`vrc-get resolve`、Unityで開く。**未検証事項の確認**：Forgejo 15.0.11 での独自refの作成・更新・削除、`--force-with-lease`（空の期待値を含む）、LFS pre-pushフックと `git lfs push` の明示実行、トークン権限（Git用・API用）、Visible Meta Files 設定の保存場所、resolve後に追跡ファイルが変わるか、VPM管理パッケージの判定方法。雛形 `.gitignore` を管理ブロック方式に更新。サーバーのブランチ保護とバックアップ先を（了承を得て）決める。【v0.3】**ALCOMのプロジェクト一覧の取得元の実機確認**（ソース調査済み。§10A.2）：Windows・Macの実機で、①`vrc-get.db` が想定の場所にあること（**macOSのパスは推測なので必ず確認**）、`mode=ro` で開いてALCOM起動中も読めること、`SQLITE_BUSY` 時の再試行、`projects` の列（`PRAGMA table_info`）と `type`・`is_valid` の値、読み取りの前後でDBのハッシュ・更新日時が変わらないこと（T14）、②`vcc.liteDb` をコピーして `vrc-get-litedb` で読めること。あわせてForgejo APIでのリポジトリ一覧・`.vcc-git-sync/project.json` 読み取りに要るトークン権限 | T1・T2を手動で通す。上記の未検証事項それぞれに「確認済み／代替案に切り替え」の結論が出ている。【v0.3】Windows・Macの両方で、①（または②）を読み取り専用で読めることをT14で確認できている。読めないOSがあれば、そのOSは「手動追加のみで進める」と決まっている |
| **M1 安全なCLI同期エンジン** | `sync_engine` クレートとCLI（`sync status / pull / push / launch / recover`）。事前検査、操作キュー、ジャーナル、ローカルcommit、ff-only pull、LFS取得・送信の分離、resolve、§2.1の分類、§8の整合性検査、競合退避と復帰（§6.4・§6.5）。ロックはまだ使わない（pushは非forceのみで保護） | T1〜T5（T4のロック確認を除く）、T9〜T12、【v0.4】T24 が自動テストで通る。期待結果はロックが無い前提で判定する。不変条件I-1〜I-3・I-5〜I-8に反する経路がないことをレビュー |
| **M2 ロックとオフライン処理** | ロックref（§6.2）、心拍、push直前の所有権確認、`StaleSuspected` と明示的奪取、`Lost`/`Unknown` の扱い、オフライン中の送信待ちと再接続処理 | T6〜T8 と【v0.4】T4のロック部分が自動テストで通る。M1のテストもすべて通る（I-4を含む全不変条件）。T19のエンジン部分（オフ相当の解放と再開時の分岐検出）をCLIで先行確認 |
| **M3 常駐アプリ** | VRCLibManのテンプレートからTauriアプリを作る。トレイ（§4.2の表示状態）、自動起動、設定画面、通知、トークンの登録、Unity監視、競合の復帰画面。【v0.3】**プロジェクト一覧**（§10A.3）：ALCOMの一覧の読み取り（M0で確定した取得元）と手動追加、**リポジトリ化済みのプロジェクトの同期スイッチ（オン／オフ、§10A.5）**、登録軸の状態表示、ALCOM側での削除・移動の扱い（§10A.6）、サーバーにだけあるリポジトリの一覧表示（cloneはM4） | T1〜T12 の自動テストが引き続き通る。実機の2台でT1・T2・T3・T12を手動で確認。ログインすると起動し、トレイで状態がわかる。【v0.3】T13・T14・T15・T18 が通る。【v0.4】T19・T21・T22 が通る。実機で、ALCOMに登録済みのプロジェクトが一覧に並び（または手動追加でき）、スイッチのオン／オフで同期の開始・停止ができ、オフでデータが消えないことを確認 |
| **M4 オンボーディング** | 取り込みウィザード（§8.1の検査、Forgejo APIでのリポジトリ作成、雛形の配置、初回push）、2台目での「サーバーからプロジェクトを選んでclone」。【v0.3】これらを**一覧のスイッチから起動する**形にする：未取り込みのプロジェクトのオン（§10A.4 A）、同名リポジトリの扱い（同 B）、サーバーにだけあるプロジェクトのオンでclone＋ALCOM登録の案内（同 C） | ブラウザを開かずにプロジェクトを追加できる。§8.1で止めるべき問題を含むテスト用プロジェクトで、取り込みが止まる。T10を取り込み経由でも確認。【v0.3】T16・T17、【v0.4】T20・T23 が通る。実機で、Windowsでスイッチをオン→MacBookの一覧に「サーバーにあります」と出る→スイッチでclone→ALCOMに1回登録→T1・T2と同じ確認、が手動のGit操作・ブラウザ操作なしで通る |
| **M5 起動前同期の統合と拡張** | 「同期してUnityを起動」の仕上げ（M3で基本形は入れる）、保存停止後の途中push（M-01）、Unityエディタ拡張による保存検知、WIPコミットの整理（M-02）、Unity Accelerator、LFSロック、リストア手順の試行 | 追加機能ごとに、T1〜T24 の再実行で回帰がないこと |

**注**: 「同期してUnityを起動」はC-01（Critical）なので、基本形（§10.1の手順1〜6）は**M3の常駐アプリに含める**。CLIの `sync launch` としてはM1で先に作る。M5では、通知文言やエディタの自動選択などの仕上げだけを行う。レビューのフェーズ表では「起動前同期の統合」がM5にあるが、Critical項目をM5まで遅らせないためにこう解釈した。

---

### 15.3 【v0.4追加】M0で確認する事項の一覧（設計固定後の検証範囲）

v0.4 で設計をいったん固定し、以下を M0 の実機検証で確かめる。結果が想定と違った項目は、記載した代替に切り替え、該当の節だけを改訂する。

| # | 確認事項 | 該当 | 想定と違った場合の代替 |
|---|---|---|---|
| V1 | Forgejo 15.0.11 が独自ref `refs/vcc-git-sync/lock` の作成・更新・削除を受け付けるか | §6.2 | `refs/heads/vcc-git-sync/lock` |
| V2 | `--force-with-lease`（空の期待値を含む）が期待どおり成功・拒否するか、2台同時取得で片方だけ成功するか | §6.2 | ロック方式の見直し（§21） |
| V3 | `main` の無い空リポジトリにロックrefを先に作れるか、既定ブランチの扱いに影響しないか | §10A.4 A | 初回pushだけ「`main` 作成→直後にロック取得」（根拠は §10A.4 A） |
| V4 | LFS: pre-pushフックと `git lfs push` の二重実行、トークン認証での送受信、`git lfs fetch`／`checkout` の分離 | §7, H-05 | `git lfs pull` に戻し、中断区分を「中断しない」に変更 |
| V5 | LFSの復元判定（`git lfs fsck` の対象範囲、`--pointers` 等の有無、サイズ照合で足りるか） | §7.1 | ハッシュ照合を追加、または対象を変更 |
| V6 | トークン権限（Git用 `write:repository`、APIのリポジトリ一覧・作成・ファイル取得） | §3.1 | 権限を最小限追加 |
| V7 | `vrc-get.db` の場所（Windows・**macOSは推測**）、`mode=ro` でALCOM起動中に読めるか、`SQLITE_BUSY` 時の再試行、`PRAGMA journal_mode`（ソース調査では非WAL）、`projects` の列と `type`・`is_valid` の値、読み取りでDB・`-journal`・`-wal`・`-shm` が変わらないこと | §10A.2 | Backup API での複製、②、または③（手動追加のみ） |
| V8 | `vcc.liteDb` のコピー読み取り（VCC・ALCOM起動中のコピーの整合性、ログファイルの有無） | §10A.2 | そのPCは③（手動追加のみ） |
| V9 | Visible Meta Files 設定の保存場所 | §8.1 | 検査対象ファイルを変更 |
| V10 | `vrc-get resolve` が `vpm-manifest.json`・`packages-lock.json` を書き換えるか、VPM管理パッケージの判定方法 | §12, §2.1 | 書き換えを無視する差分判定、判別不能として追跡 |
| V11 | Unityの起動検知（Windows・macOSでの `-projectPath` 取得、lockfile）と、同期中の起動時の中断区分が実機で意図どおりか | §4.4 | 監視間隔・判定方法の調整 |
| V12 | 「別フォルダに取り出す」（`git worktree add` ＋ LFS）がWindows・macOSで動くか | §6.5 | 一時cloneで取り出す |
| V13 | サーバー側：`main` のブランチ保護とバックアップ先（了承を得て設定） | §6.6, §11 | — |

---

## 16. Medium項目の採用・保留

| 項目 | 判断 | 内容 |
|---|---|---|
| M-01 自動pushのタイミング | **採用** | MVPは **Unity終了時の自動commit・pushのみ**。保存停止5分後の途中pushはM5へ（ファイル監視ではUnityの保存完了を確実に判定できないため）。エディタ拡張による保存検知もM5で検討 |
| M-02 WIPコミット | **採用** | 初期段階では自動squashをしない。復旧のしやすさと実装の単純さを優先する。途中pushが無いMVPではWIPコミット自体がほぼ発生しない |
| M-03 Forgejo認証 | **採用** | Git用とAPI用の必要権限をM0で個別に検証する。トークンをログ・引数・エラーに出さない（§3.1） |
| M-04 VPMリポジトリ設定 | **採用** | 自動登録はせず、表示して確認を得てから追加する（§12.1） |
| M-05 クロスプラットフォーム互換性 | **採用** | §8.1 の検査とテストに組み込む。シンボリックリンクはMVPでは非対応（検出して止める） |

---

## 17. リスクと未確定事項（v0.1から更新）

- 【解決】自動pushのタイミング → M-01により、MVPはUnity終了時のみ（ユーザーの最終確認は §18）。
- Unityを開いたままの途中push（M5）では、保存されていないシーンは含まれない。保存検知を正確にするにはエディタ拡張が必要で、プロジェクトに入れるとリポジトリが汚れる。
- 巨大なシーンや `.asset` を、LFSと通常のGitのどちらに入れるか。LFSの容量（空きは約256GB）の見積もり。
- 購入したアセットを自前のサーバーに置くことのライセンス面（個人の非公開リポジトリなので一般には問題になりにくいと考えるが、要確認）。
- ALCOMへのプロジェクト登録の自動化はMVP外（`experimental-vcc` 機能が必要）。ALCOMの「既存のプロジェクトを追加」を手で1回行う。
- 3台目（サーバー）を編集に使わない前提でよいか。
- vrc-get CLIを各PCに入れてもらう（winget、Homebrew）か、アプリに同梱するか。
- 競合の手作業での統合（部分的な取り込み）の支援はMVP外。
- 【v0.3】**ALCOMのプロジェクト一覧の取得元はソース調査済みだが実機未確認**（§10A.2、M0で確認。特にmacOSのパスは推測）。`vrc-get.db` の列はALCOMの更新で変わり得るので、`PRAGMA table_info` で確認し、読めなくなっても手動追加で動き続ける作りにした。
- 【v0.4】他PCでの編集を意図的に防ぎたい場合の仕組み（使用予約など）は、同期スイッチとは別の機能としてMVP外にした。
- 【v0.4】同期オフ時にロックを解放するので、未送信を残してオフにした後に相手が編集すると、再開時に必ず競合退避と手動の選択になる（データは失われない）。
- 【v0.3】サーバー上の同期用リポジトリを `.vcc-git-sync/project.json` で見分ける方式は、APIの呼び出し回数がリポジトリ数に比例する（個人利用の数十件なら問題ないと見込む）。

---

## 18. ユーザーに決めてほしい論点（v0.2で更新）

- **自動pushのタイミング**: レビューに従い、MVPは「Unity終了時だけ」で進めてよいか（途中pushはM5）。
- **起動の習慣**: 今後はALCOMの「開く」の代わりに、このアプリの「同期してUnityを起動」を使う運用でよいか（ALCOMから開いても警告が出るだけで壊れない）。
- **ロックの期限**: 「期限切れ疑い」を出すまでの時間（案は30分）。自動奪取はしない前提。
- **競合の復帰方法**: §6.5 の「相手を採用／このPCを採用／あとで決める」の3択でよいか。
- **サーバー変更（M0で実施、要了承）**: Forgejoの `main` にブランチ保護（force push・削除の禁止）を設定するか。バックアップの保存先（別のサーバーのストレージか外付けディスクか）。
- **アプリの形**: VRCLibManをテンプレートにした別アプリ（推奨）でよいか。
- **vrc-get CLI**: 各PCに自分で入れるか、アプリに同梱するか。
- **シーンなどYAMLアセットの扱い**: 通常のGit（差分が見られる）にするか、LFSにするか。
- **最初に対象にするプロジェクト**: M0の手動検証に使う1つ。
- 【v0.3】**UIの形**: §10A.7 の「最小UI（トレイ＋一覧＋設定）」でよいか（推奨。スイッチの要件を満たすのはこちら）。
- 【v0.3】**clone先の既定フォルダ**（`clone_root`）: WindowsとMacBookそれぞれ、どこにするか。
- 【v0.3】**オフにするとき未送信がある場合**: 既定の選択を「送信してから止める」にしてよいか。
- 【v0.3】**リポジトリ名の付け方**: フォルダ名から自動生成（変更可）でよいか。

---

## 19. v0.2 の変更点（v0.3以降の変更は §22）

| 区分 | 変更 | 該当 |
|---|---|---|
| 新設 | 設計上の不変条件8件を受け入れ基準として冒頭に置いた | §0 |
| C-01 | 「同期してUnityを起動」を追加。ロック取得→fetch→pull→LFS→resolve→起動の順。失敗時は再試行／古い状態で起動／起動しないを選択。外部起動は検知・警告を維持し、事前同期の有無を区別して表示 | §10 |
| C-02 | 競合退避を6手順で定義（未コミットの保全、一意な退避ブランチ、送信、自動同期停止、通知、復帰）。オフライン時はローカル退避のみ。復帰は2択＋保留 | §6.4, §6.5 |
| C-03 | ロック所有者をインストールUUIDに変更。取得・更新・解放をCASに。push直前の所有権再確認。TTL超過は「期限切れ疑い」で自動奪取しない。`ls-remote`／明示refspecで取得。最終的な保護はnon-ff拒否と明記 | §3.2, §6.1〜6.3 |
| C-04 | `Packages/` を「既定で追跡、VPMで復元できるものだけ除外」に反転。管理ブロック、3分類、取り込み時の無視ファイル検査 | §2.1 |
| H-01〜H-06 | 事前検査、操作の直列化、4軸の状態モデル、整合性検査、LFS送信の分離と取得失敗時の扱い、バックアップ方針をMVP要件に追加 | §4.1, §5, §7, §8, §11 |
| 変更 | non-ff拒否時の「pullし直してpush」を廃止し、競合退避へ | §9 |
| 変更 | 状態遷移図を mermaid で書き直し（競合・オフライン・ロック喪失・復旧・同期途中の起動を含む） | §4.3 |
| 新設 | 各Git操作の前提条件と失敗時動作の表 | §7 |
| 変更 | フェーズをM0〜M5に組み替え（ロックをM2へ前倒し）。完了条件に必須テスト12件を対応付け | §15 |
| 明記 | Medium 5項目はすべて採用 | §16 |
| 維持 | 1プロジェクト1リポジトリ、Git CLI利用、Unity起動中の自動pull禁止、自動マージ・force push禁止、エンジンとGUIの分離、VRCLibManテンプレート化 | — |

## 20. 採用しなかった提案・案とその理由

| 提案・案 | 採用しなかった理由 |
|---|---|
| TTL超過時のロック自動奪取（v0.1の案） | 通信断やMacBookのスリープで心拍が止まっただけの場合に、相手の作業を上書きする方向へ進むため（C-03）。ユーザーの1操作で済むので自動化の利点が小さい |
| non-ff拒否時に自動でpullし直してpush（v0.1の案） | 未送信コミットがある状態ではpullがマージかrebaseになり、Unityアセットの自動マージになるため。競合退避に一本化した |
| 競合時に作業ツリーを退避ブランチへ切り替える方式 | ファイルが書き換わり、Unityやユーザーから見た状態が変わる。ブランチrefを作るだけにして作業ツリーに触れないほうが予測しやすい |
| ロック確認と `main` push を不可分にする仕組み（サーバー側フック、独自のロックサーバー等） | 実装・運用の複雑さが大きい。non-ff拒否で「上書きはされない」ことは保証できるので、2台運用では協調的ロックで十分と判断 |
| ALCOM起動中は同期を止める | ALCOMは常時開いていることが多く、同期がほぼ動かなくなる。警告と resolve 後の再確認にとどめた |
| 途中push（保存停止N分後）をMVPに入れる | M-01のとおり、保存完了を確実に判定できない。M5へ |
| WIPコミットの自動squash | M-02のとおり、履歴の書き換えは復旧性を下げる |
| VPMリポジトリの無条件自動登録 | M-04のとおり、取得元URLを無条件に信頼しない |
| レビュー表どおり「起動前同期の統合」をM5に置く | C-01はCriticalなので、基本形をM1（CLI）とM3（常駐アプリ）に前倒しした。M5は仕上げのみ |
| 複数プロジェクトの並列転送 | 2台・個人利用では利点が小さく、負荷と障害の予測が難しくなる |

## 21. 残るリスク

- **ロックは協調的な排他にすぎない**。両PCが同時に開いて編集することは止められず、その場合は競合退避と手動の選択になる（データは失われないが、片方の作業をUnity上で手で移す必要がある）。
- **Forgejo 15.0.11 の挙動が未検証**: 独自refを受け付けない、`--force-with-lease` が期待どおり動かない、LFSの認証で問題がある、などがM0で判明すれば、ロックの実装方式（ブランチ名への変更など）を見直す。
- **Unityの保存漏れ**: Unityが保存していないシーンは同期されない。Unityが異常終了した場合は、その時点でディスクにある内容だけが同期される。
- **同期途中でUnityが開かれた場合**、Unityがインポート途中のファイルを読む可能性がある。自動commitを止めて要確認にするが、Unity側のキャッシュ（Library）の再インポートが必要になることがある。
- **VPM管理パッケージの判定**が不完全な間は、余分なパッケージを追跡してリポジトリが大きくなる可能性がある（安全側に倒した結果）。
- **resolve がマニフェストを書き換える**場合、毎回 `Dirty` になって余計な競合の原因になり得る（M0で検証）。
- **バックアップが未整備**: サーバーのディスク故障、誤削除の同期、Forgejoの破損に対しては、§11のバックアップを設定するまで無防備。それまではALCOMの手動バックアップを続ける必要がある。
- **ユーザーが手でGit操作をした場合**（別ブランチへの切り替え、rebase等）は、エンジンはErrorで止まるだけで、自動では戻さない。
- **時計のずれ**: 「期限切れ疑い」の判定に相手の時刻を使うため、PCの時計が大きくずれていると表示が不正確になる（自動奪取しないので、データには影響しない）。
- 【v0.4】**Unity起動の競合は完全には防げない**: 確認直後の外部起動はあり得る。中断区分（§4.4）と、Unity終了後の要確認で被害を抑えるが、Unityが書き出し途中のファイルを読む可能性は残る（I-3を「開始しない・検知して止める」に改めた）。
- 【v0.4】**ALCOMのDBの読み取り**: 読み取り専用接続でも、ALCOMの将来の変更（WAL化、スキーマ変更）で読めなくなる可能性がある。その場合は手動追加にフォールバックする。`vcc.liteDb` のコピーは最新でない可能性がある。
- 【v0.4】**競合復帰は内容を統合しない**: 確認画面と「別フォルダに取り出す」で復旧経路は示すが、両方の変更を1つにまとめる作業はユーザーの手作業になる。
- 【v0.4】**取り込みの部分失敗の残骸**: 自動ロールバックしないので、やめた取り込みのファイル（`.git` 等）と空リポジトリが残る。消すのはユーザーの判断になる。

---

## 22. 変更履歴

### 追記（2026-11-04）M3a の範囲

新しい版番号は付けない。M3a は常駐アプリの土台だけを作る。トレイ、ALCOM のプロジェクト一覧、プロジェクトごとのオン／オフまで。競合画面、自動起動、通知、トークン登録、Unity 監視、「同期してUnityを起動」の仕上げ、Forgejo の作成と clone、心拍ループは入れない。迷った点は次のとおり安全側にした。

| 判断 | 安全側 | 延期するもの |
|---|---|---|
| 一度もオンにしていない ALCOM のプロジェクト | 一覧には出す。設定ファイルには書かない。既定はオフ | — |
| オンにできるフォルダ | マーク済みサンドボックスで、`.git` が実ディレクトリ、HEAD が `refs/heads/main`、`origin` の URL が既にあるものだけ。`origin` に `https://user:token@...` のような認証情報がある場合はオンにしない（URL は設定へコピーしない） | 未取り込みの `git init`、リモート作成、初回 push は M4（§10A.4） |
| オンにした直後 | `enabled = true` と、既にある `origin` の URL、`branch = "main"`、出どころを書くだけ | 取得、送信、心拍、ロック取得は常駐ループまで始めない |
| オフ | `enabled = false` だけを書く。ファイル、`.git`、リモート、`project_id` は残す。Git もネットワークも動かさない | §10A.5 の未送信確認と条件付きロック解放。中途半端な解放が他人のロックを消すのを避ける |
| 実フォルダのスイッチ | オンは拒否し、グレー表示で理由を出す。オフは、誤って `enabled = true` になった行をフラグだけで戻せる | サンドボックス以外をオンにできるのは、常駐同期を実プロジェクトへ開く段 |
| 手動追加と一覧から外す | 追加はマーク済みサンドボックスだけを `source = "manual"`、`enabled = false` で設定に書く。外すのは設定の行だけ。オンのまま（フォルダがある場合）は外せない。フォルダが無い行は、設定の行だけ外せる | ALCOM への登録案内は M4 |
| 設定ファイルの場所 | プロジェクトの外、かつ ALCOM／VCC のデータベースの外。Windows は `%LOCALAPPDATA%\vcc-git-sync\config.toml`。それ以外は `$XDG_CONFIG_HOME/vcc-git-sync/config.toml`、未設定なら `~/.config/vcc-git-sync/config.toml`。`--config` と `VCC_GIT_SYNC_CONFIG`、一覧の場所は `--root` と `VCC_GIT_SYNC_VCC_ROOT` | `clone_root`（`D:/VRC` を含む）は作らないし、M3a では書かない |
| 一覧が読めない、設定が壊れている | アプリは止めない。「ALCOMの一覧を読めませんでした（手動追加は使えます）」を出し、手動分の表示は維持する。壊れた設定は書き換えない | 前回一覧のキャッシュは持たない（古いパスを誤ってオンにしない） |
| 読み込み時の出どころ更新 | 画面上は ALCOM の一覧を優先する。設定ファイルは読み込みだけでは書き換えない。`source` を `alcom` に揃えるのは、次にその行をユーザーが操作したとき | — |
| Unity や Git の途中 | `Temp/UnityLockfile`、`.git/index.lock`、merge／rebase／cherry-pick／revert の印があるときは、オンにもオフにもしない | プロセス監視そのものは M3 の残り |
| トレイの文言 | 同期オンが 0 件なら「停止中」。1 件以上なら「同期オン N 件」。説明は「自動の取得・送信はまだ行いません」 | 「同期済み」は、実際の Git 状態を読む段まで出さない |
| ウィンドウを閉じたとき | 隠すだけで、プロセスは残す。終了はトレイの「終了」だけ。起動時に一覧を読めなくてもプロセスは落とさず、トレイは「停止中」にする | 自動起動は M3 の残り。閉じただけで同期を始めない |
| トレイのメニュー | 画面と同じ API で、最後に読み込んだ設定ファイルと一覧の場所を使う。メニューは差し替えず中身だけ更新する（Linux では一度付けたメニューを差し替えられない）。説明文はメニューの先頭にも出す | ツールチップが無い環境でも「同期済み」とは書かない |
| 操作の入口 | コアの同じ API を CLI（`vcc-git-sync app`）と Tauri から呼ぶ。設定の正本は一つ | UI は日本語。M3a の画面は Tauri の WebView に載せる静的 HTML で、Vite も React も使わない。VRCLibMan の画面一式は、一覧以外の M3 画面まで使わない |
| Tauri の版 | 2.11.6。宣言された Rust は 1.77.2 なので、このワークスペースの 1.83 でビルドできる。2.12 以降とその依存（Rust 1.85 / 1.90）は使わず、解決が上にずれないよう依存の版を固定する | Rust を上げてから画面ツールキットを更新する |
| Windows のリソースアイコン | バンドルは作らない。`icons/icon.ico`（32×32、32bit の BMP 形式）だけを同梱する。tauri-build は Windows 向けビルドで、このファイルが無いとリソース生成に失敗する | 配布用の各サイズのアイコン一式は、インストーラを作る段まで作らない |

§15.2 の M3 完了条件のうち、M3a が満たすのは一覧とオン／オフの土台（T14 の読み取り専用、T15 のフォールバック、オフでファイルを消さないこと）までである。T13 のロック解放、T18 のパス付け替え、T19、T21、T22 は M3a の完了条件にしない。

### 追記（2026-11-04）Windows の PC での M3a 実機のあと

新しい版番号は付けない。実機は合格（データ消失なし、ALCOM のデータベース不変）。残った指摘は次のとおり安全側にした。

| 判断 | 安全側 | 延期するもの |
|---|---|---|
| `app` の `--config` と `--root` | サブコマンドの前でも後でも受け付ける（`--json` と同じ） | — |
| 設定の `remote` | Git の config はバックスラッシュを `\\` と書く。読むときに1回だけ戻し、TOML へは値として1本の `\` を書く。一覧の読み込みでは設定を書き換えない | 既に二重になった行は、次にオンにしたとき Git の値で置き換わる |
| `origin` の値の読み方 | `git config --get` と同じ値にする。引用は `"` だけで、値の途中でも切り替わる。`'` はただの文字として残す。引用の外の `#` と `;` からはコメント。行継続、閉じていない `"`、不明なエスケープ、制御文字を含む値はオンにしない。`'` で包まれていても URL に認証情報があればオンにせず、設定へコピーしない | 行継続の読み取りは必要になるまで作らない |
| オンにできない行の札 | 「未同期（スイッチで開始）」は `switch_enabled` が真の行だけ。それ以外の未登録は「未同期（このままではオンにできません）」。ボタンは出さない | — |
| JSON の二つの真偽値 | `switch_enabled` は「オンにしてよいか」。`can_disable` は「記録済みのオンをフラグだけで消してよいか」。互いに反転しない。オンの行は通常 `switch_enabled = false` かつ `can_disable = true`。Unity や Git の途中は両方とも false | — |
| コンソール窓 | デバッグビルドも含め `windows_subsystem = "windows"`。トレイアプリの画面はウィンドウとトレイだけ | 診断ログのファイル出力は常駐ループと一緒 |
| トレイの「終了」 | メニュー id が `quit-<世代>` のときだけ終了する。`quit` そのものや説明行は無視する。この判定はウィンドウなしでテストする | 実機のオーバーフローメニュー操作 |

`switch_enabled` が真でも、オンはこれまでどおりマーク済みサンドボックスかつ `main` と `origin` があるフォルダだけに限る。

### 追記（2026-11-04）M3b の範囲

新しい版番号は付けない。M3b は常駐アプリがエンジンを実際に回す段。PR は コア → IPC → UI の順（コア＝`autosync`・`conflict`・`credentials`・`autostart`・`identity`）。迷った点は次のとおり安全側にした。

| 判断 | 安全側 | 延期するもの |
|---|---|---|
| 自動同期の単位 | オンのプロジェクトごとに `ProjectSyncer` を1つ。時計もスレッドも持たず、呼び出し側が `now` を渡す（テストは時計を進めるだけで debounce・定期 pull・再試行を検証する）。常駐側は `SyncHub` が全部を持ち、ワーカースレッド1本で回す | プロジェクトごとのスレッド分離（直列で十分な数のため） |
| 変更監視 | `notify` 6.1.1（Rust 1.83 で解決できる版）。ルートは非再帰、直下のフォルダは再帰。`.git`・`Library`・`Temp`・`Logs`・`obj`・`Build(s)`・`MemoryCaptures` は監視もしないし、変化があっても push を始めない（巨大な Unity プロジェクトで inotify の上限を使い切らないため）。直下に増えたフォルダは20秒ごとの再走査で拾う。変更の有無の最終判定は従来どおりエンジンの `git status` | 保存停止後の途中 push は M5 のまま |
| debounce と定期 pull | 静かな時間が `debounce_seconds`（既定20秒）続いたら `push` を1回。`pull_interval_seconds`（既定600秒）ごとに `pull`。送る変更が待っている間は pull しない（エンジンのローカル commit は push の経路に一本化）。`ProjectSyncer` を作った直後（アプリの起動、同期オン、設定の保存による作り直し）は最初の1回を必ず回すが、未コミットの変更が無ければ debounce を待たずにすぐ回す。待つのは実際に変更があるときだけで、何も保存していないのに「保存が落ち着くまで待機中」とは出さない（2026-12-02）。設定は設定ファイルの隣の `settings.json`（`config.toml` の手書きパーサは触らない） | 設定画面からの変更は UI の PR |
| Unity 起動中 | `Temp/UnityLockfile` かプローブで Unity ありと見えたら、pull・commit・push のどれも始めない（エンジンも同じ判定で `UnityOpen` を返す）。変更の印は残し、Unity が閉じたのを検知した最初の tick を「変更あり」として扱い、静かな時間のあとに送る（§15.2 の「Unity 終了時に push」） | プロセス一覧からの検知（`-projectPath`、V11）は実装済み。macOS は 2026-12-01 に本物の Unity で確認（`docs/MAC-RESULTS.md`）。Windows の実機での確認は残る |
| ロック | 常に有効。`ProjectSyncer` は `engine_lock(true)` と `allow_locked_push(false)` を強制する。`--allow-locked-push` は CLI に残るが、UI にも常駐側にも出さない。他 PC のロックや読めないロックでは送らず、変更はローカルに残し、ロック通知を1回出し、`retry_seconds` ごとに再試行する。自動では奪わない | 奪取の UI（M5 以降） |
| 両方の PC が別々のファイルを編集した場合 | 分岐としてエンジンが競合退避する（§0 I-5。自動マージ禁止）。競合画面ではファイルごとの既定が「片側だけの変更はその側」なので、全部 `conflict: false` ならボタン1つで両方を採用できる。自動では確定しない | 「衝突するパスが無いときだけ自動で採用する」オプトインは、使ってみて煩わしければ検討 |
| 競合 | 通知を1回出し、そのプロジェクトは一時停止（自動の commit・push・pull を止める）。解決は `conflict::view`（プレビュー、作業ツリーは変えない）と `conflict::apply`（衝突するパスの選択が全部そろっていないと実行しない。中身は `recover --choose per-file --plan --confirm` と同じ）。一時停止の解除は、解決の完了通知か、定期の `status` 再点検（CLI で解決した場合）。完了通知を受けた時点で、画面とトレイが読む状態はすぐ解除後のもの（`idle`）にする。ワーカーが別のプロジェクトの同期中でも、解除のあとの1回目の push の途中でも、古い「競合（選択が必要）」を出し続けない（`HubHandle::resolved`、2026-12-02） | 行の中の統合は引き続き対象外 |
| 通知 | 競合・ロック・オフライン・エラーの4種。同じ状態の間は1回だけ（tick ごとに出さない）。成功すると記憶を消すので、次に同じ状態になれば再び出る。Unity 起動中の待機は通知しない（異常ではないため）。整合性検査で commit が止まった場合（`.meta` 欠落など）はエラー通知にそのまま理由を出す。オフラインの通知は、送る変更があるとき「変更はこのPCに残してあります。つながったら自動で送ります。」、定期の取得だけが失敗して送るものが無いとき「最新の内容を取得できませんでした。このPCに送る変更はありません。つながったら自動で取得します。」（2026-12-02） | OS のトースト表示（IPC/UI の PR と Windows の PC での確認） |
| トークン登録 | `git credential approve` に標準入力で渡す。URL・コマンドライン・ログ・自前ファイルに載せない。ヘルパーが無い、または `store`（平文ファイル）のときは登録を拒否して何も保存しない。状態の確認は `git credential fill` の結果から「パスワードがあるか」だけを返す（値は返さない）。`GCM_INTERACTIVE=never` と `GIT_TERMINAL_PROMPT=0` で、確認のたびにサインイン画面が出るのを防ぐ | Windows の Credential Manager 実機（Windows の PC で確認） |
| 自動起動 | 既定オフ、オプトイン。Windows は `HKCU\...\Run` の値 `vcc-git-sync`、macOS は `~/Library/LaunchAgents`、Linux は `autostart/*.desktop`。いずれもユーザー単位で管理者権限は不要。起動引数は `--background`（ウィンドウを出さずトレイだけ）。実在の状態を読み戻して表示する（フラグを別に持たない） | Windows のレジストリ実機（Windows の PC で確認） |
| インストール ID とホスト名 | CLI と常駐で同じ `identity` モジュール（クローン単位の `.git/vcc-git-sync-install-id`）。サンドボックスのコピーが ID を引き継がない | PC 単位の ID への統合（M4） |
| オンの対象 | 引き続きマーク済みサンドボックスのコピーだけ（M3a の拒否はそのまま）。実プロジェクトでは常駐の同期は始まらない | 実プロジェクトを開く段は別の判断 |

### 追記（2026-11-04）M3b の IPC 層

| 判断 | 安全側 | 延期するもの |
|---|---|---|
| 呼び出しの入口 | Tauri のコマンドは `service::AppService` への転送だけ（同期ワーカー、通知ログ、競合画面、トークン、自動起動、設定）。ウィンドウ無しでテストできる | — |
| 同期が使う設定の場所 | 起動時の既定の設定ファイル（`VCC_GIT_SYNC_CONFIG` / `VCC_GIT_SYNC_VCC_ROOT` を含む）。画面から渡される `config` / `root` は一覧の表示と切り替えにだけ使い、同期の対象は変えない | 画面側での設定場所の切り替えを同期に反映する（必要になったら） |
| 起動する対象 | レジストリが「オン・フォルダあり・マーク済みサンドボックス・`main` と `origin` あり」と報告した行だけ。設定ファイルに `enabled = true` と手書きされた実プロジェクトは始めない（テストで確認） | — |
| 競合画面の入口 | 同期が始まっているプロジェクトだけ。それ以外のパスは拒否。選択が足りなければ実行しない | — |
| OS の通知 | `tauri-plugin-notification` 2.3.0（Rust 1.77.2 宣言）。ウィンドウ内の通知一覧とトレイのツールチップにも同じ内容を出す。トレイの文言は実際の状態から作り、「同期済み」は全プロジェクトが成功した周期を持つときだけ。「要対応」の説明は止まっている理由ごと（競合、同期途中の Unity、Unity の異常終了の疑い、フォルダなし）に何をすればよいかを書き、種類が混ざるときだけまとめて書く。トレイのメニューの1行目は、ふだんは「変更を自動で送り、定期的に取得します。」（2026-12-03 に「常駐アプリが」を外した）、要対応・エラー・ロック待ち・オフライン・Unity 起動中の間は「<ラベル>：<説明>」に3秒ごとに差し替える（2026-12-02） | Windows のトースト表示（Windows の PC で確認） |
| 設定の範囲 | debounce は 5〜3600 秒、定期 pull は 30〜86400 秒、再試行は 10〜3600 秒に丸める。サーバー URL とユーザー名は非秘密として `settings.json` に置き、トークンは置かない | — |
| `--background` | 自動起動の引数。ウィンドウを隠してトレイだけにする | — |

### 追記（2026-11-04）ファイルごとの採用

新しい版番号は付けない。ユーザー決定: 競合時はファイル単位でどちらを採用するか選ばせ、PC・変更日時・コミット・変更種別・サイズ等のメタデータを見せる。UI は M3 アプリ、M1 の CLI テキストプレビューが土台。§6.5 に選択肢④、終了コードの表、ロックの抜け道と `main` ブランチの判断を書いた。エンジンは `sync recover --choose per-file --plan <JSON>`（`--confirm` 必須）で、②と同じ2親コミットを非forceで作る。両方で結果が違うパスは `conflict: true`、片側だけは `conflict: false`。確認前は作業ツリーを変えない。採用しない側は退避ブランチと第1親・第2親、および LFS に残る。行の中を混ぜる統合は引き続き対象外。

### 追記（2026-12-01）M4 の範囲

新しい版番号は付けない。M4 はスイッチからの取り込み（§10A.4 A）、同名リポジトリ（B）、サーバーにだけあるプロジェクトの clone（C）と、一覧②（§10A.3）。PR は コア（`forgejo`・`onboard`、`integrity::inspect_intake`、`git_ops::clone_repository`、`sandbox::mark_clone`、一覧の行）→ IPC → UI の順。ユーザー決定（2026-12-01）: 実フォルダは「コピーを作って取り込む」、同名は設計どおり3択、取り込みは確認1回で最後まで、clone 先は設定の既定フォルダ＋確認画面で変更可。迷った点は次のとおり安全側にした。

| 判断 | 安全側 | 延期するもの |
|---|---|---|
| 取り込める対象 | マーク済みサンドボックスと、このアプリが clone したフォルダ（印の `kind = "clone"`、`source` は URL）だけ。ALCOM の実フォルダは「コピーを作って取り込む」で読むだけにし、コピー（Library・Temp・Logs・obj を除く、シンボリックリンクは作らない）を取り込む。元のフォルダと ALCOM のデータベースには書かない | 実フォルダを直接取り込む段は別の判断 |
| スイッチと取り込みの関係 | `registry::set_enabled` は今までどおりフラグだけで、取り込みはしない（未取り込みの行では「取り込み」を案内して拒否）。行に `onboard`（`onboard`／`copy`／`retry`）を足し、画面はこれを見て確認画面を開く。取り込みが成功してから呼び出し側がオンを記録する | — |
| 確認画面（§8.1） | 書き込みなしで作る。一時フォルダの Git ディレクトリ（`--git-dir` を外に置き `--work-tree` をプロジェクトに）で、初回 commit に入るファイル、LFS の件数とサイズ、無視されるものを数え、その一覧に §8.1 を当てる。止める: Visible Meta Files・Force Text がオフ、`Assets/` のファイルとフォルダの `.meta` 欠落、シンボリックリンク、Windows の予約名・禁止文字・末尾のピリオドや空白、大文字小文字・Unicode 正規化だけが違う名前、入れ子の Git リポジトリ、`ProjectVersion.txt` が無い。警告（孤立 `.meta`、NFD、長いパス、LFS 外の大きなファイル、判別できないパッケージ、無視されるもの）は表示して、「初回送信」1回で進む。止めたときは何も書かない | 相手 PC に無い Unity バージョンの警告（相手 PC の情報を持たない） |
| 実行時の再検査 | 実行の最初に確認画面と同じ検査をやり直す（止まれば何も書かない）。`git init` の後、commit の前に §8.1/§8.2（`inspect_project`）を実際のインデックスにもう一度当て、止める問題があれば commit せずに「途中」にする | — |
| 同名リポジトリ（B） | 大文字小文字を区別せずに同名とみなす（Forgejo と同じ。409 も同名として扱う）。確認画面で先に調べ、同名なら何も書かずに3択（別の名前／別フォルダに clone／やめる）。代わりの名前 `<名前>-2`〜`-9` の空きを提案。名前だけでは結び付けない。前回の取り込みで作ったリポジトリ（ジャーナルの ID が一致）だけは同名でも続きに使う | — |
| リポジトリの作成 | 非公開、`auto_init` なし、既定ブランチ `main`。作ったリポジトリの ID と URL をジャーナルに記録し、`origin` に設定する。再試行では ID が一致するときだけ作成を飛ばす。同名で ID が違うものが現れたら止める（上書きしない） | — |
| トークンの権限 | Docker の Forgejo 15.0.11 で確認: `write:repository` だけのトークンは `/repos/search`・リポジトリの取得・raw・Git（clone・push・LFS）は通るが、`GET /user` は `read:user`、`GET /user/repos` も `read:user`、`POST /user/repos`（作成）は `write:user` が無いと 403。一覧は `/repos/search` を使い、`/user` を拒否されたら資格情報のユーザー名で代わりにする。その場合は作成もできないので、確認画面で何も書かずに止め、「user: 読み書き（write:user）」を足すよう案内する。M0 の記録（本番のサーバーでは `write:repository` だけで作成も通った）と食い違うので、本番のサーバーで確かめる。ブラウザのサインイン（GCM の OAuth）はこの制限を受けない | — |
| API の認証 | 秘密は `git credential fill`（ユーザー名あり → 無し。GCM の OAuth はユーザー名無しでだけ答える。`GCM_INTERACTIVE=never` で画面を出さない）。HTTP Basic（Git と同じ）。URL・引数・ログ・エラーに載せず、エラー本文は伏字にし、使い終わったらメモリを消す（`zeroize`）。3xx の転送は追わない（別のホストに送らない） | 401 のとき API から GCM のサインイン更新を起こすこと（今は「同期を一度実行してサインインを更新」と案内） |
| 初回送信（§10A.4 A 5） | 既存の `initial_push`（ロック取得 → LFS 送信 → `main` の非 force push → 解放）をそのまま使う。V3 は本番のサーバーで合格済みなので、`main` を先に作る代替の順序は使わない。失敗したらロックは持ったまま「途中」にする。再試行で成功したら、取り込みが取ったロックを解放する（`initial_push` は元から持っていたロックを残すため）。リモートに別の `main` があれば送らずに止め、取り込みで取ったロックは解放する | — |
| 途中で止まった取り込み（`OnboardingPartial`） | `.git/vcc-git-sync/onboard.json` に手順（`initialized`・`marked`・`repo-created`・`committed`）と作ったもの、ロックの有無を記録。自動ロールバックはしない。再試行は完了済みを確かめて飛ばす（`.git` があれば init しない、雛形は既存を上書きしない、管理ブロックは置き換えなので二重にならない、`project.json` の ID は前回のまま）。途中の行は `origin` があっても `repo_ready` にしない（`main` がまだ無いので同期を始めない）。「取り込みをやめる」はファイルもサーバーのリポジトリも消さず、自分のロックだけ条件付きで解放し、残ったものを一覧で出す。スイッチをオンにすれば続きから再開できる | — |
| clone（C） | 存在しないか空のフォルダだけ。Unity プロジェクトの中や、一覧のプロジェクトと重なる場所は拒否。`GIT_LFS_SKIP_SMUDGE=1` で clone し、clone の中に `git lfs install --local` と `core.autocrlf=false` などを入れる（PC の設定に依存させない）。中の `project.json` がサーバーの一覧と一致しなければ同期しない（フォルダは残す）。印を付けてからエンジンの pull で LFS と resolve を行い、終わるまで「同期完了」と出さない（I-6）。clone に失敗したときは git が自分で作ったものを片付ける。こちらからは消さない | — |
| clone 先 | 設定の既定フォルダ（Windows は `%USERPROFILE%\vcc-git-sync-projects`、それ以外は `~/vcc-git-sync-projects`）の下の `<リポジトリ名>` を提案し、確認画面で変えられる | フォルダ選択ダイアログ（プラグインの追加が要る） |
| 一覧②（§10A.3） | 自分が持ち主のリポジトリのうち、既定ブランチに有効な `project.json`（v1、UUID）があるものだけ。`origin` か `project_id` が一致するローカルの行があれば「このPCにあります」に回す。push の直後は Forgejo の後処理が終わるまで数秒 raw が 404 になり、一覧に出ないことがある（`empty` は後から更新されるので見ない） | — |
| ALCOM への登録 | 案内だけ（パスのコピー、フォルダを開く）。ALCOM のデータベースには書かない。登録後は次の読み込みで出どころが「ALCOM」になる | — |
| インストール ID | クローン単位（`.git/vcc-git-sync-install-id`）のまま。PC 単位にすると、同じ PC の2つのクローンが同じ所有者になり、ロックで区別できなくなる | PC 単位の ID（必要になったら） |
| 作成後の名前（#23 のレビュー） | サーバーにリポジトリを作った後（ジャーナルに ID か URL がある）は名前を固定する。別の名前での再開は確認画面で止める（2つ目のリポジトリを作らず、`origin` も変えない）。記録したリポジトリがサーバーから消えていたら、作り直さずに止める | 消されたリポジトリの片付けを画面から行うこと |
| `Packages/` の判定（同） | 作業ツリーに `.gitignore` があると、外から渡した除外より作業ツリーの方が優先される（Git の仕様。skip-worktree でも変わらないことを確かめた）。そこで確認画面では、`Packages/` の配下だけは commit と同じパッケージ分類で判定し直す（3つのマニフェストと、追跡するパッケージのフォルダだけを送る）。それ以外は既存の `.gitignore` のとおり。実行時は commit の前に管理ブロックを書いてから §8.1/§8.2 を当てるので、検査と commit の中身が一致する | パッケージの中に置かれた `.gitignore` の個別の規則（確認画面の件数にだけ影響） |
| Unity の検知（同） | 取り込みは lockfile に加えて Unity のプロセス検知（V11）も見る。確認画面、実行の各手順（init・commit・送信）の前、`main` を変える Git 操作の直前に確かめ、開いていれば何も始めない | — |
| 既定ブランチ（同） | 同期は `main` だけを扱うので、既定ブランチが `main` でないリポジトリは一覧②に出さず（警告に出す）、clone もしない | — |
| HTTP クライアント | `ureq` 2.12.1（rustls と同梱のルート証明書、OpenSSL なし）と `zeroize` 1.8.2 を版固定。`CARGO_RESOLVER_INCOMPATIBLE_RUST_VERSIONS=fallback` で Rust 1.83 で解決できる版を選んだ | — |

### 追記（2026-12-01）同期スイッチのオフ・オンとフォルダの移動

新しい版番号は付けない。§10A.5（T13・T19）と §10A.6（T18）を常駐アプリに入れた。エンジンの解放・再送・`resume` は M2 のものをそのまま使い、常駐アプリ（`service::switch`）から呼ぶ。迷った点は次のとおり安全側にした。確認手順は `docs/SWITCH-RESULTS.md`。

| 判断 | 安全側 | 延期するもの |
|---|---|---|
| 実行中の操作 | 中断しない。同期ワーカーに「このプロジェクトを止める」を送り、実行中の周期が終わって同期器が外れたことの応答を待ってから commit・解放を始める（最大15分。超えたら切り替えずに理由を出す）。オフ・オンの処理中は同じプロジェクトの同期器を起動しない | — |
| 未コミットの変更 | オフの前にエンジンの通常の commit（§8.2 の検査つき）でローカル commit する。Unity が開いている、Git の操作が途中、`main` 以外のときはオフにしない。`open-unsynced` と `Paused(競合)` のときは commit しない（ユーザーの選択待ちなので。ファイルはそのまま残る） | — |
| 未送信の確認 | 件数は最後の fetch 時点の `origin/main` との差（ネットワークを使わない）。「送信してから止める（推奨）」はエンジンの push を1回（相手が先に進んでいれば pull→push、常駐の同期と同じ）。送れなければ止めずに理由を出し、同じ画面で「未送信のまま止める」を選べる。競合で一時停止中は「送信してから止める」を押せない。「やめる」は何も呼ばない | 質問を出している間は同期オンのまま（自動送信も続く）。選んだ時点の件数で処理する。同期を止めたまま質問を待つと、画面を閉じたときに止まりっぱなしになるため |
| ロックの解放 | 未送信の有無にかかわらず、このクローンが最後に書いた OID（`.git/vcc-git-sync-lock.json`）を期待値に CAS で消す。消す前に `state.json` に「解放待ち」を記録してから試す（途中で落ちても再試行が残る）。OID が違う・他人のロック・読めないロックは何も消さず、解放待ちと記憶した OID を捨てる。それ以外の失敗（通信できない等）は解放待ちのまま | — |
| オフ中の通信 | 解放待ちの再試行だけ。常駐アプリは `retry_seconds`（既定60秒）ごとに設定ファイルの行だけを読み（ALCOM の一覧は読まない）、`state.json` に解放待ちがあるオフの行だけエンジンを開く。それ以外の行には Git もネットワークも使わない | — |
| オフの行の表示 | 「同期オフ・未送信 N 件（このPCに保持）」。N はオフにした時点の件数を `.git/vcc-git-sync/switch-off.json` に記録したもの（表示のために Git を動かさない）。解放待ちなら「・ロック解放待ち」を足す | オフ中に手で commit した分は数に入らない（オンに戻したときの確認で扱う） |
| オンに戻す | 設定に `enabled = true` を書いたあと、エンジンの `status`（ジャーナルの再点検と事前検査）と `resume`（解放待ちの再送 → fetch → 分岐なら §6.4 の競合退避）を実行してから同期器を起動する。分岐していれば `Paused(競合)` で競合画面へ。未送信だけなら同期器の最初の周期がロックを取って送る。`resume` が失敗しても（Unity 起動中など）オンは記録し、同期器が続けて試す | — |
| トレイのオン・オフ | 画面と同じ処理。未送信があって選択が要るときは、ウィンドウを開いて同じ質問を出す | — |
| 以前の入口 | Tauri の `project_enable`・`project_disable` と CLI の `vcc-git-sync app enable/disable` はフラグだけのまま残す（画面は新しい `project_switch_on/off` を使う）。CLI は開発用の道具で、常駐アプリが動いていない前提のため | CLI からの同じ手順（必要になったら） |
| フォルダが無くなった（§10A.6） | 同期器が周期の初めにフォルダの有無を見て、無ければ何も実行せず `paused-missing`（「一時停止（フォルダなし）」）にして通知を1回出す。トレイは「要対応」。一覧は「一時停止（フォルダなし）」と「新しい場所を指定」「設定から外す」を出す。ファイルも `.git` もサーバーも消さない | — |
| パスの付け替え | 新しい場所は絶対パスの入力欄で受ける（フォルダ選択のプラグインは足さない）。マーク済みサンドボックス・`.git` が実ディレクトリ・`main`・`origin` あり・Unity や Git の途中でない、を満たし、`origin` が設定の `remote` と同じ（`forgejo::same_remote`）、設定に `project_id` があれば `.vcc-git-sync/project.json` の ID と一致すること。どちらも無い行は確かめられないので拒否。設定にすでにある別の行の場所も拒否。変えるのは設定の `path` だけ（`project_id` が無ければ足す）。スイッチの位置はそのままなので、オンの行はその場所で同期を再開する | 移動先を自動で探すこと。ALCOM のデータベースへの登録（引き続き案内だけ） |
| `project_id` の記録 | オンにしたとき、フォルダに有効な `project.json` があれば設定の行に `project_id` を書く（付け替えの確認に使う）。以前にオンにした行には無いので、その行は `remote` だけで確かめる | ALCOM で同じパスに別のプロジェクトが登録されたときの不一致の検出（§10A.6 の3行目） |
| サンドボックスの制限 | 変えない。付け替え先もマーク済みサンドボックスに限る（移動したら新しい場所で印を付け直す） | — |
| Windows で同期オンのまま移動できること | 変更の監視は、Windows ではプロジェクトのフォルダ自体に再帰の監視を1つだけ置く（`notify` は `FILE_SHARE_DELETE` で開くので、そのフォルダの移動・改名を妨げない）。以前の「直下のフォルダごとに再帰の監視」は、中のフォルダのハンドルが開いたままになり、エクスプローラーや ALCOM での移動が「アクセスが拒否されました」で失敗していた（Windows の CI で T18 が検出）。`ReadDirectoryChangesW` はフォルダごとの監視を要らないので、`Library` などの変更はこちらで捨てる。Linux・macOS は従来どおり（inotify の上限のため） | git が動いている数秒の間は、そのプロセスが中のファイルを開いているので移動が拒否されることがある。少し待ってやり直せば移動できる（テストも同じくやり直す）。Unity が開いている間は Unity 自身が妨げる |

### 追記（2026-12-01）エラーの文言と CLI のトークンの渡し先

新しい版番号は付けない。常駐アプリの通知・状態が git の英語の出力そのままだったこと、ロックの同時取得で負けた側の文言、CLI の `--token-env` のトークンが問い合わせ先のホストを見ずに渡っていたことを直した。

| 判断 | 安全側 | 延期するもの |
|---|---|---|
| 失敗の分類 | git（と git-lfs）の出力から、認証情報が無い／トークンが拒否された（401・403、GCM の期限切れ）／リポジトリが無い（https の 404）／サーバーに届かない、の4つだけを見分ける（`failure_text.rs`）。どれにも当たらなければ従来どおり出力をそのまま出す。git-lfs・vrc-get が無い場合は扱わない | 文言の追加は実際に見た出力が出てから |
| 元の出力 | 失わない。状態とアプリの通知一覧では文のあとに「詳細:」の行で残す（`redact` を通し、URL の認証情報やトークンは出さない）。OS の通知には文だけを出す | — |
| 状態と再試行 | 認証・リポジトリの問題は「オフライン」ではなく「エラー」として1回だけ通知する。再試行の間隔とコミットの保持は変えない（エンジンの判定・ジャーナルはそのまま）。ローカルの bare が見えない（`does not appear to be a git repository`）は、ネットワークのドライブが外れたのと区別できないので従来どおりオフライン | 認証エラーでの再試行の停止 |
| ロックの同時取得 | リースで拒否された（`reference already exists`・`stale info`）ときは、ロックを読み直して `LockHeld`「他の PC が先にロックを取りました。このPCは何も書き換えていません。相手: …」にする。git の行は `git:` のあとに残す。エンジンは `locked` として止まる（以前は `lock-ref-unsupported` と誤って分類していた） | — |
| CLI のトークンの渡し先 | 資格情報ヘルパーは `protocol=https` で、ホスト（`host` または `host:port`）が同期先と完全に一致するときだけ答える。同期先は `origin` と `--remote` の https URL。リダイレクト先・別のポート・http・それ以外の URL には答えない（ほかのヘルパーも外したままなので、git はそこで失敗する）。ホスト一覧は環境変数 `VCC_GIT_SYNC_GIT_TOKEN_HOSTS` で渡し、トークンと同じく引数・ログ・ファイルには出さない（§3.1） | IPv6 のアドレス直書きの URL には渡さない（シェルの展開を避けるため） |

### 追記（2026-12-01）macOS の PATH と git-lfs・vrc-get

新しい版番号は付けない。Finder や LaunchAgent（自動起動）から起動した .app は PATH が `/usr/bin:/bin:/usr/sbin:/sbin` だけになり、Homebrew の `git-lfs` と `vrc-get` が見えない。その PATH では、ローカルの bare からの `sync pull` が `git-lfs filter-process: git-lfs: command not found` で失敗し、`git lfs version` は `'lfs' is not a git command` になる（シェルから `open` で起動するとシェルの PATH を引き継ぐので見えない）。迷った点は次のとおり安全側にした。

| 判断 | 安全側 | 延期するもの |
|---|---|---|
| PATH の補い方 | 常駐アプリの `main` の最初（スレッドが1本のうち）に `process::add_standard_tool_dirs` で `std::env::set_var("PATH")` する。git が呼ぶ LFS のフィルタとフック、`vrc-get` の確認と resolve など、子も孫もこの PATH を引き継ぐ。`process::command` ごとに `env` を付ける方式は、git が起動する git-lfs まで届くが、アプリ内の他の起動口（Tauri やプラグイン）が漏れるので採らない | — |
| 足す場所 | macOS だけ。`/opt/homebrew/bin`（Apple Silicon の Homebrew）、`/usr/local/bin`（Intel の Homebrew）、`~/.cargo/bin`（`cargo install vrc-get`）。存在するフォルダだけを、まだ PATH に無いときだけ、**後ろに**足す。元の順序は変えないので、`/usr/bin/git` などシステムのものが先に見つかる。末尾の `/` だけ違うものは同じとみなす。PATH が未設定か空なら触らない（置き換えるとシステム既定の検索先を失う）。Windows と Linux では何もしない | MacPorts（`/opt/local/bin`）やユーザー独自の場所は、要望があれば設定項目として足す |
| ログインシェルから PATH を取る方式 | 採らない。起動のたびに `zsh -l` 等を走らせると遅く、`.zprofile` の副作用（出力、待ち、別のツールの起動）を常駐アプリが受ける | — |
| CLI | 変えない。CLI はターミナルから使い、ユーザーのシェルの PATH が意図そのもの。シェルで見えない道具をアプリだけ勝手に見つけると、CLI と結果がずれて原因が分かりにくくなる。LaunchAgent から起動されるのは常駐アプリだけ | — |
| それでも見つからないとき | 自動同期の状態とエラー通知に日本語の理由を出す。git-lfs は「git-lfs が見つかりません（Homebrew で入れてください: brew install git-lfs）。大きなファイル（LFS）を取得・送信できないため、同期を止めています。入れたあと、自動で再試行します。」、vrc-get は「vrc-get が見つかりません（Homebrew で入れてください: brew install vrc-get）。VPM パッケージの中身を復元できません。」（macOS 以外は「インストールしてください」）。判定は `missing_tool::MissingTool` で、Git・シェル・フックの決まった文言（`git-lfs: command not found`、`'lfs' is not a git command`、`'git-lfs' was not found on your path` など）と、エンジンの `lfs_state = "unavailable"`・`resolve_state = "missing-vrc-get"` だけを見る。LFS サーバーの `404 not found` などは道具の欠落とみなさない。同期済み（vrc-get が無くても復元が要らない場合）は理由を出さない。通知は道具ごとに1回で、再試行は他のエラーと同じ | エラー文言全般の言い換えは別の変更（認証情報なしなど） |
| PATH の変化を画面に出すか | 出さない（成功すれば普通に同期するだけ）。足した結果は子プロセスの環境（`ps eww`）で確かめる | 診断画面に使った道具の場所を出す |

### 追記（2026-12-01）常駐アプリの「同期して Unity を起動」と、同期途中で開かれたときの復帰

新しい版番号は付けない。M3 の常駐アプリに入れる約束だった §10.1 の基本形（C-01）と、§4.4 の「同期途中で開かれたときの復旧」（T12）の操作を画面に足した。どちらも今まで CLI（`sync launch`・`sync recover`）にしか無かった。中身は CLI と同じエンジンの操作で、画面は `service::AppService` の `launch_unity`・`recover_view`・`recover_open` を Tauri のコマンド（`unity_launch`・`recover_view`・`recover_apply`）から `spawn_blocking` で呼ぶ。迷った点は次のとおり安全側にした。

| 判断 | 安全側 | 延期するもの |
|---|---|---|
| 起動ボタンを出す行 | 「同期の状態」に出ている行（同期オンで、常駐の同期が始まっているプロジェクト）だけ。競合・同期途中で開かれた・異常終了の疑い・Unity 起動中の行には出さず、代わりにその状態で何をすればよいかを出す。サービスでも、同期が始まっていないパスは拒否する | トレイのメニューからの起動（§10.1 は「トレイのメニューとプロジェクト一覧」。今回は一覧だけ） |
| 起動の手順 | エンジンの `launch`（CLI の `sync launch` と同じ）。ロック常時オン・`allow_locked_push` オフで、pull、このPCが進んでいれば push、整合性検査のあと、`synced` で止める問題が無く Unity が開いていないときだけ `-projectPath <path>` で起動する。それ以外は起動せず、状態ごとの理由（オフライン、ロック、競合、LFS 未完了、resolve 失敗、整合性の止める項目など）を出す | §10.1 手順6の「古い（または不完全な）状態のまま起動」と、手順2の「承知のうえで起動（このセッションは自動 push しない）」。未同期で開く経路を画面に足さない。選択肢は「もう一度押す（再試行）」と「起動しない」だけ。ロックの奪取も出さない |
| Unity の場所 | エンジンの起動は従来どおり「渡された実行ファイルを `-projectPath` 付きで起動する」だけ。画面には CLI の `--unity-exe` が無いので、設定の「Unity の場所」（`settings.json` の `unity_path`）から決める（`editor::find_editor`）。ファイルならそれ、macOS の `.app` なら中の `Contents/MacOS/Unity`、フォルダなら Unity Hub のエディタのフォルダとして `ProjectVersion.txt` のバージョンを探す。空なら OS ごとの Unity Hub の標準の場所（`%ProgramFiles%\Unity\Hub\Editor`、`/Applications/Unity/Hub/Editor`、`~/Unity/Hub/Editor`）で同じように探す。見つからなければ、同期も起動もせずに理由（探したバージョンと場所）を出す。相対パスは拒否 | Unity Hub の記録（`secondaryInstallPath.json`、手で追加したエディタの一覧）の読み取りと、バージョンが無いときの代わりの選択（§15.2 の M5「エディタの自動選択」） |
| 起動したあと待たない | 本物のエディタは閉じるまで終わらないので、常駐アプリではエンジンの新しい設定 `detach_unity` を使い、起動して2秒以内に失敗で終わったときだけエラーにし、それ以降は待たない（別スレッドで終了を回収する）。エンジンの排他ロックを Unity の起動中ずっと持たない。CLI は従来どおり起動プログラムの終了を待つ | — |
| 常駐の同期との同時実行 | 自動同期はワーカースレッド1本で回り、画面の操作はその外で同じプロジェクトのエンジンを動かす。両方ともエンジンの排他ロック（`.git/vcc-git-sync/engine.lock`）を取るので、同時には動かない。画面側はロックが空くまで最大120秒待ち（0.25秒ごとに再試行）、空かなければ何もせずに「少し待ってから、もう一度押してください」と出す。ワーカー側は従来どおり5秒後に再試行する。待っている間、行には「取得と送信が終わるまでお待ちください（自動同期の途中なら、その終わりを待ちます）」を出し、行のボタンを押せなくする | — |
| 二重実行 | 起動と復帰はサービス全体で1つずつ（`row_action` の `try_lock`。実行中の2つ目は待たずに断る）。画面でも実行中は行のボタンと復帰画面のボタンを押せなくし、2回目の呼び出しを送らない。競合の適用（`applying`）とは別の鍵で、同じプロジェクトどうしはエンジンの排他ロックで直列になる | — |
| 起動の直後に自動同期が動いた場合 | エンジンを離した時点で Unity のプロセスはもう動いているので、ワーカーが次に始める操作は、エンジンの最初の検知（プロセス一覧をその場で取り直す）で「Unity 起動中」として止まる。プロセス一覧が使えない環境だけ、Unity が `Temp/UnityLockfile` を作るまでの数秒にワーカーの pull が始まり得る。そのときは実行中の監視で止まり、§4.4 の「同期途中で開かれた」に入る（下の復帰で戻せる）。起動の前後にワーカーを止める仕組みは足さない | 起動の直後しばらくワーカーを止める（必要になったら） |
| 同期途中で開かれたときの復帰（§4.4） | 行に「復帰の操作を選ぶ…」を出し、復帰の画面で「同期をやり直す」（`recover --choose retry --confirm` と同じ。未完了の LFS checkout・resolve をやり直す）か「この状態を記録する」（`record`。いまの作業ツリーをローカル commit）を選ばせる。画面には `git status --short`（`--no-optional-locks`、最大200行）と、Library の再インポートが要ることがある旨を出す。自動では commit しない | 差分の中身（ファイルの内容）の表示 |
| 復帰の条件 | Unity が開いている間（lockfile か、その場で取り直したプロセス一覧）は実行しない。エンジンも確認の直前に同じ判定をする。実行の直前にエンジンのプレビューで `open-unsynced` かを確かめ、そうでなければ何もしない | — |
| 復帰のあとの再開 | 復帰の結果が `open-unsynced` でなくなったら、競合の解決のあとと同じく `SyncHub` に `resolved` を送り、一時停止を解く。記録した commit は再開した自動同期が送る（復帰の操作そのものは push しない。CLI の `recover` と同じ）。CLI などで先に復帰していた場合も、同じく再開を送る（競合で止まっているときは送らない） | — |
| Unity の異常終了の疑い（`unity-crash-suspected`） | 行に「Unity Hub か ALCOM でこのプロジェクトを一度開き、普通に閉じてください。lockfile が片付くと同期が自動で再開します」と「フォルダを開く」を出す。このアプリは lockfile を消さない（従来どおり）。起動ボタンは出さない（lockfile が残っている間はエンジンが起動しないため） | 「同期して Unity を起動」からの異常終了の後片付け |
| テスト | `m3b_service` で、偽のエディタ（引数を書き出してすぐ終わるスクリプト）とテスト用の Unity 検知を使う。本物の Unity は起動しない。`m1_engine` で、終わらない偽のエディタでも `detach_unity` の起動がすぐ戻ること、すぐ失敗する起動プログラムはエラーになることを確かめる | — |

### 追記（2026-12-02）本物のプロジェクトの同期

新しい版番号は付けない。M4 まで、同期の対象はマーク済みサンドボックス（隣の `<名前>.vcc-git-sync-sandbox.json`）とこのアプリの clone だけで、ALCOM の一覧にある本物のフォルダは「コピーを作って取り込む」で読むだけだった（§22 の M4 の表「取り込める対象」の延期分）。これを、利用者がそのプロジェクトについて「この場所で同期を始める」をはっきり実行したときだけ、その場で（コピーを作らずに）同期の対象にできるようにした。手順は §10A.4 A をそのまま使い、取り込みの入口と対象の判定だけを広げた。確認手順と戻し方は `docs/REAL-PROJECT-RESULTS.md`。迷った点は次のとおり安全側にした。

| 判断 | 安全側 | 延期するもの |
|---|---|---|
| 始める操作 | 画面は一覧の行の「この場所で同期を始める…」→ 確認画面（フォルダに書くものの一覧、送るもの、止める理由）→「この場所で始める（初回送信）」の1回。CLI は `vcc-git-sync app plan --in-place`（書かない）→ `vcc-git-sync app start --in-place`。`--in-place` が無い `start` は本物のフォルダに何も書かずに断る。一覧に出ているだけ、アプリの起動、スイッチ（`set_enabled`）、`sync --repo` では書かない。始められるのは ALCOM の一覧の行（または手動追加した行）だけ | — |
| 始めたことの記録 | `.git/vcc-git-sync/real-project.json`（`v`・`path`・`started_at`・`host`）。始める操作が `git init` の直後に書く。置き場所の理由：エンジンと CLI の `sync --repo` は設定ファイルを知らずにパスだけで開くので、フォルダの中に要る。サンドボックスの印のような隣のファイルは、本物では ALCOM のプロジェクトを並べた親フォルダ（プロジェクトの外）に書くことになる。`.git/vcc-git-sync/` はスイッチの状態（`state.json`・`switch-off.json`）と同じ場所で、`.git` は始める操作自身が作ったもの。記録の `path` がフォルダと一致しないもの（コピー・移動したフォルダ）は拒否する。コピーは `.git/vcc-git-sync-install-id` も持っていくので、ロックで2つを区別できないため | — |
| 書いてよいフォルダの判定 | `sandbox::require_sync_target`：印があれば印（従来どおり）、無ければ記録。エンジンを開くとき（`Engine::open`）、`vrc-get resolve` の観察、CLI の `sync --repo`、取り込み（`onboard::onboard`）がこれを通す。印も記録も無いフォルダは従来どおり拒否。読めない記録・別のパスの記録はエラー（一覧は「別の場所を指している」と出してオンにしない） | — |
| 一覧の行 | `ProjectRow` に `real_project`（記録あり）と `in_place`（いま「この場所で同期を始める」を出せる）を足した。`onboard = "copy"` の行で `.git` が無いときだけ `in_place`。ラベルは「未同期（この場所で同期を始めるか、コピーを作って取り込めます）」。始めたあとの行はサンドボックスと同じ扱い（スイッチ、常駐の同期、オフの処理、起動、競合） | — |
| 既にある Git リポジトリ | 本物のフォルダに `.git` があれば、この場所では始めない（何も書かない）。origin があれば「別のリモート（origin: …）を向いた Git リポジトリ」と理由に出す。origin が無くても、このアプリが作っていない履歴・設定・フックを書き換えることになるので引き継がない。「コピーを作って取り込む」は使える。**§10A.4 A 3 は「既に Git リポジトリなら origin が無く main なら取り込む」だが、本物ではより狭くした**（サンドボックスは従来どおり） | 利用者の既存の Git リポジトリを引き継ぐ方法 |
| 事前検査（§5.2・§8.1） | 確認画面と実行の最初に、従来の検査（Unity の lockfile とプロセス、Git の操作途中、§8.1、入れ子、名前、サーバー）に加えて：`Assets/` が無ければ止める。`Library`・`Temp`・`Logs`・`obj`・`UserSettings` の下のファイルが送る対象に入っていれば止める（既にある `.gitignore` が外していない場合。サンドボックスとコピーでも止める）。本物では、LFS に入らない大きなファイル（50MB 超）と、前からある `.gitattributes` に `filter=lfs` が1行も無い場合を止める。**§8.1 では警告だが、本物の履歴は `main` を force push しない（I-2）ので後から消せないため、止める側にした**。止めたときは何も書かない | — |
| フォルダに書くもの | `.git/`（新しく作る。記録を含む）、`.gitignore`（無ければ雛形。あれば今の行を残して末尾に §2.1 の管理ブロックを足す）、`.gitattributes`（無ければ雛形。あれば今の行を残して末尾に manifest の改行指定を足す。足すものが無ければ変えない）、`.vcc-git-sync/project.json`（無ければ作る）。確認画面と CLI の `plan` に同じ一覧（`OnboardPlan.writes`）を出す。ほかのファイルは消さず、移動せず、中身も変えない。新しく追跡する `Packages/*.json` の改行を LF に書き戻す処理（M1 の commit）は、本物の初回 commit ではしない（`Repo::commit_all_keep_worktree`。blob は LF、作業ツリーは CRLF のままで、Git は変更なしと判定する） | — |
| 途中で止まったとき | §10A.4 の `OnboardingPartial` と同じ（`.git/vcc-git-sync/onboard.json`、自動では消さない、再試行は続きから）。ジャーナルに `in_place` と `modified`（末尾に足した既存のファイル）を足し、残ったものの一覧に「足した管理ブロック／行を消せば元の内容」と出す。記録は `git init` の直後にあるので、再試行は「続きから取り込む」（CLI は `--in-place` 無しの `start`）でよい。途中の行は `repo_ready` にならず、常駐の同期は始まらない。「取り込みをやめる」も何も消さない | `git init` と記録の書き込みの間で落ちた場合は、`.git` だけが残り、次は「すでに Git リポジトリ」で止まる。そのときは手で `.git` を消してやり直す（`REAL-PROJECT-RESULTS.md` の戻し方） |
| ALCOM のデータ | 変えない。一覧は従来どおり読み取り専用（§10A.2）。テストは偽の `vrc-get.db` のハッシュが変わらないことを確かめる | — |
| CLI のサーバー | `--server`（https）と `--user`・`--token-env`。省けば常駐アプリの `settings.json` の URL とユーザー名、トークンは OS の資格情報（GCM）。`--token-env` のトークンは、API には HTTP Basic、Git と LFS には従来の資格情報ヘルパー（そのホストにだけ答える）で渡す。`--local-server <フォルダ>` は bare リポジトリのフォルダをサーバーの代わりにする（テストと、サーバー無しの試し用） | — |
| 移動した本物のプロジェクト（§10A.6） | 付け替えない。記録がパスに結び付いているので、新しい場所は「別の場所を指している」と出る | 移動後に記録を付け替える操作 |
| 手動追加 | 変えない（マーク済みサンドボックスだけ）。本物は ALCOM の一覧の行から始める | 一覧に無い本物のフォルダを手動追加して始めること |
| テスト | `m4_onboard`：本物のフォルダ（印の無い一時フォルダ）で、指示が無ければ拒否、確認画面は書かない、始めたあとに増えたのが4つだけで他は1バイトも変わらない（CRLF の manifest と `Library` を含む）、エンジンで送れる、コピーは拒否。既存の `.gitignore`・`.gitattributes` は先頭がそのまま。別のリモートの Git、origin 無しの Git、Unity（lockfile・プロセス）、`Library` が外れていない、大きいファイル、LFS の指定の無い `.gitattributes`、Unity の形でない、はどれも何も書かずに止まる。途中で止めて続きから。`m4_service`：一覧の行から始めて常駐の同期に載る。`m3a_registry`：記録の有無とコピーの拒否。`cli_safety`：`--in-place` 無しは書かない、`plan` は書かない、`start` のあと `sync --repo` が通る。いずれも一時フォルダとローカルの bare だけ | — |

### 追記（2026-12-02）Rust と Tauri の版を VRCLibMan にそろえた

新しい版番号は付けない。VRCLibMan との統合（`docs/VRCLIBMAN-INTEGRATION.md`）の前提として、Rust 1.83 で解決できる版に固定していた依存を外した。動作は変えていない。上の M3a の「Tauri の版」と M3b の「変更監視」、M4 の「HTTP クライアント」の行のうち、版の部分はこの表で置き換える。

| 項目 | 新しい版 | 理由・上げなかったもの |
|---|---|---|
| Rust | `rust-version` を 1.83 から 1.90 へ（解決した依存のうち最も高い要求が Tauri 2.12 系の 1.90）。CI は従来どおり `stable`。VRCLibMan も `rust-toolchain` を置かず `stable` で組む | edition は 2021 のまま（2024 にすると `rustfmt` の書き方が変わり、全ファイルの書式が動くため） |
| Tauri | `tauri` 2.12 系、`tauri-build` 2.7 系、`tauri-plugin-notification` 2.8 系（`~` で同じマイナー版にとどめる）。`@tauri-apps/cli` は 2.12.6 に固定。上ずれを防ぐための推移的な依存の版固定（`tauri-utils` ほか約30行）は削除 | 2.13 は VRCLibMan が上げるまで使わない |
| `notify-rust`（Windows の通知） | 4.19.0（通知プラグイン 2.8.1 と同じ版）。プラグインの `target\{debug,release}` の判定と、`notify-rust` の PowerShell の ID への後戻りはどちらも変わっていないので、明示の app ID で送る経路はそのまま | — |
| `rusqlite` | 0.31 から 0.40.2（VRCLibMan と同じ）。同梱の SQLite を `links` で持つため、1つの実行ファイルに2つの版を入れられない。統合の前提 | ALCOM のデータベースは引き続き `mode=ro` で開く |
| `clap`・`uuid`・`zeroize`・`ureq` | `=` の固定を外し、`clap` 4.6、`uuid` 1.29、`zeroize` 1.9 へ。`ureq` は 2.x の最新が 2.12.1 のまま | `ureq` 3 は API が変わるので上げない |
| `notify` | 6.1.1 のまま | 7〜9 は Windows と macOS の監視の実装が変わる。同期オンのまま移動できること（T18）は、監視がフォルダをどう開くかに依存する。実機で確かめるまで上げない |

### 追記（2026-12-02）HTTP のサーバーとトークン

新しい版番号は付けない。`server/` の既定の構成は家の LAN の中の `http://` だが、CLI の `--token-env` はトークンを `https://` にしか渡さず（上の 2026-12-01 の「CLI のトークンの渡し先」）、HTTP のサーバーでは認証で止まっていた（`docs/SERVER-RESULTS.md`）。アプリの画面と API には、逆に http の制限が無かった。これを1つの決まり（`crates/core/src/transport.rs`）にそろえた。上の 2026-12-01 の表の「CLI のトークンの渡し先」の行のうち、http を拒む部分はこの表で置き換える。

| 判断 | 安全側 | 延期するもの |
|---|---|---|
| 暗号化なしで送ってよい相手 | `https://` はいつも可。`http://` は、URL に書かれたホストが、ループバック（127/8、`::1`）・プライベート（10/8、172.16/12、192.168/16）・リンクローカル（169.254/16、fe80::/10）・ULA（fc00::/7）・CGNAT（100.64/10。Tailscale などの VPN）のアドレス、または `localhost`・`*.localhost`・`*.local`・単一ラベルの名前（`nas` など）のときだけ。数字だけに見える単一ラベル（`2130706433`、`0x7f000001`）は、リゾルバがアドレスとして読むことがあるので LAN の名前と見なさない | — |
| 判定のしかた | ホスト名の見た目だけ。名前解決はしない（DNS の答えで外のアドレスへ向けられても、判定は変わらない）。単一ラベルの名前は、検索ドメインで外の名前に補われることがあり得るが、家の LAN の名前の書き方として受け入れた | — |
| それ以外の `http://` | 拒否し、「https:// にするか、このサーバーに限って http を許可する」と理由を出す。許可は**そのサーバー（scheme・ホスト・ポート）に限る**。アプリは「アクセストークン」の「このサーバーに限って…許可する」（`settings.json` の `plain_http_allowed` に URL を足す）、CLI は `--allow-plain-http <URL>`（`--server`／`--remote` と同じサーバーでなければ拒否）。比べるときは大文字小文字・パス・既定のポートを無視する | Tailscale の MagicDNS の名前（`*.ts.net`）は公開の DNS の名前なので、自動では許さない（HTTPS が使えるので、そちらを勧める） |
| どこで確かめるか | トークンを渡す全経路。アプリ：URL とトークンの保存（`token_register_with`・`set_server_with`。拒否のときは資格情報ストアにも設定にも何も書かない）、API（`ForgejoClient::new_allowing`／`from_credentials`。資格情報ストアから読む前に確かめる）。CLI：`app plan`／`app start` の `--server`（トークンの環境変数を読む前）、`sync --token-env` の資格情報ヘルパー（`--remote` が公開の http なら理由つきで止める） | アプリの常駐の同期（GCM が資格情報を渡す）は、アプリが登録を拒むので公開の http の資格情報を持たない。利用者が別に GCM に入れた資格情報までは止めない |
| 渡す先 | 従来どおり、同期先と scheme・ホスト・ポートが完全に一致するときだけ。資格情報ヘルパーの一覧（`VCC_GIT_SYNC_GIT_TOKEN_HOSTS`）を `scheme://host[:port]` にした。https のホストを http で聞かれても、http のホストを別のポートで聞かれても答えない。リダイレクトはこれまでどおり API では追わず、git ではヘルパーが答えない | IPv6 のアドレス直書きの URL は、API は通るが git のヘルパーは従来どおり答えない |
| サーバーが返す clone の URL | CLI の `app start --token-env` では、サーバーが返した clone の URL が `--server` と scheme・ホスト・ポートで一致しなければ、トークンを渡さずに止める（`OnboardRequest::token_server`）。`FORGEJO_ROOT_URL` の書き間違いをここで見つける | アプリは OS の資格情報ストア（ホストごと）を使うので、同じ問題は git の認証の失敗として出る |
| 暗号化されていないことの表示 | http のサーバーのときは「この接続は暗号化されていません。家の LAN や VPN の中だけで使ってください。」を、画面はトークンの欄の状態の文と登録の直後に、CLI は標準エラーに1回出す | — |
| トークンの露出 | 変えない（§3.1）。引数・URL・ログ・エラー文に出さない。テストは、偽の HTTP サーバーへの git の要求で、トークンが Basic 認証のヘッダーにだけ載り、要求の行に出ないことを確かめる | — |
| テスト | `transport`：許す例・拒む例・明示の許可の範囲・`site_key`。`git_ops`：LAN の http・明示の許可には答え、公開の http・別のポート・https には答えない。127.0.0.1 の偽の HTTP サーバーに git が Basic でトークンを送る。`forgejo`：公開の http は拒否、許可したサーバーだけ通る。`m4_service`：保存の前に拒否、許可、状態の表示。`m4_onboard`：clone の URL が別のサイトなら止まって何も送らない。`cli_safety`：`app plan` が公開の http をトークンを読む前に拒み、`--allow-plain-http` は同じサーバーだけ | — |

### 追記（2026-12-02）トークンの登録で確かめること

新しい版番号は付けない。サーバーを立てた人が、アプリにアドレスとトークンを入れるだけで1台目の取り込みまで進めるよう、「OS の資格情報ストアに登録」の時点で、サーバーに何も書かずに確かめられることを確かめる（`ForgejoClient::check_access`、`AppService::token_register_with`）。

| 判断 | 安全側 | 延期するもの |
|---|---|---|
| URL の形 | 前後の空白は落とし、末尾の `/` は足し、scheme は小文字にして保存する（`server_base`）。`http://`／`https://` が無ければ、推測で補わずに「どちらかを付けて」と止める | — |
| 確かめる順 | `GET /version`（届くか、Forgejo か、転送されないか）→ `GET /user`（トークンが有効か、持ち主の名前、`read:user`）→ `GET /repos/search`（`read:repository`）→ `POST /user/repos` に名前の無い本文（`write:user` と `write:repository` の検査を通れば 422 で必ず断られる）→ `write:repository` がまだ分からなければ、無いことを確かめたリポジトリ名への `POST …/branch_protections`（検査を通れば 404）。トークンでは権限を読み出せないので、**検査の段階で断られるか、その先で必ず断られるか**で見分ける。どれもサーバーの状態を変えない（Forgejo 15.0.12 で確認、`docs/SERVER-RESULTS.md`） | Forgejo の版が変わって検査の順が変わったら、分からない（「未確認」）と出るだけで、誤って「ある」とは言わない |
| 保存するか | トークンが無効（401）なら保存しない。届かない・権限が足りない・持ち主が違う、は保存したうえで「要対応」として出す（サーバーを止めている間の登録や、受け取りだけの PC を妨げない） | — |
| ブラウザでのサインイン | 「URL とユーザー名だけ保存」は確かめない（トークンを持っていない） | サインイン済みの資格情報での確認 |
| CLI | 変えない（`app plan` が従来どおり権限不足を止める理由に出す） | CLI の確認だけのコマンド |
| テスト | `forgejo`：偽の HTTP サーバーで、すべてある・repository だけ・読み取りだけ・無効・別の持ち主・Forgejo でない・届かない。書き込みの形の要求は名前の無い作成だけ。`m4_service`：無効なトークンは保存しない、権限不足は保存して出す、公開の http は確かめる前に拒否。`m4_forgejo`（実サーバー）：本物の Forgejo で、すべてのトークンと repository だけのトークンを見分ける。`app.test.cjs`：結果の表示 | — |

### 追記（2026-12-02）過去の状態に戻す操作

新しい版番号は付けない。HANDOFF の計画 4（バックアップを兼ねるため）。M5 の「リストア手順の試行」（§15.2）にあたる。利用者が Git を知らなくても、「昨日の状態に戻したい」「間違えて消したものを取り戻したい」ときに戻せるようにした。設計書でこの操作について先に決めていたのは、§0 の不変条件（特に I-1・I-2・I-3・I-4・I-7）と、§6.5 の「採用しなかった側は別フォルダに取り出す」（`git worktree`、プロジェクトのフォルダには触れない）、§11 の「リストア手順を1回試したら置き換えを検討」だけで、戻し方そのものは決めていなかった。中身（`crates/core`）と CLI まで作り、画面は作らない（VRCLibMan に統合するとき作り直すため）。画面から呼ぶ形として `AppService::history`・`restore_view`・`restore_apply` と、シリアライズできる報告（`HistoryReport`・`RestorePlan`・`RestoreReport`）を用意した。Tauri のコマンドはまだ足していない。手順と試行の結果は `docs/RESTORE-RESULTS.md`。迷った点は次のとおり安全側にした。

| 判断 | 安全側 | 延期するもの |
|---|---|---|
| 戻し方 | 選んだ時点のツリーを中身にし、親を**いまの `HEAD` だけ**にした新しい commit を作り（`commit-tree`）、`main` を fast-forward して、普通の非 force push で送る。`reset --hard`・ブランチの巻き戻し・force push はしない（I-1・I-2）。ほかの PC はいつもの pull で同じ状態になり、「戻したこと」も履歴に残るので、戻す前の時点にもまた戻せる。commit のメッセージは `auto: <PC名> <時刻> restore <戻した時点の id> (+N/-M files)`（先頭が自動 commit と同じ形なので、PC 名の読み取りがそのまま使える） | — |
| 戻せる時点 | ローカルの `main`（`HEAD`）の祖先だけ。id（先頭 4 文字以上の16進、一覧は 7 文字を出す）で選ぶ。履歴を読むときは fetch しない（この PC が取り込んだところまで。サーバーに未取り込みがあれば件数を出す）。退避ブランチ（`vcc-git-sync/conflict/...`）の時点は選べない | 退避ブランチの時点から戻すこと（今は §6.5 の「別フォルダに取り出す」） |
| 履歴の一覧 | 新しい順。1件ごとに id、日時（この PC の時刻帯。`2026-12-02T10:15:00+09:00` と `2026-12-02 10:15`。UTC も添える）、PC 名（自動 commit のメッセージから。読めなければ空）、種類（`auto`・`restore`・`recover`・`conflict-save`・`other`）、追加・変更・削除の件数（第1親との比較。リネームは追加と削除）、主なファイル5つ（`.meta` より本体を先に）、送信済みか、いまの状態か。上限は既定 20・最大 200、続きは `next_skip` を次の `skip` に渡す。マージの両方の親をたどる（競合の解決の commit は両側を残しているため） | — |
| 差分の表示 | 選んだ時点といまの `HEAD` のツリーを比べ、「増える・減る・変わる」の一覧と件数を出す。未 commit の変更の一覧（戻す前に commit して送るもの）も出す。何も書かず、エンジンの排他ロックも取らない。CLI の `restore` は `--confirm` が無ければこの表示だけで終わる（`recover` と同じ確認の流儀） | — |
| 戻す前の状態 | 戻す前に、いつもの同期（未 commit の変更の commit → 取り込み → 未送信の送信）を通す。それが終わらない（オフライン、ほかの PC のロック、競合で一時停止中、同期途中で Unity が開かれた状態、LFS が未完了、ロックが読めない、サーバーに `main` が無い）ときは、**戻さずに理由を出す**。未 commit の変更は、この PC に commit したまま残る（I-7）。送れたあと、作業ツリーがクリーンで `HEAD` が `origin/main` と一致することを確かめてから進む。こうすると、戻す直前の状態はいつもサーバーにある | オフラインのまま戻す（ローカルに戻して後で送る）こと |
| Unity とロック | Unity がそのプロジェクトを開いていれば、何もしないで止める（I-3。lockfile かプロセス）。エンジンの排他ロック（`engine.lock`）の中で動く。同期用のロック ref は通常の push と同じ：作業ツリーを動かす前に一時的に取り（ほかの PC が持っていれば戻さない）、送る直前に `ls-remote` でもう一度確かめ、送ったら解放する。`--no-engine-lock` のときの扱いも push と同じ | — |
| LFS | 作業ツリーを動かす前に、選んだ時点の LFS の実体を `git lfs fetch origin <id>` で取る。取れなければ何も変えずに止め、一時的に取ったロックは返す。fast-forward は `GIT_LFS_SKIP_SMUDGE=1` で行い、`git lfs checkout` で書き出す。書き出しに失敗したら `lfs-incomplete` と「Unity を閉じたまま `sync pull` でそろえてから `sync push`」を出す（戻した記録はこの PC にある）。送る途中で失敗したら `pending-push`（次の送信で送る）。どちらもジャーナル（`operation: restore`、`detail` に戻した時点と戻す前の id）に残す | — |
| 中途半端にしない | 作業ツリーを変える手順は fast-forward の1回で、Git は上書きできないときは何も書かずに拒否する。それより前（同期・ロック・LFS 取得・commit 作成）の失敗では、作業ツリーと `main` は変わらない（作りかけの commit は参照されずに残るだけ）。後（LFS 書き出し・送信）の失敗は、上のとおり状態と続け方を出す。同期の途中で Unity が開かれたら、ほかの同期と同じく `open-unsynced` にする | — |
| 追跡していないもの | `Library` などの追跡していないフォルダには触らない。Git は無視されたファイルを黙って上書きするので、戻すと現れるパスに追跡していないファイルがあれば（大文字小文字だけの違いで追跡中のファイルが同じものを除く）、何もせずに止める | — |
| VPM パッケージ | 戻したあと、pull と同じ流れ（`resolve_if_needed`）で、`Packages/*.json` が変わったか locked のフォルダが欠けていれば `vrc-get resolve` を走らせる。パッケージのフォルダは削除しない | 戻した時点で使わなくなったパッケージのフォルダを片付けること |
| 一部だけ戻す | `--path` を複数指定できる（`\` は `/` に直す）。ファイルなら `.meta` と組で、`.meta` を指定すれば本体と組で、フォルダなら中身すべてとフォルダの `.meta` を、どちらの時点にあるものも含めて戻す（その時点に無いものは消える）。戻すファイルの上の階層のフォルダが今は無いときは、そのフォルダの `.meta` も同じ時点から足す。結果のツリーを一時 index（`GIT_INDEX_FILE`、`update-index -z --index-info`）で作る。本番の index は使わない | — |
| 整合性検査（§8.2） | 一部だけ戻すとき、戻すファイル・フォルダの `.meta` が結果に無い、上のフォルダの `.meta` が無い、大文字小文字だけ違う名前が重なる、シンボリックリンクかサブモジュール、のどれかなら拒否して理由を出す（確認前の表示では `blocking` に出す）。全体を戻すときは、その時点が commit されたときに検査済みなので、シンボリックリンクと大文字小文字の重なりだけを見る | — |
| 画面から呼ぶ形 | `AppService::history(project, skip, limit)`・`restore_view(project, target, paths)` は読むだけ。`restore_apply(project, target, paths)` は同期がオンのプロジェクトだけ、Unity が開いていれば断り、同期ワーカーと同じエンジンの排他ロックを待つ（`wait_engine`）。自動では戻さない | 画面（VRCLibMan に統合するとき） |
| 相対パスの不具合 | 試行で、CLI の `--repo` に相対パスを渡すと一時 index のパスが二重になり、一部だけ戻す操作が失敗した（Git はプロジェクトのフォルダで動くため）。同じ書き方の §6.5 ④（ファイルごとの採用）の一時 index も含めて、絶対パスにした | — |
| テスト | `m5_restore`（12件）：履歴の一覧とページ、差分の表示と書かないこと、全体を戻す（LFS を含めてほかの PC に届く、ほかの PC から戻す前に戻せる、どの時点も `main` の祖先に残る）、プレハブ1つ（`.meta` とフォルダの `.meta`）、`.meta` の無くなる戻し方の拒否、未 commit の変更を先に送る、Unity が開いている、ほかの PC のロック、オフライン（つながってからはやり直せる）、LFS の実体が取れない、送る途中の失敗（続けて送れる）、追跡していないファイルの上書きの拒否。いずれも一時フォルダとローカルの bare だけ | — |

### 追記（2026-12-02）接続の文字列

新しい版番号は付けない。サーバーにつなぐとき、これまではサーバーの URL・ユーザー名・`docker compose logs init` から写したトークンの3つを別々に入れていた。これを、貼り付ける1つの値「接続の文字列」にまとめた（`crates/core/src/connection.rs`、`AppService::connect_with`・`connection_string`）。3つの欄は「手で入れる場合」として残した。

| 判断 | 安全側 | 延期するもの |
|---|---|---|
| 形 | `vccsync1:` のあとに、UTF-8 の JSON `{"v":1,"url":"…","user":"…","token":"…"}` を base64url（`=` なし）にしたもの。キーの順は `v`・`url`・`user`・`token`（`init.sh` もアプリも同じ）。JSON の中の余分なキーは無視する | — |
| 読み方 | 前後の空白・改行は落とす（途中の改行も、端末の折り返しとみて無視する）。次は止めて理由を出す：`vccsync1:` で始まらない（`vccsync2:` などなら「新しい版のアプリ向け」）、base64url として読めない、JSON として読めない、`v` が 1 でない、URL・ユーザー名・トークンのどれかが空、URL が `http://`／`https://` でない | — |
| 登録 | 読んだ3つを、手で入れたときと同じ `token_register_with` に渡す。資格情報ストア、保存の前の確認（`check_access`、`ROOT_URL` の食い違いの報告）、`http://` の規則（`transport`）はまったく同じ。トークンが無効なら保存しない | — |
| 秘密の扱い | 接続の文字列はトークンと同じ秘密。`Debug` はトークンを出さず、エラーの文に文字列もトークンも入れない。トークンは drop で消す。CLI は標準入力か環境変数（`--from-env`）でだけ受け取り、引数では受け取らない。画面は貼り付けの欄を伏せ字にし、登録の後に空にする | — |
| ほかの PC へ渡す | 登録済みの PC で、資格情報ストアにある**そのユーザー名のトークン**から作り直せる（画面の「接続の文字列をコピー」はクリップボードにだけ入れ、表示しない。CLI の `app connection-string` は標準エラーに「パスワードと同じ秘密」と出す）。ブラウザでのサインインの資格情報からは作らない（期限のあるものを渡さないため） | — |
| サーバー側 | `init.sh` が `FORGEJO_ROOT_URL`・管理者のユーザー名・新しいトークンから作り、`App token` の行の代わりに1行で出す。base64 と `tr` と `sed`（イメージにある BusyBox）だけで作る。`\` と `"` は JSON の書き方で escape する。URL かユーザー名に制御文字があれば、管理者もトークンも作る前に理由を出して止める。管理者のパスワードの行は残す（ブラウザで使うため） | 「トークンを足す」で発行したトークンの接続の文字列をサーバー側で作ること（今は、手で登録した PC で作り直す） |
| テスト | `connection`：往復、`init.sh` と同じ形、前後と途中の空白、拒否する6種類、`Debug` とエラーの文にトークンが無いこと。`m4_service`：接続の文字列での登録が手で入れたときと同じ確認・保存・`http://` の規則を通ること、作り直した文字列が同じ中身になること。`cli_safety`：`app connect` が標準入力と環境変数から読み、引数を断り、`app connection-string` で作り直せること（資格情報はテスト用のフォルダのファイルに保存し、OS の資格情報ストアには触れない）。`app.test.cjs`：貼り付けの欄とコピーのボタン。手で：Docker の試験用サーバーを立て、`docker compose logs init` の接続の文字列を `app connect` に渡して、登録・`ROOT_URL` の一致まで確認した（2026-12-02） | — |

### 追記（2026-12-02）合言葉でつなぐ

新しい版番号は付けない。サーバーは別のマシン（NAS・VPS・別の PC）に置き、LAN か VPN でつなぐのがふつう。その人がサーバーで Docker を入れたあとにすることを「`server/setup.sh`（Windows は `setup.ps1`）を1回実行する」だけにし、各 PC は「サーバーのアドレス」と短い「合言葉」を入れてつなぐ。合言葉は PC を足すたびに新しく作る。つないだ PC は自分専用のトークンを OS の資格情報ストアに持ち、合言葉はもう使わない（`AppService::pair`、`ForgejoClient::mint_pair_token`、CLI の `app pair`、画面の「サーバーのアドレスと合言葉で登録」）。接続の文字列と3つの欄は、その下に残した。

| 判断 | 安全側 | 延期するもの |
|---|---|---|
| しくみ | Forgejo 15.0.12 で確かめた事実：トークンを作る API（`POST /api/v1/users/{name}/tokens`）は、パスワードでの Basic 認証でしか通らない。デバイスコードのような流れは無い。新しいサービスやイメージは足さない。そこで `setup.sh pair` は、その間だけ**一時的なサイト管理者 `vcc-git-sync-pair`** を作り、パスワードを合言葉にする。アプリはそのアカウントと合言葉で1回だけ `POST /users/vcc/tokens` を呼び、`vcc` のトークンを作る（サイト管理者はほかのユーザーのトークンを作れる。15.0.12 で確認）。トークンができたら、10 分たったら、Ctrl+C では、スクリプトが一時アカウントを消す。消してもそのアカウントが作った `vcc` のトークンは残る（確認済み） | — |
| 管理者のパスワード | `vcc` のパスワードは触らない（`vcc` 自身のパスワードを合言葉に変える案は、ブラウザ用のパスワードを黙って壊すので採らなかった）。ブラウザで使うパスワードは、`setup.sh password` で新しく作って1回だけ表示する（同じ一時アカウントを使い、管理者の API で `vcc` のパスワードを設定する） | — |
| 「パスワードを変える必要あり」 | `forgejo admin user change-password` は既定で「次にパスワードを変える必要あり」を付け、そのアカウントの API は 403（`You must change your password`）になる（確認済み）。一時アカウントは `--must-change-password=false` で作り、パスワードは API で `must_change_password:false` を付けて設定する | — |
| 秘密を引数に出さない | `change-password --password` は引数に出るので使わない。一時アカウントは `admin user create --random-password` で作り、Forgejo が標準出力に出す最初のパスワードを使って、合言葉への変更をコンテナの中の `curl -K -`（設定を標準入力から読む）で送る。合言葉の使用の検出も、コンテナの中の `sqlite3 -readonly`（`vcc` のトークンの最大の id が増えたか）で、秘密を使わない | — |
| 合言葉の強さ | 紛らわしい `0 O 1 I L` を除いた英大文字と数字 31 種類で 10 文字（`ABCDE-FGHJK` と表示。約 8×10¹⁴ 通り、約 49 ビット）。Forgejo の最短の長さ（8）を満たし、複雑さの規則は既定で無い。Forgejo の回数制限には頼らない前提で、10 分・毎秒 1,000 回でも当たる見込みは 10 億分の 1 未満。アプリは空白と `-` を落とし、大文字にしてから送る | 回数制限 |
| 送り方の規則 | 合言葉はトークンと同じ秘密として扱う。送る前に、トークンと同じ `http://` の規則（`transport`）で止める（同じ `ForgejoClient::new_allowing` を通す）。エラーの文と `Debug` に合言葉もトークンも入れない。CLI は標準入力か `--from-env` でだけ受け取る。画面は伏せ字の欄で、押した後に空にする | — |
| 登録 | できたトークンは、手で入れたときと同じ `token_register_with` に渡す（資格情報ストア、`check_access`、`ROOT_URL` の報告、`http://` の規則はまったく同じ）。トークンの名前は `vcc-git-sync-<PC の名前>`。名前が使用済み（400 `used already`）なら `-2`、`-3`… を付ける | — |
| 断られたとき | 401 は「合言葉が違うか、期限が切れています」。届かないときは「サーバーに届きません」。Forgejo の形でない応答は「この URL に Forgejo の API が見つかりません」。ユーザーが無い（Forgejo の 404）は、ユーザー名を入れるよう言う | — |
| 残りうるもの | スクリプトが Ctrl+C ではなく強制終了されると、一時アカウントが合言葉のパスワードのまま残る。次の `setup.sh pair` が最初に消す。同時に2つの `pair` を動かすことは考えない | サーバー側の有効期限（Forgejo の機能には無い） |
| スクリプト | `setup.sh` は POSIX sh、`setup.ps1` は Windows PowerShell 5.1 で動く同じ中身。アドレスの候補は、このマシンの LAN の IPv4 と、`tailscale` コマンドがあればその名前と IPv4（読むだけ）。`.env` が無ければ `.env.example` から作り、`FORGEJO_ROOT_URL` だけを書き換える。`--root-url`・`--yes`・`--timeout`（`VCC_PAIR_TIMEOUT`）で画面なしでも動く。もう一度実行しても安全。`docker compose up -d` と `init` の `Connection :` の行は変えていない。`setup.ps1` は BOM つきの UTF-8（5.1 は BOM の無いファイルを ANSI として読むため）。.NET Framework の子プロセスの標準入力は、コンソールが UTF-8 のとき BOM から始まるので、コンテナの中で `tr` で落としてから `curl`・`sqlite3` に渡す | — |
| テスト | `forgejo`：合言葉の読み方とトークンの名前、一時アカウントの Basic で owner のトークンを作ること、名前が使用済みのとき次の名前、401・Forgejo の 404・Forgejo でない 404・届かないときの区別、エラーの文と `Debug` に合言葉・トークン・Basic の値が無いこと。`m4_service`：`pair` が手で入れたときと同じ確認・保存・`http://` の規則を通ること、401 で何も保存しないこと。`cli_safety`：`app pair` が引数の合言葉を断り、公開の `http://` は合言葉を読む前に止め、届かないとき何も保存しないこと。`app.test.cjs`：合言葉の欄。手で：Docker の試験用サーバー（`127.0.0.1`）で `setup.sh` と `setup.ps1` を画面なしで動かし、`app pair` でつないだ（2026-12-02、`docs/SERVER-RESULTS.md`） | 本物の Linux・macOS・NAS のホストでの実行、本物の Tailscale のアドレスでつなぐこと |

### 追記（2026-12-03）組み込み先のための口

新しい版番号は付けない。VRCLibMan に `AppService` を組み込んで見つかった足りない口を、どれも追加だけで足した（既存の関数と JSON の形は変えていない）。

| 判断 | 安全側 | 延期するもの |
|---|---|---|
| 通知の行の見つけ方 | `SyncNotice` に `path`（一覧の行・`ProjectStatus::path` と同じ書き方のフォルダ）を足した。`project` はこれまでどおりフォルダ名（始められなかったときはパス）。同じ名前のフォルダが2つあっても行を取り違えない | — |
| オフの解放待ちの再試行 | `service::spawn_off_retry_loop_until(Weak<AppService>, Receiver<()>)` を足した。送り手を捨てるか送るとすぐ抜け、`AppService` が無くなっても次に起きたときに抜ける。待つ間は強い参照を持たない。同期の区画を切り替えられる組み込み先で、スレッドが残らない。`spawn_off_retry_loop` は従来どおり | — |
| 「いまこのプロジェクトを見る」 | `AppService::sync_now(&Path)` を足した。同期が始まっているプロジェクトのワーカーを起こすだけで、呼んだスレッドでは同期しない。次の周で、保存の落ち着き待ち・定期取得までの待ち・再試行までの待ちを飛ばして、ふだんの周（commit・pull・push）を回す。Unity の検出（その周はプロセス一覧を読み直す）、エンジンのロック、競合などの一時停止はそのまま効く。Unity が開いている間は何もせず、閉じた後の最初の周で動く（閉じたときに始まる落ち着き待ちも飛ばす）。エディタ拡張が終了の途中で呼ぶと `Temp/UnityLockfile` がプロセスより先に消えるので、起こされたまま Unity を待つ間は、ロックファイルが無ければプロセス一覧を2秒（`WATCH_TTL`）ごとに読み直す（ロックファイルがある間はふだんの30秒のまま）。一時停止中は停止の確認（読むだけ）だけ。再試行までの待ちも飛ばす（利用者かエディタ拡張がはっきり頼んだ1回なので。ロック待ちのやり直しをすぐ試せる）。その代わり、ワーカーは1周の間にたまった指示（起こす・切り替えの停止など）を順番どおりにまとめて受けてから次の周を回す（1回に64件まで）。周の間に何度起こしても次の周は1回で、サーバーに続けて何周も問い合わせない。オフ・一覧に無い・切り替え中（`HubHandle::wake` が `false` を返す。停止が済む前で一覧にまだ行があっても）・サービス停止中は「このプロジェクトは同期がオンになっていません」で断り、何も始めない。パスの照合（ディスクを読む）はサービスのロックの外で行う | Unity のエディタ拡張からの呼び出し（組み込み先の作業） |
| macOS の PATH（組み込み先） | `process::use_standard_tool_dirs()` を足した。原子的なフラグを立てるだけで、どのスレッドからいつ何度呼んでもよい。以後 `process::command` が作る子にだけ、`PATH` を「親の `PATH`＋存在する `standard_tool_dirs`」にして渡す（`Command::env`。プロセスの環境は書き換えない）。親の `PATH` とフォルダの有無は子を作るたびに読む（スレッドが動いた後に親の `PATH` が変わっても、アプリの実行中に Homebrew を入れても、次の子から合う。費用は `stat` 数回で、子の起動に比べて小さい）。git が起動する git-lfs・LFS のフック・資格情報ヘルパーは子の `PATH` を引き継ぐ。Unix では `vrc-get` など `/` を含まない名前の検索にもこの `PATH` が使われる。`git_lfs_on_path` も同じ `PATH` を見る。macOS 以外とスイッチを入れない場合は何も変えない。組み込み先は起動後に有効にするので、スレッドが1本のときしか安全でない `add_standard_tool_dirs`（`set_var`）は呼ばない。単体アプリと CLI は従来どおり。追記（2026-12-01）が採らなかった「`process::command` ごとに `env`」を組み込み先に限って使う。組み込み先のほかの起動口（Tauri など）には届かないが、機能をオフのままの利用者のプロセスの環境を変えないことを優先した | macOS の実機での確認 |
| 確かめた状態でだけ戻す | `AppService::restore_apply_expecting(project, target, paths, expected_head)`（中身は `Engine::restore_expecting`）を足した。`expected_head` は、利用者が確かめた `restore_view` の `RestorePlan::head`（同じ `HEAD` の id。40 桁か 64 桁の16進で、ほかの形はエラーにして何もしない）。`restore_apply` は戻す前の同期でサーバーの `main` を取り込んでから計画し直すので、確かめたあとにほかの PC が送った commit も、表示に無いまま戻してしまう（失われはしない。履歴に残り、`before` が戻す前を指す）。新しい口は2か所で断る（`outcome: refused`、理由は `report.messages`。既存の断り方と同じ形）。① 同期の前に、`HEAD` が `expected_head` でなければ、commit も fetch もしないで断る（「確認したあとに履歴が進んだため、戻していません。もう一度、何が変わるかを確かめてから戻してください。」、`phase` は保存してある前回の状態）。Unity が開いている・競合で止まっている・同期の途中で Unity が開かれた、という既存の断りと、時点が `main` に無いエラーが先。② 同期の取り込み（pull）のあと、この PC が送る前・ロックを取る前に、取得したサーバーの `main` が `expected_head` かその祖先でなければ断る（「確認したあとに、ほかの PC の変更を受け取りました。戻していません。もう一度、何が変わるかを確かめてから戻してください。」）。取り込んだ commit はいつもの pull と同じく残し、戻す commit は作らない。`phase` は取り込みの結果（ふつう `synced`）。この PC 自身の commit（未 commit の変更を記録したもの、前からの未送信）はサーバーに無いので数えない（計画は未 commit の変更を `uncommitted` と注記で出している）。サーバーが進んでいてこの PC にも送るものがあれば、取り込みは競合になって既存の理由で断るので、②で断るときに送り残すものは無い（あってもいつもの同期が送る）。サーバーに `main` が無い・オフライン・ロック・LFS など同期が止まったときは既存の理由を出し、②は見ない（そのとき取り込んでいれば `HEAD` が動いたので、同じ確認でのやり直しは①で断る）。一部だけ戻すときも同じ規則で、選んだパスに触れない commit でも断る（見直しの1回で済み、「選んだパスの中身が計画と同じか」を比べるより単純で、選んだパスへのほかの PC の変更を黙って戻すことが無い）。`restore_apply` と CLI の `restore --confirm` の動きは変えていない。CLI には `--expect-head <id>`（`--confirm` と一緒のときだけ）を足し、確認の表示に「比べたいまの状態: <id>」を出す | 選んだパスに触れない commit だけなら断らずに戻すこと |
| 文言 | エンジンが画面に返す文から「常駐アプリ」を外した（組み込み先では常駐アプリが無いため）。例：「同期オン（自動同期）」。エンジンの記録の「ロックを解放した。」など、同じ場所の常体の3文を敬体にそろえた | — |
| テスト | `m3b_autosync`：起こすと落ち着き待ち・取得待ちを飛ばすこと、見落とした変更も送ること、Unity が開いている間は送らず閉じたらすぐ送ること、ロックと競合の一時停止は越えないこと、通知の `path`、1周の間にたまった起こす指示が次の1周にまとまること。`v11_unity_process`：終了の途中で起こされたとき、ロックファイルの間はプロセス一覧を余分に読まず、プロセスが消えたら30秒待たずに送ること。`m3b_service`：`sync_now` が始まっているプロジェクトだけを起こし、オフ・一覧に無い・停止中は断ること。`service::switch`：止められる再試行ループが送り手を捨てると抜け（待ちが60秒でも途中で抜ける）、サービスが無くなっても抜け、強い参照を持たないこと。切り替えの停止を待っている間（一覧に行が残っていても）`sync_now` が断ること。`m5_restore`（5件を追加して17件）：確かめたあとにほかの PC が送ると断り、取り込んだものは残って何も戻らず、同じ確認でのやり直しは①で断り、見直してからは新しい計画どおりに戻ること、この PC の未送信の commit と未 commit の変更では断らないこと、確かめたあとに `HEAD` が動いていれば commit も fetch もしないこと（id の形の誤りはエラー）、一部だけ戻すときも同じであること、`restore` は従来どおり同期で取り込んだものも戻すこと。`m3b_service`：同じ断りと見直し後の戻しを、ワーカーが動いたままの `AppService` から。`git_ops::history`：`merge-base --is-ancestor <id> <id>` だけを許すこと。`engine::restore`：`expected_head` の形。CLI：`--expect-head` は `--confirm` が要ること。①か②の確かめを外すと断りのテストが、自分の commit も数える素朴な規則（同期のあとの `HEAD` が `expected_head` と同じか）にすると断らないことのテストが失敗することを確かめた（`restore` の従来の動きのテストは、どちらでも通る） | — |

### 追記（2026-12-04）セッションロック・安全な自動マージ・相手の競合の通知

新しい版番号は付けない。追加した型・フィールドはどれも追加だけで、既存の JSON のフィールドは変えていない（`SyncNotice.key`、`ProjectStatus` の4つ、`LaunchOutcome` の3つ、`EngineReport.auto_merged`・`lock_owner`・`lock_heartbeat_at`、`HistoryEntry.auto_merged`、`NoticeKind::PeerConflict` = `"peer-conflict"`）。

| 判断 | 安全側 | 延期するもの |
|---|---|---|
| Unity を開いている間のロック | §6.3 のセッションロック。開いたときに取り、心拍を送り、閉じたら送ってから解放（送るものが無ければその場で解放）。他PCが持っていた・失ったときは、閉じてもローカルcommitだけで自動では送らない。オフラインでは Unity を止めない | 開いたまま他PCのロックが外れたときに、セッションロックを途中で取り直すこと |
| 起動の順序 | `launch` はロックを pull より前に取り、失敗したら解放し、切り離したエディタを起動したときだけ保持する。他PCのロックなら何も取得しない | — |
| 終わったら起動 | ワーカーが `ls-remote` だけで待ち、ロックが外れたらふだんの起動を行う。取り消し・停止・オフ・この PC で Unity が開いたらやめる | — |
| 別々のファイルの分岐 | M3b の追記（2026-11-04）で「自動マージ禁止」としたものを、§0 I-5 の例外として改めた。退避ブランチがサーバーにあることを先に確かめ、6つの安全規則（§6.4）をすべて満たすときだけまとめる。まとめ方は利用者のファイルごとの採用と同じ commit の作り方 | 同じファイルの中身のマージ（テキストの3方向マージ）は行わない |
| Unity を開いている間の競合 | 通知は閉じるまで出さず、閉じたら自動マージを試してから、まとめられないときだけ1回出す | — |
| 相手の PC の競合 | §6.4 手順6を実装。初回は記録だけ、新しいものを1回だけ、解決されたら取り下げる。同期は止めない | — |
| 通知の重複 | 「最後に言ったこと」を `AutoSettings` ではなく `AppService` が持つ `AnnouncedNotices`（プロジェクトのパスのキーごと）に置き、ハブを作り直しても（設定の保存・`start`）同じ通知を出さない・`on_notice` も呼ばない。解決（`resolved`）で消す。新しい `AppService`（アプリの再起動）では、残っている競合を1回だけ言う。【2026-12-05】エラー通知の `key` は表示文そのままではなくエラー種別（汎用エラーは数字を `#` に正規化した文）とし、空き容量のように数値が変わる再試行でも同じ原因の間は1回だけ通知する（行の `status.message` は最新に更新する）。 | 通知の記録をディスクに残すこと |
| テスト | `m3b_autosync`：別々のファイルの自動マージ（退避ブランチが先・第1親が相手の先端・履歴の `auto-merge`）、規則ごとの断り（同じファイル・`.meta`・GUID・大文字小文字・ファイルとフォルダ・消したフォルダ）、退避ブランチを送れるまでまとめない、Unity を開いている間の競合（閉じたら黙ってまとめる／まとめられなければ1回だけ通知）、相手の競合の通知・取り下げ・初回の記録だけ、同じ記録を分けた新しいワーカーは繰り返さない、セッションロック（心拍・閉じたら解放・送ってから解放・他PCが持っていたとき・失ったとき・オフライン・起動しなかったロックの返却）、`launch` のロックの順序と解放、終わったら起動とその取り消し。`m3b_service`：ハブの作り直しで通知が増えず新しいサービスでは1回出ること、`LaunchOutcome` の相手の名前、生きているロックの奪取を断ること、終わったら起動（確かめ・取り消し・自動の起動）、相手の競合の通知と取り下げ。`engine::automerge`・`git_ops::conflicts` の単体テスト。既存のテストのうち、別々のファイルの分岐が競合になることを前提にしていた2件（`m3b_autosync`・CLI）を、自動マージの確認と同じファイルの競合に置き換えた | Mac の実機・実サーバー（Forgejo）での確認（未確認） |

### v0.4（2026-11-04 JST）

「v0.3 改善勧告書」を反映。アーキテクチャは変えず、勧告書 §6 の維持事項（1プロジェクト＝1リポジトリ、Forgejo＋Git＋Git LFS、Git CLIの同期エンジン、Unity起動中の自動pull禁止、`main` へのforce push禁止、自動マージ禁止、Git refの協調的ロック、ALCOMのDBの読み取り専用利用、プロジェクトごとの同期スイッチ、GUIとエンジンの分離、初期はUnity終了時のみ自動push）はすべて維持した。新しい機構は「別フォルダに取り出す」（`git worktree` の1操作）だけで、ほかは既存の手順の順序・条件の明確化にとどめた。v0.4 で設計を固定し、M0 に進む（検証事項は §15.3）。

**指摘への対応方針**

| 指摘 | 対応方針 | 該当 |
|---|---|---|
| 1 Critical：同期オフ時のロック | オフ時は未送信の有無にかかわらず、ロックを**条件付きで解放**する（他PCのロックは消さない）。未送信はローカル `main` に保持し、確認画面で件数を明示。未送信の有無はロックではなくGit軸 `ahead` で管理。通信断なら「解放待ち」で再試行。再開時は fetch→分岐確認→分岐なら競合退避。Unity終了時のpush失敗でのロック保持は「同期オン中の再試行期間だけ」に限定し、ユーザーが明示解放できる。意図的な編集防止は別機能（MVP外） | §6.3, §10A.5, §7, §4.1, §4.3 |
| 2 High：初回pushとロック | 初回pushも通常と同じく「ロック取得→リモートの `main` 確認→LFS送信→push（非force）→解放」。リモートに別内容があれば上書きせず停止、自分の内容なら成功済みとして続行。失敗時はローカルcommit保持。空リポジトリにロックrefを作れない場合だけの例外とその安全性の根拠を明記（M0で確認） | §10A.4 A, §7, §0 I-4 |
| 3 High：ALCOMのDBの安全な読み取り | SQLiteは読み取り専用接続で直接読み、単純コピーを禁止。コピーが要るときは Backup API。`immutable=1` は使わない。ソース調査では非WAL（M0で `PRAGMA journal_mode` を読み出して確認）。WALでも書き込み可能で開き直さない。LiteDBは共有モードでコピー＋前後のサイズ・時刻比較＋解析失敗時は失敗扱い。読めなければ手動追加。ALCOMのDBへの書き込み・マイグレーションをしない方針は維持 | §10A.2 |
| 4 High：競合復帰の明示 | 3択は維持。①②の実行前に、採用する／しないPC、このPC（②では相手PC）で変わる・消える・戻るファイルの一覧、「自動では統合されない」旨、採用しない側の取り出し先を示す確認画面を必須化。「別フォルダに取り出す」を追加。確認前に作業ツリーを変えない | §6.5 |
| 5.1 取り込み失敗時の状態 | 自動ロールバックしないことを明記。`OnboardingPartial` を追加し、残るファイルの表示、冪等な再試行、「取り込みをやめる」でも削除しないことを定義。状態遷移図を修正 | §10A.4, §4.1, §4.3 |
| 5.2 Git状態の複合表現 | Git軸を独立したフラグと件数（`dirty`・`ahead`・`behind`・`op_in_progress`・`head_on_main`）に変更し、`Clean`・`Diverged` 等は導出条件とした | §4.1 |
| 5.3 Unity起動検知の競合 | I-3 を「検知中は開始しない・実行中の起動を検知して止める」に改め、外部起動自体は防げないと明記。開始前確認、実行中監視、中断できる／できない手順の表、同期途中起動時の復旧手順を追加。LFS取得を fetch／checkout に分離 | §0, §4.4, §7, §9, §4.3 |
| 5.4 LFSの復元確認 | `git lfs ls-files` の表示だけで完了としない。`git lfs fsck`、ポインタでないこと・サイズ一致、`git status` に差分なし、の3条件で完了と判定。詳細はM0で確認 | §7.1, §7 |
| 5.5 テストとフェーズ | M1（ロック無し）のテストからロック前提の期待結果を外し（T4のロック部分はM2へ）、`sync launch` のロック手順をM2からに。§7 にロック条件のフェーズ差を明記。T3・T12・T13・T14を修正、T19〜T24を追加し、各フェーズの完了条件に割り当てた | §15.1, §15.2, §7, §10.1 |
| 一貫性 | §10A.3 の行の「詳細」にロックの明示解放と退避状態の取り出しを追加 | §10A.3 |
| §7-7 残存リスク・M0 | M0の確認事項を V1〜V13 の表に整理（代替案つき）。残るリスクに v0.4 分を追記 | §15.3, §17, §21 |

**一貫性の確認で直した箇所**: §4.1 の見出し（「4つの軸」→「複数の軸」）、同期オフ中のネットワーク操作の例外（ロックの解放待ちの再試行だけ）を §4.1・§10A.5・T13 で揃えた。§10.1 の起動手順のロック部分をM2からに揃えた。

**旧版**: v0.3 を `DESIGN_v0.3.md` として保存。

### v0.3（2026-11-04 JST）

追加した要件: **ALCOMに登録されたプロジェクトごとに、同期する／しないをUIのスイッチで選べる**。v0.2の仕様（不変条件、ロック、競合、操作表、フェーズの骨格など）は変更していない。

| 区分 | 変更 | 該当 |
|---|---|---|
| 新設 | プロジェクトごとの同期スイッチの章。ALCOMとの境界、一覧の取得、一覧UI、オン時・オフ時の動作、ALCOM側の削除・移動、UIの範囲 | §10A |
| 新設 | ALCOMのプロジェクト一覧を**読み取り専用**で取得する方法と、読み取りの規則。読めない場合の**フォルダ手動追加**を仕様化 | §10A.2 |
| 更新 | 【v0.3・調査反映】一覧の取得元を「ソース調査済み、実機はM0で確認」に変更。主: ALCOM専用SQLite `vrc-get.db`（`mode=ro`、`SQLITE_BUSY` は待って再試行、`PRAGMA table_info` で列確認、`is_valid=0` は実体なし、パスは正規化して比較。macOSのパスは推測）。予備: `vcc.liteDb` をコピーして `vrc-get-litedb` で読む。使わない: `vrc-get vcc project list`（配布版に無く、実行すると設定に書き込む）、`vrc-get-vpm` の `ProjectManagement`（書き込み・ロック）、`vrc-get info project`（一覧不可）。ALCOMへの登録は引き続き手動1回 | §10A.2 |
| 更新 | 【v0.3・調査反映】M0 の検証項目を、Windows・Macの実機での読み取り専用確認（場所、`mode=ro`、列、ハッシュ不変）に具体化。T14 の実施内容も同様 | §15.1, §15.2 |
| 新設 | オン時の3ケース（サーバーに無い→作成と初回push案内／同名あり→自動で結び付けない／サーバーにだけある→cloneとALCOM登録の案内） | §10A.4 |
| 新設 | オフ時の動作（自動同期の停止のみ。ローカル・サーバーのデータは削除しない。未送信がある場合の選択とロックの保持） | §10A.5 |
| 新設 | UIなし（トレイ常駐のみ）案との比較。最小UIを採用し、M1・M2はCLIで検証 | §10A.7 |
| 変更 | スコープに同期スイッチを追加。スコープ外に「ALCOMの機能の再実装」を明記 | §1 |
| 変更 | 構成図に一覧と一覧リーダーを追加 | §3 |
| 変更 | 設定ファイルに `[alcom]`（`list_source`、`clone_root`）、`[[project]]` の `source`・`project_id` を追加。保存するのはユーザーの選択だけで、状態は保存しない方針を明記。`.vcc-git-sync/project.json` を新設 | §3.3 |
| 変更 | 状態モデルに「登録」「出どころ」の2軸を追加。一覧の行の表示状態と、登録軸の状態遷移図を追加 | §4.1, §4.2, §4.3 |
| 変更 | 「同期してUnityを起動」と外部起動の検知を、同期オンのプロジェクトだけに限定 | §10.1, §10.2 |
| 変更 | M0に一覧の取得元とAPI権限の検証を追加。M3に一覧・手動追加・オン／オフ、M4にスイッチからの取り込みとclone。各完了条件を更新 | §15.2 |
| 新設 | テスト T13〜T18（オフ後の保全、一覧の読み取り専用性、フォールバック、同名リポジトリ、clone先の制限、ALCOM側での削除・移動） | §15.1 |
| 追記 | トークン権限：APIの読み取りをM3から使う（作成はM4のまま） | §3.1 |
| 追記 | VRCLibManからの流用（設定画面・ダイアログ）、新規部品（一覧リーダー、突き合わせ） | §14 |
| 追記 | リスク（取得元の未確定、APIの呼び出し回数）、ユーザーに決めてほしい論点（UIの形、clone先、オフ時の既定、リポジトリ名） | §17, §18 |
| 旧版 | v0.2 を `DESIGN_v0.2.md` として保存 | — |

### v0.2（2026-11-04 JST）
- v0.1 へのレビューを反映。詳細は §19・§20・§21。旧版は `DESIGN_v0.1.md`。

### 追記（2026-12-13）同じ名前に見えるファイル

実機で起きたこと：Mac で作った zip を Windows で取り込んだプロジェクトは、日本語の名前が NFD のまま記録された。Mac（`core.precomposeunicode=true`）の `git add -A` は、その NFD のファイルを NFC の名前で見て、記録の NFD の項目の横に NFC の写しを足した（`+4/-0`）。Windows（NTFS）は両方を別のファイルとして取り出し、Unity は写しの `.meta` に新しい GUID を振った。§8.2 の `unicode-collision` で、以後の commit はすべて止まり、利用者は見た目が同じ名前を手で直せなかった。

| 判断 | 安全側 |
|---|---|
| 名前の比べ方 | NFC にしてから小文字にしたもの（`git_ops::fold_name`）。Windows と macOS のどちらかで同じファイルになる名前を同じとみなす |
| 「このPCで同じファイルか」 | Unix は `(dev, ino)`、Windows は `canonicalize`（ディスク上の名前）で比べる（`git_ops::same_file`） |
| Mac での発生 | `add -A` のあと、新しく足された項目が、記録にある別の書き方と同じファイルなら、索引から外す（`Repo::drop_staged_aliases`）。変更は記録にある書き方で送られる。外した書き方は、この PC の `.git/info/exclude` の管理ブロックに書き、未追跡としても出さない（記録から消えたり、同じファイルでなくなったりした書き方は、次に外すときにブロックから消す） |
| 片方の名前を消す記録を受け取る | 名前を区別しない PC では、Git は消す方の名前で残す方のファイルも消す（Windows の大文字小文字で再現を確かめた）。HEAD を動かすすべての経路（`merge --ff-only`・`reset --keep`・戻す・自動でまとめる）のあとで、動く前の HEAD から消えた名前と同じ名前の追跡ファイルが無くなっていれば、索引から書き戻す（`Repo::restore_collided_twins`。`checkout-index` は既存のファイルを上書きしない）。利用者が消したファイルは、消えた名前と同じ名前でない限り書き戻さない |
| 直す操作 | `Engine::name_repair_plan`（読むだけ）と `Engine::name_repair`（確認の `fingerprint` が今と同じときだけ）。ぶつかる名前の下のすべてのパスを 1 つの書き方（NFC。大文字小文字は HEAD に多い方）にそろえ、中身（Git が記録する blob）が同じなら 1 つにし、違えば利用者に選ばせる。`.meta` は HEAD にある GUID が 1 つならそれを残す（Unity が写しに振った GUID ではなく、参照されている方）。外すものは先に `.git/vcc-git-sync/name-repair/<時刻>/` に写す。結果は 1 つのローカル commit（`auto: <host> <stamp> names (+a/-d files)`）で、送るのはいつもの同期。Unity 起動中・競合待ち・復帰待ち・Git の操作の途中は断る |
| 途中で止まったとき | 写しを取ってからでないと消さない。フォルダへの変更（残す方の一時名への退避・消したファイル・新しく書いた `.meta`）を順に記録し、commit までのどこかで失敗したら（消せないファイル・途中で開かれた Unity・索引の操作の失敗）、新しいものから元に戻し、索引も HEAD に戻す。中途半端にそろえたフォルダを残さない（残すファイルが無視される一時名のまま残り、次の同期でその削除が送られるのを防ぐ） |
| このPCで選べない書き方の中身 | 名前を区別しない PC では、別の書き方と同じファイルとして開く書き方（または、フォルダに無い書き方）は選べない。その記録の blob がフォルダのどのファイルとも違うときは、確認の `notes` に書き、まとめる前に記録から `<写しの場所>/<パス>.recorded-<blob の先頭 12 桁>` に写す |
| ファイルとフォルダが同じ名前になる | 自動では直さない（`blocking`） |
| 画面への知らせ | `ProjectStatus::repair` に `names`（止まった理由が `unicode-collision:` / `case-collision:`）。`AppService::name_repair_view` / `name_repair_apply` |

残るリスク：受け取り時の保護は新しい版のエンジンにしか無い。まとめた記録が古い版の PC（macOS）に届くと、Git が消したファイルを、その PC は削除として送り返す。直す前に、ほかの PC も新しい版にする（確認の注記に書く）。

### 追記（2026-11-05）同一内容の初回補正

別々のクローンが同じ `.gitignore`・改行補正等をコミットした場合、履歴だけが分岐していても、両先端の tree OID が同一なら内容の競合ではない。未記録の実差分が無く、Unity が開いていないときだけ `reset --keep origin/main` で同じ内容のリモート履歴へ追従する。元の HEAD は reflog に残る。新しい統合コミットや main の push は行わない。tree が異なる場合は、パスの重複の有無にかかわらず、従来どおり退避してユーザーの選択を待つ。自動マージ禁止・片側採用をユーザーが選ぶ方針の変更はない。
