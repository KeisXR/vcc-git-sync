# 同期先のサーバー（Forgejo）を立てる

vcc-git-sync の同期先になる Git サーバー（Forgejo）を、Docker で立てる手順です。
Docker が動く PC・NAS・VPS のどれでも、同じ手順で立てられます。

- 立てるもの: Forgejo（自分で持つ GitHub のようなもの）1つ。Git LFS（大きなファイルの置き場）つき。
- 開けるポート: HTTP の1つだけ（既定は `3000`）。SSH は使いません。
- 置き場所の前提: 家の LAN の中か、VPN（Tailscale など）の中で使います。インターネットにそのまま出すときは「[外へ出すとき](#8-外へ出すとき)」を読んでください。
- 初期設定は自動です。ブラウザの初期設定画面は出ません。管理者のユーザーと、アプリ用のトークンが最初の起動で作られます。

試した結果は [`docs/SERVER-RESULTS.md`](../docs/SERVER-RESULTS.md) にあります。

## 目次

1. [用意するもの](#1-用意するもの)
2. [立てる](#2-立てる)
3. [アプリからつなぐ](#3-アプリからつなぐ)
4. [ふだんの操作](#4-ふだんの操作)
5. [バックアップと戻し方](#5-バックアップと戻し方)
6. [更新のしかた](#6-更新のしかた)
7. [やめ方](#7-やめ方)
8. [外へ出すとき](#8-外へ出すとき)
9. [困ったとき](#9-困ったとき)
10. [この構成について](#10-この構成について)

---

## 1. 用意するもの

- **Docker と Docker Compose**（`docker compose version` で v2 以上が出ること）。
  - Windows・macOS は Docker Desktop、Linux は Docker Engine。NAS は、その NAS の Docker（Container Manager など）。
- **このフォルダ（`server/`）の中身**。リポジトリを clone するか、`server/` だけをサーバーにコピーします。
- **ディスクの空き**。LFS はファイルの全部の版を残すので、プロジェクトの大きさの数倍を見込んでください。
- 各 PC から、サーバーのアドレス（IP アドレスかホスト名）に届くこと。

## 2. 立てる

コマンドは、どれも `server/` フォルダの中で実行します（Windows は PowerShell、macOS・Linux はターミナル）。

1. `.env.example` をコピーして `.env` を作ります。
   ```sh
   cp .env.example .env
   ```
   （Windows の PowerShell なら `Copy-Item .env.example .env`）
2. `.env` をテキストエディタで開き、`FORGEJO_ROOT_URL` を書き換えます。
   ```
   FORGEJO_ROOT_URL=http://<サーバーのアドレス>:3000/
   ```
   - `<サーバーのアドレス>` は、**各 PC がサーバーに届くときに使うアドレス**です。例: `http://192.168.1.20:3000/`、`http://forgejo.example.test:3000/`。
   - ⚠️ **ここが実際のアドレスと違うと、大きなファイル（LFS）の送信が失敗します。** Forgejo は LFS の送り先としてこの URL を PC に返すためです。`localhost` は、サーバーと同じ PC からしか使えません。
   - ポート `3000` がほかのソフトと重なるときは、`FORGEJO_HTTP_PORT` と、URL の中のポートの両方を変えます。
   - 管理者のパスワードを自分で決めたいときは `FORGEJO_ADMIN_PASSWORD` に書きます。空のままなら自動で作られます。
3. 起動します。
   ```sh
   docker compose up -d
   ```
   初回はイメージのダウンロードがあるので、数十秒〜数分かかります。
4. 管理者のパスワードとアプリ用のトークンを表示します。
   ```sh
   docker compose logs init
   ```
   次のような表示が出ます。
   ```
    Server URL : http://<サーバーのアドレス>:3000/
    Admin user : vcc
    Password   : （自動で作ったパスワード）
    App token  : （アプリに登録するトークン）
                 scopes: write:repository,write:user
   ```
   **この2つは、ここでしか表示されません。** パスワード管理ソフトなどに控えてください。
5. 控えたら、表示を消します（ログに残さないため）。
   ```sh
   docker compose rm -f init
   ```
   もう一度 `docker compose up -d` しても、ユーザーやトークンが作り直されることはありません。
6. ブラウザで `FORGEJO_ROOT_URL` の URL を開き、`vcc` と控えたパスワードでサインインできることを確かめます。

## 3. アプリからつなぐ

各 PC の vcc-git-sync で、画面の下の「アクセストークン」の欄に次を入れ、「OS の資格情報ストアに登録」を押します。

| 欄 | 入れるもの |
|---|---|
| サーバーの URL | `FORGEJO_ROOT_URL` と同じ（例: `http://192.168.1.20:3000/`） |
| ユーザー名 | `vcc`（`.env` の `FORGEJO_ADMIN_USER`） |
| トークン | 手順 2-4 の `App token` |

- URL は `http://` か `https://` から書きます（書き忘れると、どちらかを書くよう言われます。アプリは推測で補いません）。前後の空白と末尾の `/` は、あっても無くても構いません。
- 押すと、アプリはまずサーバーに問い合わせ（サーバーには何も書き込みません）、次を確かめてから OS の資格情報ストアに保存します。結果は欄の上の文に出ます。
  - サーバーに届くか（届かなければ「サーバーに届きません」。URL・ポート・サーバーが動いているか）。
  - その URL が Forgejo か（違えば「この URL に Forgejo の API が見つかりません」）。
  - トークンが有効か。**無効なら保存しません**（「トークンが無効です（401）」）。
  - トークンの持ち主がユーザー名と同じか。
  - 権限: 同期（受け取り・送信・ロック）に要る「repository: 読み書き」と、1台目でリポジトリを作るのに要る「user: 読み書き」。足りないときは「トークンに user の読み書きの権限がありません。…サーバーにブラウザでサインインし、右上のアイコン → 設定 → アプリケーション で…作り直して」のように、足りないものを出します（足りなくても保存はします。2台目で受け取るだけなら repository だけで使えます）。
  - すべて通ると「サーバーに届き、トークンが有効で、取り込み（リポジトリの作成）と同期に要る権限があることを確かめました。」と出ます。
- `http://` のサーバーでは「この接続は暗号化されていません。家の LAN や VPN の中だけで使ってください。」と出ます。アプリが `http://` でトークンを送るのは、アドレスが LAN・VPN の中のもの（`192.168.x.x`、`10.x.x.x`、`172.16〜31.x.x`、Tailscale などの `100.64〜127.x.x`、`localhost`）か、名前が `nas.local` や `nas` のような LAN の中の名前のときだけです。それ以外の名前（インターネット上の名前）で `http://` を使うと止まります。そのサーバーを `https://` にするのが勧める方法です。どうしても `http://` で使うときは、「このサーバーに限って、暗号化されていない http:// でトークンを送ることを許可する」に印を付けて登録します（そのサーバーだけに効きます）。CLI では `--allow-plain-http <URL>` です。
- 2台目の PC にも同じトークンを入れられます。PC ごとに分けたいとき（1台だけ無効にしたいときなど）は、[4. ふだんの操作](#4-ふだんの操作)の「トークンを足す」で発行します。
- `http://` のサーバーでは、Git Credential Manager が「暗号化されていない HTTP は勧めない」という警告を出すことがあります。LAN・VPN の中で使う前提なので、そのままで構いません。
- ブラウザでサインインして使う場合は、トークンを入れずに「URL とユーザー名だけ保存」を押します（このときは上の確認はしません）。

## 4. ふだんの操作

| したいこと | コマンド（`server/` の中で） |
|---|---|
| 状態を見る | `docker compose ps` |
| ログを見る | `docker compose logs -f forgejo`（Ctrl+C で抜ける） |
| 止める（データは残る） | `docker compose stop` |
| 動かす | `docker compose up -d` |
| トークンを足す | `docker compose exec -u git forgejo forgejo admin user generate-access-token -u vcc -t <名前> --scopes write:repository,write:user --raw` |
| パスワードを変える | `docker compose exec -u git forgejo forgejo admin user change-password --username vcc --password <新しいパスワード> --must-change-password=false` |

- サーバーの PC を再起動しても、Docker が起動すれば Forgejo も自動で起動します（`restart: unless-stopped`）。
- トークンを無効にするときは、ブラウザで Forgejo にサインインし、右上のアイコン →「設定」→「アプリケーション」から削除します。

### パスワードを忘れたとき

上の表の「パスワードを変える」で、新しいパスワードを設定します。

## 5. バックアップと戻し方

データ（リポジトリ、LFS のファイル、データベース、設定）は、すべて Docker のボリューム `forgejo-data` に入っています。
バックアップは、このボリュームを丸ごと1つのファイル（`.tar`）に写します。書き出し先は既定で `server/backups/` です（`.env` の `FORGEJO_BACKUP_DIR` で変えられます）。

### バックアップを取る

1. Forgejo を止めます（同期の途中のデータが混ざらないようにするため）。
   ```sh
   docker compose stop forgejo
   ```
2. バックアップを取ります。
   ```sh
   docker compose run --rm backup
   ```
   `backup: wrote forgejo-<日時>.tar` と出れば完了です。
3. Forgejo を動かします。
   ```sh
   docker compose start forgejo
   ```
4. できたファイルを、**サーバーとは別のディスクか別の場所**にコピーします。同じディスクにあるだけでは、ディスクが壊れたときに一緒に失われます。

- 止めずに手順2だけを実行することもできます。データベースは SQLite の機能で整合したまま写しますが、そのとき同期の送信が来ていると、そのリポジトリだけ途中の状態が写ることがあります。確実なのは止めて取る方法です。
- 止めている間（数秒〜数分。データの量による）は、各 PC の同期は「オフライン」になり、あとで自動で再開します。

### 戻す

1. Forgejo を止めます。
   ```sh
   docker compose stop forgejo
   ```
2. 戻すファイルを、バックアップの書き出し先（既定は `server/backups/`）に置きます。
3. 戻します。**いまのデータは消えて、バックアップの時点に置き換わります。**
   ```sh
   docker compose run --rm restore forgejo-<日時>.tar --overwrite
   ```
   - 新しいサーバーで、まだ一度も `up` していないとき（ボリュームが空のとき）は、`--overwrite` は要りません。
   - ボリュームにデータがあるのに `--overwrite` を付けないと、何もせずに止まります。
4. 動かします。
   ```sh
   docker compose up -d
   ```
5. ブラウザでリポジトリが見えること、アプリで同期できることを確かめます。

- 管理者のパスワードとトークンもバックアップの時点のものに戻ります。
- バックアップより後に送ったコミットは、サーバーからは消えます。そのコミットを持っている PC があれば、そこから送り直せます。アプリがこの状態でどう動くか（自動で送り直すか）は、まだ確かめていません。
- 別のサーバーへ引っ越すときも同じ手順です。新しいサーバーに `server/` と `.env` を置き、`up` する**前に**手順 2〜4 を行います。アドレスが変わるなら `.env` の `FORGEJO_ROOT_URL` を新しいものにし、各 PC の Git の `origin` とアプリの設定もそのアドレスに変えます。

## 6. 更新のしかた

1. Forgejo のリリースノート（https://codeberg.org/forgejo/forgejo/releases ）で、新しい版と注意点を確かめます。
2. [バックアップ](#バックアップを取る)を取ります。Forgejo は、新しい版で起動するとデータベースを自動で更新します。**古い版には戻せない**ので、戻すにはバックアップが要ります。
3. `.env` の `FORGEJO_VERSION` を新しい版に書き換えます（例: `15.0.13`）。
4. 新しいイメージを取ってきて、作り直します。
   ```sh
   docker compose pull
   docker compose up -d
   ```
5. `docker compose ps` で `forgejo` が `healthy` になることを確かめます。

- 既定の `15.0.x` は長期サポート版（2027年7月15日まで）です。同じ `15.0.x` の中の更新は、主に不具合と安全性の修正です。
- `17.x` などの新しい系列に上げることもできます。系列が変わると、サポートの期間が短くなる（次の系列が出ると早めに終わる）ことがあります。

## 7. やめ方

- **一時的に止める**: `docker compose stop`。データは残り、`docker compose up -d` で戻ります。
- **コンテナを片付ける（データは残す）**: `docker compose down`。ボリューム `forgejo-data` は残るので、`up` すれば元どおり動きます。
- **データごと消す**: 先に[バックアップ](#バックアップを取る)を取ってから、
  ```sh
  docker compose down -v
  ```
  ⚠️ `-v` を付けると、リポジトリも LFS のファイルも**すべて消え、元に戻せません**。各 PC の作業フォルダは消えませんが、LFS の古い版はサーバーにしか無いことが多いです。
- イメージも消すときは `docker image rm codeberg.org/forgejo/forgejo:<版>`。

## 8. 外へ出すとき

既定の構成は HTTP で、通信は暗号化されません。**家の LAN か VPN の中だけで使ってください。**
外から使いたいときは、次のどれかで HTTPS か VPN を前に置きます。どれの場合も、`FORGEJO_ROOT_URL` を **PC が実際に使う URL**（例: `https://forgejo.example.test/`）に変えて `docker compose up -d` し直します。同じマシンの中から転送する方法なら、`.env` の `FORGEJO_BIND=127.0.0.1` で、外から直接 `3000` に届かないようにします。

- **VPN（Tailscale・WireGuard など）**: いちばん簡単で安全です。サーバーと各 PC を同じ VPN に入れ、VPN 上のアドレスを `FORGEJO_ROOT_URL` に書きます。Tailscale なら `tailscale serve` で HTTPS にもできます。
- **リバースプロキシ（Caddy・nginx など）＋証明書**: 自分のドメインがあるとき。**アップロードの大きさの上限を外してください。** nginx は既定で 1MB までしか受け取らないので、`client_max_body_size 0;` が要ります。LFS は1ファイルを1回で送るので、数 GB を受け取れる設定にします。
- **Cloudflare Tunnel**: ポートを開けずに出せますが、Cloudflare の無料プランなどでは**1回に送れる大きさに上限（100MB）**があります。それより大きいファイルの LFS 送信は失敗します。Unity のアセットを扱うなら勧めません。

いずれも、この構成では試していません（[`docs/SERVER-RESULTS.md`](../docs/SERVER-RESULTS.md)）。

## 9. 困ったとき

| 症状 | 原因と対処 |
|---|---|
| `docker compose up` で `required variable FORGEJO_ROOT_URL is missing` | `.env` が無いか、`FORGEJO_ROOT_URL` が空。手順2をやり直す |
| `port is already allocated` | ポートがほかのソフトと重なっている。`.env` の `FORGEJO_HTTP_PORT` と `FORGEJO_ROOT_URL` のポートを変える |
| `dependency failed to start: container ... is unhealthy` | Forgejo が起動できていない。`docker compose logs forgejo` を見る |
| `docker compose logs init` に何も出ない・パスワードが出ない | すでに初期設定が済んでいる（`init: already set up`）。パスワードは「パスワードを変える」で設定し直し、トークンは「トークンを足す」で発行する |
| 小さいファイルは送れるのに、大きいファイル（LFS）だけ失敗する。`LFS: Put "http://…"` や `no such host` と出る | `FORGEJO_ROOT_URL` が、PC が実際に使うアドレスと違う。直して `docker compose up -d` |
| 外から使うと大きいファイルだけ失敗する（`413` など） | 前に置いたプロキシやトンネルのサイズ上限。「[外へ出すとき](#8-外へ出すとき)」 |
| PC からつながらない | サーバーのファイアウォールで `FORGEJO_HTTP_PORT` を開ける。`FORGEJO_BIND` が `127.0.0.1` になっていないか確かめる |

## 10. この構成について

### ファイル

| ファイル | 役割 |
|---|---|
| `compose.yaml` | サービスの定義 |
| `.env.example` | 設定の見本。コピーして `.env` にする（`.env` は Git に入れない） |
| `scripts/prepare.sh` | 初回だけ、Forgejo の暗号用の鍵（`SECRET_KEY`）を作ってボリュームに置く |
| `scripts/init.sh` | 初回だけ、管理者とトークンを作って表示する。済んだ印をボリュームに残し、2回目からは何もしない |
| `scripts/backup.sh`・`scripts/restore.sh` | バックアップと戻し |

スクリプトはどれも Forgejo のイメージの中で動くので、サーバーの OS（Windows・macOS・Linux）に関係なく同じ手順です。

### サービス

| サービス | いつ動くか | すること |
|---|---|---|
| `prepare` | `up` のたびに一瞬（Forgejo より先） | 鍵が無いときだけ作る |
| `forgejo` | 常に | Forgejo 本体 |
| `init` | `up` のたびに一瞬（Forgejo が起動してから） | 初回だけ管理者とトークンを作る |
| `backup`・`restore` | `docker compose run` で呼んだときだけ | バックアップと戻し |

### 設定の要点

- データベースは **SQLite**。個人〜数人で、同時に操作するのが数台までなら十分です。データベースに入るのはユーザーやリポジトリの情報などの小さなものだけで、重いデータ（リポジトリの中身と LFS のファイル）はファイルとして置かれます。別のデータベース（PostgreSQL など）のコンテナを足すと、メモリ・更新・バックアップの手間が増えるので使いません。数十人で使う、多くの PC から同時に送るといった使い方になったら、PostgreSQL への移行を考えます。
- **LFS** は有効で、1ファイルの大きさの上限はありません（`LFS_MAX_FILE_SIZE=0`）。
- **新規登録はできません**。ユーザーは管理者だけが作れます。サインインしないと何も見えません。
- **リポジトリはすべて非公開**（`FORCE_PRIVATE`）。購入したアセットを誤って公開しないためです。
- SSH は使いません（アプリは HTTP(S) とトークンで通信します）。

### `main` の保護

`main` ブランチには「強制 push・削除の禁止」がかかります。アプリが取り込み（1台目）でリポジトリを作った直後に自動でかけ、2台目が受け取るときにも、かかっていなければかけます。ロックと退避用のブランチにはかけません。かけられなかったとき（トークンの権限が足りない、など）は、取り込みは続け、アプリに「`main` の保護をかけられませんでした」と出ます。そのときは、ブラウザでリポジトリの「設定」→「ブランチ」から、`main` に保護の規則を足してください（「プッシュを有効にする」は残し、強制 push は許さない）。API と、かけた状態で同期が通ることの確認は [`docs/SERVER-RESULTS.md`](../docs/SERVER-RESULTS.md) にあります。
