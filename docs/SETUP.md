# ALCOM プロジェクトを Git で複数PC同期する セットアップ手順

VRChat のアバター／ワールドの Unity プロジェクト（ALCOM で管理）を、
**Windows デスクトップ・MacBook・Linux サーバー**の間で Git 同期するための手順書です。

これまでの手順:

> ALCOM でバックアップ → ZIP → 転送 → 展開 → Unity を開く

これが、次の手順に変わります。

> 作業前に `git pull` → Unity で作業 → 作業後に `git commit` と `git push`

```
 [Windows PC] ──┐                         ┌── Forgejo (Docker, SQLite)
                ├── 家の LAN か VPN ────>│     リポジトリ + Git LFS
 [MacBook]    ──┘                         └── Docker のボリューム
```

- サーバー側は **Forgejo**（自前の GitHub のようなもの）を Docker で動かします。Docker が動く PC・NAS・VPS のどれでも構いません。
- 大きなファイル（テクスチャ、FBX、音声など）は **Git LFS** で扱います。
- サーバーは家の LAN か VPN（Tailscale など）の中で使います。インターネットにそのまま公開しません。
- **Git の作業フォルダを Nextcloud、OneDrive、iCloud の同期フォルダの中に置かないでください。** 同期がぶつかって壊れます。

---

## 目次

- [サーバーを立てる](#0-サーバーを立てる)
- [各PCの Git 準備（Windows / Mac）](#5-各pcの-git-準備windows--mac)
- [Git 認証（トークン or SSH）](#6-git-認証トークン-or-ssh)
- [既存プロジェクトを初回リポジトリ化（ZIP / 既存フォルダから）](#7-既存プロジェクトを初回リポジトリ化zip--既存フォルダから)
- [もう1台のPCで clone して ALCOM に登録](#8-もう1台のpcで-clone-して-alcom-に登録)
- [日常の運用フロー](#9-日常の運用フロー)
- [注意事項（必読）](#10-注意事項必読)
- [トラブルシューティング](#11-トラブルシューティング)

---

## 0. サーバーを立てる

サーバー（Forgejo）の立て方は [`server/README.md`](../server/README.md) にまとめました。
`docker compose up -d` だけで、管理者のユーザー、アプリ用のトークン、LFS の設定まで自動で済みます。
バックアップ、更新、外へ出すときの注意も、そちらにあります。

```
vcc-git-sync/
├── server/                  … Forgejo（compose.yaml、.env.example、README.md）
├── docs/SETUP.md            … この手順書
└── templates/
    ├── .gitignore           … Unity + VRChat 用（各プロジェクトのルートへコピー）
    └── .gitattributes       … LFS 対象と改行コード LF 統一（同上）
```

この手順書の例では、サーバーの URL を `http://<サーバーのアドレス>:3000/` と書きます（`server/.env` の `FORGEJO_ROOT_URL`）。
`<user>` は Forgejo のユーザー名（既定は `vcc`）、`<repo>` はリポジトリ名です。

---

## 5. 各PCの Git 準備（Windows / Mac）

### Windows

1. **Git for Windows** をインストールします（https://git-scm.com/ ）。Git LFS と Git Credential Manager が同梱されています。
   - インストール途中の改行コードの質問では、**「Checkout as-is, commit as-is」**を選びます（改行は `.gitattributes` で管理するため）。
2. PowerShell かターミナルで、次を実行します。
   ```powershell
   git config --global user.name  "あなたの名前"
   git config --global user.email "you@example.com"
   git config --global core.autocrlf false     # 改行の自動変換は .gitattributes に任せる
   git config --global core.longpaths true     # 深いフォルダの長いパス対策
   git config --global core.quotepath false    # 日本語ファイル名を化けずに表示
   git config --global init.defaultBranch main
   git config --global pull.rebase false
   git lfs install
   ```
3. プロジェクトは、OneDrive の外にある短いパスに置きます（例: `C:\VRChatProjects\`）。

### Mac

1. Homebrew で入れます。
   ```bash
   brew install git git-lfs
   ```
2. 次を実行します。
   ```bash
   git config --global user.name  "あなたの名前"
   git config --global user.email "you@example.com"
   git config --global core.autocrlf input
   git config --global core.quotepath false
   git config --global core.precomposeunicode true   # 日本語ファイル名の濁点問題(NFD)対策
   git config --global init.defaultBranch main
   git config --global pull.rebase false
   git config --global credential.helper osxkeychain
   git lfs install
   ```
3. プロジェクトは、iCloud の「書類」や「デスクトップ」同期の外に置きます（例: `~/VRChatProjects/`）。

> GUI で操作したい場合は、GitHub Desktop、Fork、SourceTree などが使えます。GitHub 以外のサーバーでも、LFS 込みで使えます。
> この手順書ではコマンドで説明しますが、やっていることは同じです。

---

## 6. Git 認証（トークン or SSH）

どちらか一方を設定すれば OK です。迷ったら **A. トークン（HTTP）** を選んでください。
`server/` の構成は SSH を使わない（HTTP のポート1つだけ）ので、そのサーバーでは **A** を使います。B は SSH を開けたサーバーの場合です。

### A. アクセストークン（HTTP）【おすすめ・簡単】

1. Forgejo の右上アイコン →「設定」→「アプリケーション」→「新しいトークンを生成」を開きます。
   - 権限は `repository` を **読み取りと書き込み**、`user` を **読み取りと書き込み**にします（`user` の書き込みは、アプリがリポジトリを作るときに要ります）。
   - `server/` で立てたサーバーなら、最初の起動のときにこの権限のトークンが作られています（`server/README.md` の手順2）。
2. 表示されたトークンを控えます（一度しか表示されません）。
3. 初回の `git clone` / `git push` のときにユーザー名とパスワードを聞かれます。
   **パスワード欄にはトークンを入力します。**
   - Windows では Git Credential Manager、Mac ではキーチェーンが記憶するので、2回目以降は聞かれません。
4. リポジトリの URL は次の形式です。
   `http://<サーバーのアドレス>:3000/<user>/<repo>.git`

### B. SSH 鍵

1. 各 PC で鍵を作ります（Windows は PowerShell、Mac はターミナル）。
   ```bash
   ssh-keygen -t ed25519 -C "vcc-git-sync"
   ```
2. 公開鍵の内容（Windows: `type $env:USERPROFILE\.ssh\id_ed25519.pub` / Mac: `cat ~/.ssh/id_ed25519.pub`）を、
   Forgejo の「設定」→「SSH / GPG キー」→「キーを追加」に貼り付けます。
3. `~/.ssh/config`（Windows: `C:\Users\<名前>\.ssh\config`）に、次を追記します。
   ```
   Host vcc-git-sync
       HostName <サーバーのアドレス>
       Port 2222
       User git
       IdentityFile ~/.ssh/id_ed25519
   ```
4. 接続を確認します。`ssh -T vcc-git-sync` を実行して、「successfully authenticated」と出れば OK です。
5. リポジトリの URL は次の形式です。`vcc-git-sync:<user>/<repo>.git`
   （Git LFS も SSH 経由で自動的に認証されます）

---

## 7. 既存プロジェクトを初回リポジトリ化（ZIP / 既存フォルダから）

**プロジェクト1つにつき、1回だけ**行う作業です。いちばん新しい状態のプロジェクトがある PC で行います。

### 7-1. 元にするフォルダを用意する

- **その PC に最新のプロジェクトフォルダがある場合**は、そのフォルダをそのまま使えます（ZIP は不要です）。
  - 念のため、ALCOM でバックアップを1つ取ってから始めてください。
- **ALCOM のバックアップ ZIP から始める場合**は、ZIP を新しい場所（例: `C:\VRChatProjects\MyAvatar`）に展開します。

どちらの場合も、**Unity は閉じておきます**。

### 7-2. Unity のシリアライズ設定を確認する（重要）

Unity でプロジェクトを開き、**Edit > Project Settings > Editor** を開きます。

- **Asset Serialization → Mode: `Force Text`**（シーンや Prefab をテキストで保存し、差分を取れるようにします）
- **Version Control → Mode: `Visible Meta Files`**

VRChat 用のプロジェクトは、通常どちらも最初からこの設定です。違っていたら変更し、Unity を閉じます。

ファイルで確認することもできます。次の値なら OK です。
- `ProjectSettings/EditorSettings.asset` の `m_SerializationMode: 2`（2 = Force Text）
- 同じファイルの `m_ExternalVersionControlSupport: Visible Meta Files`

### 7-3. Forgejo にリポジトリを作る

Forgejo 右上の「＋」→「新しいリポジトリ」を開きます。

- 名前: 例 `avatar-xxxx`
- **非公開（プライベート）**にします（既定で非公開です）
- **「リポジトリの初期化」（README や .gitignore の追加）はしません。** 空のリポジトリにしてください。

### 7-4. git 管理を始める

プロジェクトのルート（`Assets/` と `Packages/` と `ProjectSettings/` がある階層）で、次を実行します。
Windows では Git Bash か PowerShell を使います。

```bash
cd <プロジェクトのフォルダ>

# 1) テンプレートを置く（★ add より前に置くこと）
#    templates/.gitignore と templates/.gitattributes をプロジェクトのルートにコピー
#    （Windows のエクスプローラーでドット始まりのファイルが見えない場合は、「表示」→「隠しファイル」をオン）

# 2) 初期化。-b main は必須。省略すると既定ブランチが master になり、同期は全部止まる。
#    手元の bare を作るときも同じで、git init --bare -b main が必須。
git init -b main
git lfs install

# 3) 何が入るか確認（Library/ Temp/ Logs/ UserSettings/ などが出てこないこと）
git status --short | head -50
git add -A
git lfs ls-files | head -30        # png / fbx / psd などがここに出てくれば LFS に入っている

# 4) コミット
git commit -m "初回コミット: ALCOM プロジェクトを Git 管理に移行"

# 5) LFS に入っていない大きなファイルがないか確認（push 前ならやり直しが簡単）
git lfs migrate info --everything --top=15
```

手順5の結果に、数 MB 以上の拡張子が出た場合の対処です。

- 拡張子ごと LFS に入れてよいものは、`.gitattributes` に1行追加します。そのうえで、次を実行します。
  ```bash
  git lfs migrate import --everything --include="*.拡張子"
  ```
- `.asset` が大きい場合は、そのファイルだけをパス指定で `.gitattributes` に追加し、同じように `migrate import --include="パス"` を実行します。
  （`.asset` を全部 LFS にすると、Expression Menu などの差分が見えなくなるためです）

```bash
# 6) サーバーへ push
git remote add origin http://<サーバーのアドレス>:3000/<user>/<repo>.git
#   SSH の場合: git remote add origin vcc-git-sync:<user>/<repo>.git
git push -u origin main
```

初回の push は、LFS のアップロードがあるので時間がかかります。数 GB あると数分〜数十分かかります。
終わったら、Forgejo の画面でファイルが見えることを確認します。画像を開いて「LFS に保存」と表示されていれば OK です。

### 7-5. この PC の ALCOM 登録

- ZIP を展開した新しいフォルダを使った場合は、ALCOM で **「既存のプロジェクトを追加」（Add Existing Project）** からそのフォルダを登録します。
  - 古いフォルダの登録は、混乱を避けるためにリストから外しておきます。
- 既存のフォルダをそのまま git 化した場合は、登録済みなので何もしなくて OK です。

---

## 8. もう1台のPCで clone して ALCOM に登録

clone 元の既定ブランチは `main` でなければならない。bare を自分で作る場合は `git init --bare -b main` を使う。`-b main` が無いと clone 側が `master` になり、`vcc-git-sync` は「HEAD は main ではない」と出して全操作を止める。

```bash
# Windows 例
cd C:\VRChatProjects
# Mac 例
cd ~/VRChatProjects

git clone http://<サーバーのアドレス>:3000/<user>/<repo>.git
#   SSH の場合: git clone vcc-git-sync:<user>/<repo>.git
cd <repo>
git lfs pull         # 念のため（通常は clone 時に LFS の実データも取得される）
```

1. **ALCOM** を開き、「既存のプロジェクトを追加」から、clone したフォルダ（`Assets/` がある階層）を選びます。
   - その PC に以前 ZIP で持ってきた古いコピーがある場合は、ALCOM の一覧から外し、clone した方だけを使います。
2. ALCOM でプロジェクトの管理画面を開きます。
   **パッケージが不足している表示や「解決（Resolve）」ボタンが出たら、実行します。**
   - `.gitignore` の既定設定では、`Packages/` の中身（VRChat SDK、Modular Avatar など）は同期せず、`vpm-manifest.json` をもとに ALCOM が再取得します。
   - そのため、**両方の PC の ALCOM に、同じ VPM リポジトリ（コミュニティリポジトリ）を追加しておく必要があります。**
3. Unity のバージョンが一致しているか確認します（→ 10-1）。合っていれば、ALCOM から Unity を開きます。
4. **初回は Library の再生成で時間がかかります**（数分〜数十分。シェーダーやアセットが多いほど長くなります）。
   止まっているように見えても、待ってください。2回目以降は速くなります。

---

## 9. 日常の運用フロー

### 作業を始めるとき

```bash
cd <プロジェクトのフォルダ>
git pull                # ★ Unity を開く「前」に必ず実行
```

→ ALCOM から Unity を開きます。パッケージが更新されていたら、先に「解決（Resolve）」を実行します。

### 作業を終えるとき

1. Unity で **Ctrl+S（Mac は Cmd+S）** を押し、**File > Save Project** も実行します。
   Prefab やマテリアルの変更は、Save Project を実行するまでディスクに書き出されないことがあります。
2. **Unity を閉じます**（推奨。開いたままだと、書き出されていない変更が残ることがあります）。
3. 次を実行します。
   ```bash
   git status              # 変更されたファイルを確認
   git add -A
   git commit -m "髪色を変更、FXレイヤーに表情追加"
   git push
   ```

### PC を切り替えるとき

- **作業していた PC で必ず push してから**、別の PC で pull します。
- push を忘れて別の PC で作業を始めてしまったら、→ 11 の「コンフリクトした」を参照してください。

### あると便利なコマンド

```bash
git log --oneline -10          # 最近の履歴
git diff                       # まだコミットしていない変更
git restore <ファイル>          # コミット前の変更を取り消す
git checkout <コミットID> -- <ファイル>   # 過去の版のファイルに戻す
```

ALCOM のバックアップ機能は、そのまま併用してかまいません。ただし、日常の同期には使いません。

---

## 10. 注意事項（必読）

### 10-1. Unity のバージョンを全 PC で揃える

- プロジェクトの Unity バージョンは、`ProjectSettings/ProjectVersion.txt` に書かれています。
  ALCOM のプロジェクト一覧にも表示されます。
- **Windows と Mac で、まったく同じバージョン**（例: VRChat 推奨の `2022.3.22f1`。最新の推奨は VRChat 公式ドキュメントで確認してください）を Unity Hub で入れます。
- バージョンが違うと、アセットが再シリアライズされて大量の差分が出たり、互換性の問題が起きたりします。
- Unity のバージョンを上げるときは、1台で移行して push し、もう1台も同じバージョンにしてから pull します。

### 10-2. Force Text / Visible Meta Files

- 手順 7-2 の設定が `Force Text` になっていないと、`.unity` や `.prefab` がバイナリになり、差分もマージもできなくなります。
- **`.meta` ファイルは必ずコミットします。** 消えると、参照（GUID）が切れて、マテリアルや Prefab の参照が外れます。
  Unity 以外のツール（エクスプローラーや Finder）でファイルを移動したり名前を変えたりしないでください。

### 10-3. Library は同期しない／再生成に時間がかかる

- `Library/` はキャッシュです。各 PC で Unity が自動生成します。
- clone した直後や、大きなアセットを pull した後は、インポートに時間がかかります。
- Windows と Mac では、ビルドターゲットの違いでも再インポートが走ることがあります。

### 10-4. 同じシーン／Prefab を2台で同時に編集しない

- `.unity`、`.prefab`、`.controller` などはテキストですが、Unity の YAML を手作業でマージするのは難しいです。
- **基本ルール: 「作業する PC は常に1台だけ」「切り替える前に push」** を守ってください。
- テクスチャ、FBX、PSD などの LFS 上のバイナリは、マージできません。同時に変更すると、どちらか一方を選ぶしかありません。
- （任意）LFS のファイルロックも使えます。`git lfs lock <ファイル>` で編集中の印を付け、`git lfs unlock <ファイル>` で外します。

### 10-5. 購入アセットとライセンス

- Booth などで購入したアバターやアセットは、多くの場合**再配布が禁止**されています。
- リポジトリは必ず**非公開**にし、この Forgejo（自分専用、LAN か VPN の中だけ）以外には push しないでください。
  GitHub などの公開サービスに上げるのも避けてください。

### 10-6. その他

- **作業フォルダを、Nextcloud、OneDrive、iCloud、Dropbox などの同期フォルダの中に置かないでください。**
- **ファイル名の大文字・小文字だけの違いに注意してください。** Windows と Mac は大文字・小文字を区別しないため、`Body.png` と `body.png` が同時にあると壊れます。
- **日本語のファイル名**は、手順5の `core.quotepath false` と `core.precomposeunicode true` の設定で問題なく扱えます。
- **サーバーの容量に注意してください。** LFS は全バージョンを保存するので、テクスチャを何度も更新すると増えていきます。
  ときどきサーバーのディスクの空きを確認してください。
- **サーバーのバックアップと更新:** `server/README.md` の「バックアップと戻し方」「更新のしかた」を見てください。
  - サーバーのディスクが壊れると、LFS の過去のバージョンは失われます。各 PC には、現在のバージョンしかないことが多いためです。バックアップは別のディスクにも置いてください。

---

## 11. トラブルシューティング

| 症状 | 原因 / 対処 |
|---|---|
| PC からつながらない | VPN を使っているなら、PC 側の VPN がオンか確認する。URL のポート `:3000` を忘れていないかも確認。サーバー側は `server/README.md` の「困ったとき」 |
| clone 後に画像がおかしい／FBX が読めない（中身が `version https://git-lfs...` という短いテキスト） | その PC で `git lfs install` をしていない。`git lfs install` → `git lfs pull` を実行する |
| `git push` で LFS のアップロードが失敗する | 認証の問題。トークンの権限（repository 書き込み）を確認する。SSH の場合は `ssh -T vcc-git-sync` で確認 |
| Unity を開くと Missing Script / SDK がない | ALCOM でパッケージの「解決（Resolve）」を実行していない。または、VPM リポジトリがその PC の ALCOM に追加されていない |
| pull 後にピンク色のマテリアル | シェーダー（lilToon、Poiyomi など）のパッケージが解決されていない。ALCOM で Resolve を実行する。Assets 内にあるシェーダーなら、コミットに含まれているか確認 |
| `git pull` で「コンフリクトした」 | 下を参照 |

### コンフリクトしたとき（両方の PC で変更してしまった）

まず `git status` で、`both modified` になっているファイルを確認します。

**どちらか一方の版を採用する**のが安全です。

```bash
# サーバー側（もう一方の PC）の版を採用する
git checkout --theirs -- "Assets/xxx/Main.unity"
# いまの PC の版を採用する
git checkout --ours   -- "Assets/xxx/Main.unity"

git add -A
git commit -m "コンフリクト解消"
git push
```

迷ったら、`git merge --abort` で pull の前の状態に戻せます。
そのあと、両方の版を残したいファイルを別名でコピーしてから、改めて pull してください。
