# 同期先サーバー（`server/`）の確認結果

`server/compose.yaml` で立てる Forgejo を、この Windows PC の Docker（Docker 29.6.2、Docker Compose v5.3.1）で、何も無い状態から立てて確かめた（2026-12-02）。
確かめたのは、この PC の Docker に立てた試験用のサーバーだけで、既存の本番のサーバーには接続していない。試験の後、試験用のコンテナとボリュームは `docker compose down -v` で片付けた。

立て方・使い方は [`server/README.md`](../server/README.md)。

## 版の選び方

Forgejo の公式のリリース一覧（https://forgejo.org/releases/ 、Codeberg の releases API）で 2026-12-02 に確認した。

| 系列 | 最新 | サポート |
|---|---|---|
| 17.x（安定版） | 17.0.2（2026-11-18） | 2027-01-28 まで |
| 15.x（長期サポート版） | 15.0.12（2026-11-18） | 2027-07-15 まで |

既定は **15.0.12** に固定した（`.env` の `FORGEJO_VERSION` で変えられる）。理由:

- 家のサーバーは更新の頻度が低いので、サポートの長い長期サポート版が向く。
- このリポジトリのコードと試験（`docs/M0-RESULTS.md`、`docs/M4-RESULTS.md`）は 15.0.11 で確かめている。15.0.12 は同じ系列の修正版。

## データベース: SQLite で足りるか

足りると判断した。

- データベースに入るのは、ユーザー・リポジトリ・トークン・ブランチ保護などの小さな情報。リポジトリの中身と LFS の実体はファイルとして置かれ、データベースを通らない。
- 利用は個人〜数人、同時に送るのは数台まで。Forgejo の SQLite は WAL モードで動いていた（`forgejo.db-wal` があった）。
- PostgreSQL を足すと、コンテナ・メモリ・更新・バックアップの手順が1つずつ増える。
- 数十人で使う、多くの PC が同時に送り続ける、といった使い方になったら PostgreSQL を考える。

## 手順と観察

試験用の `.env` は次の値（ポートは既存と重ならない `38080`、この PC からだけ届く `127.0.0.1`）。

```
COMPOSE_PROJECT_NAME=vcc-git-sync-fj-test
FORGEJO_ROOT_URL=http://localhost:38080/
FORGEJO_HTTP_PORT=38080
FORGEJO_BIND=127.0.0.1
```

トークンはファイルから読み、`curl -H @<ファイル>` と、環境変数を読む Git の資格情報ヘルパーで渡した。コマンドラインと URL には出していない。

### 1. 何も無い状態から立てる

| 確認 | 結果 |
|---|---|
| `docker compose up -d`（ボリュームなしから） | 約7秒で `prepare` → `forgejo`（healthy）→ `init` の順に済んだ。ブラウザの初期設定画面は通らない（`INSTALL_LOCK=true`） |
| `docker compose logs init` | 管理者 `vcc`、自動生成のパスワード（24文字）、トークン（scopes: `write:repository,write:user`）が表示された |
| `app.ini` | `SECRET_KEY` は空で、`SECRET_KEY_URI = file:/data/gitea/secret_key`（`prepare` が作った 64 文字の鍵、`0600`）。`INTERNAL_TOKEN`・`JWT_SECRET`・`LFS_JWT_SECRET` は Forgejo が自分で作って書いた |
| Forgejo のログ | エラー（`[E]`）・警告（`[W]`）なし |
| `docker compose rm -f init` → `up -d` | `init: already set up (…). Nothing to do.`。ユーザーは1人のまま |
| `docker compose restart forgejo` → `up -d` | 同上。`prepare` は鍵を作り直さない（「created」のログは初回の1回だけ） |
| サインインせずに API | `403 Only signed in user is allowed to call APIs.`（`REQUIRE_SIGNIN_VIEW`） |
| `docker compose config`（`.env` なし） | `required variable FORGEJO_ROOT_URL is missing a value: set FORGEJO_ROOT_URL in .env (README step 2)` で止まる |

最初の試作では、2つの問題があったので直した。

- `init` が `/data/.vcc-git-sync-init-done` を書けなかった（`/data` は root の持ち物で、`init` は uid 1000 で動く）。印は `/data/gitea/` に置くようにした。このとき、ユーザーとトークンは作られた後で印だけが書けなかったので、もう一度 `up` すると「ユーザーはもうある」経路に入り、ユーザーを作り直さずにトークンだけを別名（日時つき）で発行して印を書いた。途中で止まったときの再開も、この経路で確かめたことになる。
- ブラウザの初期設定を飛ばすと、Forgejo のイメージは `SECRET_KEY` を空のままにする。`prepare` が乱数の鍵をボリュームに置き、`SECRET_KEY_URI` で読ませるようにした。

### 2. トークン・API・git・LFS

| 確認 | 結果 |
|---|---|
| `GET /api/v1/user`（発行したトークン） | `vcc`、管理者 |
| `POST /api/v1/user/repos`（`private: true`、`default_branch: main`） | 201。非公開 |
| git push（60MB のダミーを LFS に） | `Uploading LFS objects: 100% (1/1), 60 MB` → `[new branch] main -> main` |
| clone | LFS の実体の SHA-256 が元と一致 |
| 2.3GB（2,300,000,000 バイト）の1ファイルを LFS に push → clone | push 約19秒、clone 約43秒。SHA-256 が一致。1ファイルの大きさの上限（2GiB の境目を含む）に当たらなかった |
| `FORGEJO_ROOT_URL` を実際と違う `http://forgejo.example.test:38080/` にして、`http://localhost:38080/` から push | git の通信は通るが LFS が `LFS: Put "http://forgejo.example.test:38080/…": dial tcp: lookup forgejo.example.test: no such host` で失敗し、push 全体が終了コード 1。README の注意の根拠 |
| `write:repository` だけのトークン | ブランチ保護の作成・一覧は通った（下の表）。`GET /user` などの範囲は `docs/M4-RESULTS.md` と同じ |

### 3. このリポジトリのツールで同期する

**`m4_forgejo`（実サーバー向けの統合試験）**: 合格（約27秒）。

```sh
VCC_GIT_SYNC_M4_FORGEJO_USER=vcc VCC_GIT_SYNC_M4_FORGEJO_URL=http://localhost:38080/ \
VCC_GIT_SYNC_M4_FORGEJO_TOKEN=… VCC_GIT_SYNC_M4_FORGEJO_REPO_TOKEN=… \
  cargo test -p vcc-git-sync --test m4_forgejo
```

取り込み（リポジトリ作成 → ロック → LFS → `main` → 解放）、同名の判定、一覧、clone と LFS の復元が、この構成のサーバーで通った。`VCC_GIT_SYNC_M4_FORGEJO_USER` を付けないと、試験に書かれた既定のユーザー名と合わずに失敗する（試験側の既定値の問題で、サーバーの問題ではない）。

**CLI（`target/release/vcc-git-sync.exe`）**: 一時フォルダに Unity プロジェクトの形のフォルダ（`ProjectVersion.txt`、Force Text の `EditorSettings.asset`、`Packages/*.json`、`.meta` つきの 40MB の PNG とテキスト）を作り、次の順で通った。リポジトリは API で作り、`main` には先に下のブランチ保護をかけておいた。

1. A: `sandbox-copy` → `sync init` → `sync commit` → `sync push --remote <URL>` … `steps: lock-acquire, lfs-push, git-push`、「ロックを解放した」。サーバーの ref は `HEAD` と `refs/heads/main` だけ（ロックは残らない）。
2. B: `GIT_LFS_SKIP_SMUDGE=1 git clone` → `sandbox-mark` → `lfs-status`（ポインタのままなので不完全と出る）→ `sync pull` … `steps: fetch, lfs-fetch, lfs-checkout`。その後の `lfs-status` は「LFS restore checks passed」、PNG の SHA-256 が一致。
3. B で編集 → `sync push`（`commit, lock-acquire, lfs-push, git-push`）→ A で `sync pull`（`fetch, merge, lfs-fetch, lfs-checkout`）。A に B の変更が届いた。

**止まったところ**: CLI の `--token-env` では認証が通らなかった（`fatal: could not read Username for 'http://localhost:38080': terminal prompts disabled`）。CLI は、トークンを `https://` のサーバーにだけ渡す作りになっている（`crates/core/src/git_ops.rs` の `token_host`）。平文の HTTP にトークンを流さないための意図的な制限で、CLI は直していない。上の確認は、`--token-env` を使わず、一時的なグローバル設定（`GIT_CONFIG_GLOBAL`、`GIT_CONFIG_NOSYSTEM=1`）に「環境変数からトークンを読む資格情報ヘルパー」と LFS のフィルタを書いて行った（`m4_forgejo` と同じやり方。トークンは引数に出ない）。

常駐アプリは OS の資格情報ストア（Windows では Git Credential Manager）を使う。この PC の GCM 2.7.3 に、保存されていない `http://localhost:38080` の資格情報を画面なしで問い合わせると、`use of unencrypted HTTP remote URLs is not recommended` という警告を出したうえで、通常どおり問い合わせを続けた（HTTP を拒否はしなかった）。アプリの画面からトークンを登録して HTTP のサーバーと同期することは試していない（下の「未確認」）。

### 4. バックアップと戻し

| 確認 | 結果 |
|---|---|
| 動かしたまま `docker compose run --rm backup` | 約4秒、235MB の `.tar`。データベースは `sqlite3 .backup` で写す |
| `stop forgejo` → `backup` → `start forgejo` | 約5秒、235MB |
| バックアップの後に、リポジトリ `after-backup` を作った | （戻した後に消えていることを見るため） |
| データの入ったボリュームに、`--overwrite` なしで `restore` | `restore: the volume already has data. …` で終了コード 3。何も変えない |
| `docker compose down -v`（ボリュームを消す）→ `restore <ファイル>` → `up -d` | **1回目は失敗**: Forgejo が `attempt to write a readonly database` で起動しなかった。`backup` は root で動くので、写したデータベースが root の持ち物になっていた。`backup.sh` と `restore.sh` の両方で持ち主を uid 1000 に直した |
| 直した後、同じ手順（`--overwrite` つき、と、`down -v` 後の空のボリュームへの両方） | `init: already set up`。リポジトリの一覧はバックアップの時点に戻り、`after-backup` は無い。発行済みのトークンがそのまま使えた。ブランチ保護も残っていた。60MB の LFS ファイルを clone して SHA-256 が一致、`git lfs fsck` OK。CLI で同期したリポジトリの履歴（2コミット）と 40MB の PNG も一致 |
| 戻した後に push | 20MB の LFS を含む push が通り、別に clone して一致。データベースに書けている |

止めずに取ったバックアップ（1行目）からの戻しは試していない。戻しの確認は、止めて取ったものだけ。

### 5. パスワードとトークンの操作

| 確認 | 結果 |
|---|---|
| `docker compose exec -u git forgejo forgejo admin user generate-access-token …` | 追加のトークンを発行できた（`--config` は要らない） |
| `… admin user change-password --username vcc --password … ` | 変わるが、次の API で `You must change your password` になる。`--must-change-password=false` を付けると、そのまま使えた。README には付けた形を書いた |

## ブランチ保護（DESIGN §6.6）

### 呼ぶ API

リポジトリを作った直後（`main` がまだ無い空のリポジトリでもよい）に、次を1回呼ぶ。

```
POST /api/v1/repos/{owner}/{repo}/branch_protections
Content-Type: application/json

{"rule_name": "main", "enable_push": true, "apply_to_admins": true}
```

- 成功は `201`。本文は作った規則（`rule_name`、`enable_push`、`apply_to_admins` など）。
- 同じ名前の規則がもうあるときは `403 {"message":"Branch protection already exist"}`。アプリは、これを「かかっている」として扱える。中身を揃えたいときは `PATCH /api/v1/repos/{owner}/{repo}/branch_protections/main` に同じ項目（`rule_name` 以外）を送ると `200`。
- 確かめるときは `GET /api/v1/repos/{owner}/{repo}/branch_protections`（配列）。
- 要る権限: `write:repository` だけのトークンで、作成も一覧も通った（リポジトリの持ち主として）。アプリのトークン（`write:repository,write:user`）で足りる。
- 項目の意味:
  - `rule_name: "main"` … `main` だけに当てる。ロック ref（`refs/vcc-git-sync/lock`）と退避ブランチ（`vcc-git-sync/conflict/…`）には当たらない（DESIGN §6.6 のとおり）。
  - `enable_push: true` … 書き込み権限のある人は、通常の（fast-forward の）push ができる。`false` にすると、だれも push できなくなる。
  - `apply_to_admins: true` … 管理者にも当てる。この構成ではアプリのユーザーが管理者なので付けておく。ただし、強制 push の拒否は、付けなくても管理者に効いた（下の表）。
  - Forgejo 15 の API には、強制 push を許す項目（Gitea の `enable_force_push` のようなもの）は無い（この版の `/swagger.v1.json` の `CreateBranchProtectionOption` で確認）。保護されたブランチへの強制 push は、いつも拒否される。

### 試した結果

試験用のリポジトリ（`vcc` の非公開リポジトリ）で、`main` を push してから保護をかけ、git から直接試した。比較のため、`main` に当たらない規則だけのリポジトリでも同じことをした。

| 操作 | 保護なし | `{"rule_name":"main","enable_push":true}` | `…,"apply_to_admins":true}` |
|---|---|---|---|
| `main` へ通常の push（30MB の新しい LFS ファイルを含む） | 通る | 通る | 通る |
| `main` へ `--force` | 通る（`forced update`） | **拒否** `Forgejo: branch main is protected from force push` | **拒否**（同じ） |
| `main` へ `--force-with-lease` | 通る | **拒否**（同じ） | **拒否**（同じ） |
| `main` の削除（`git push origin :refs/heads/main`） | 拒否 `branch main is the default branch and cannot be deleted` | 拒否（同じ文言） | 拒否（同じ文言） |
| API で `main` を削除（`DELETE /repos/…/branches/main`） | – | – | `403 can not delete default branch` |
| `refs/vcc-git-sync/lock` の作成（`--force-with-lease=refs/vcc-git-sync/lock:`） | – | 通る | 通る |
| ロックの更新（親の無い別のコミットへ。`--force-with-lease=…:<前の OID>`） | – | 通る（`forced update`） | 通る |
| ロックの削除（`--force-with-lease=…:<今の OID>`） | – | 通る。その後の `ls-remote` に出ない | 通る |
| 退避ブランチ `vcc-git-sync/conflict/pc/…` の作成 | – | 通る | 通る |
| clone して LFS の実体を確認 | – | 一致 | 一致 |

- `main` の削除は、保護が無くても「既定のブランチ」として Forgejo が拒否した。保護による削除の禁止は、既定でないブランチで確かめた。`side` に `{"rule_name":"side","enable_push":true,"apply_to_admins":true}` をかけると、git からの削除は `branch side is protected from deletion`、API からの削除は `403 branch protected` で拒否された。保護の無い `side2` は git から削除できた。つまり、だれかが既定のブランチを `main` 以外に変えても、保護が `main` の削除を止める。
- **空のリポジトリに先に保護をかけてもよい**: 作った直後の空のリポジトリに保護をかけ、その後で `main` を初回 push（`--force-with-lease=refs/heads/main:`、5MB の LFS つき）すると通った。アプリが「作成 → 保護 → 初回送信」の順で呼んでも、初回送信は止まらない。
- **CLI の同期も保護の下で通った**: 上の「3. CLI」は、`apply_to_admins: true` の保護をかけたリポジトリで行った（ロックの取得・解放、LFS、`main` の送信、相手側の pull）。

### アプリへの組み込み（2026-12-02）

上の覚え書きのとおり、アプリに入れた（`ServerApi::protect_main`、DESIGN §6.6）。取り込みでリポジトリを作った直後（初回送信の前）にかけ、`403 Branch protection already exist` は成功として扱い、失敗しても取り込みは止めずに警告を出す。保護をかける前に作ったリポジトリは、2台目が clone するときに `GET` で確かめて、無ければかける。

## HTTP のサーバーでのトークン・保護・登録の確認（2026-12-02 追記）

`server/compose.yaml` で、この PC の Docker に別の試験用のサーバーを立てて確かめた（`COMPOSE_PROJECT_NAME=vcc-git-sync-fj-smooth`、`FORGEJO_ROOT_URL=http://localhost:38181/`、`FORGEJO_BIND=127.0.0.1`、Forgejo 15.0.12）。既存の本番のサーバーには接続していない。試験の後は `docker compose down -v` で、このとき立てたものだけ片付けた。トークンはファイルから読み、引数と URL には出していない。

### CLI で1台目の取り込みから2台目の受け取りまで（HTTP、`--token-env`）

一時フォルダに Unity の形のフォルダ（`ProjectVersion.txt`、Force Text、`Packages/*.json`、5MB の PNG と `.meta`）を作り、`sandbox-copy` したもので行った。

| 操作 | 結果 |
|---|---|
| `app plan --server http://localhost:38181/ --user vcc --token-env TOK` | 標準エラーに「注意: この接続は暗号化されていません。家の LAN や VPN の中だけで使ってください。」を1回。「始められます」 |
| `app start`（同じ引数） | `手順: init, marker, create, protect, commit, push, release`。終了コード 0 |
| `GET …/branch_protections` | `"rule_name":"main","enable_push":true`（作成の直後、初回送信の前にかかっていた） |
| 2台目: `git clone`（LFS は取らない）→ `sandbox-mark` → `sync pull --token-env TOK --remote http://localhost:38181/…` | `steps: fetch, lfs-fetch, lfs-checkout`、`lfs: complete`。PNG の SHA-256 が1台目と一致。トークンは資格情報ヘルパーで、`http://localhost:38181` にだけ渡った |
| 2台目から `main` へ `git push --force` | `Forgejo: branch main is protected from force push` で拒否 |
| `sync pull --token-env TOK --remote http://forgejo.example.test:38181/…`（LAN の外の名前） | トークンを読む前に「…LAN や VPN の中のアドレスに見えないので、トークンを送りません。…https:// にするか、…許可してください」で止まった |

前の「止まったところ」（`--token-env` が HTTP で認証に失敗する）は、これで解消した。

### Git Credential Manager と HTTP（常駐アプリの経路）

常駐アプリは、トークンを `git credential approve` で OS の資格情報ストア（Windows では GCM 2.7.3）に渡し、同期は GCM から受け取る。この経路を、git を直接使って確かめた。`protocol=http`・`host=localhost:38181` で `approve` → 通常の設定のまま `git ls-remote http://localhost:38181/vcc/…` が成功（GCM が HTTP のサーバーにも資格情報を渡した）→ `git credential reject` で消し、`git credential fill` が何も返さないこと、`cmdkey /list` に残っていないことを確かめた。GCM は「host provider の自動判定に時間がかかった」という警告を出すが、動作は変わらない。

### 登録のときの確かめ方（トークンの権限）

権限の違うトークンを `forgejo admin user generate-access-token` で作り、書き込みをしない問い合わせで見分けられることを確かめた（このリポジトリの `ForgejoClient::check_access` が使う方法。`m4_forgejo` をこのサーバーに向けて、すべてのトークンと `write:repository` だけのトークンで合格）。

| 要求 | すべて（`write:repository,write:user`） | `write:repository` | `read:repository,read:user` | `write:user` | 無効なトークン |
|---|---|---|---|---|---|
| `GET /version` | 200 | 200 | 200 | 200 | 401（認証なしは 403） |
| `GET /user` | 200 | 403 `[read:user]` | 200 | 200 | 401 |
| `GET /repos/search?limit=1` | 200 | 200 | 200 | 403 `[read:repository]` | — |
| `POST /user/repos` に `{}` | **422** `[Name]: Required`（作られない） | 403 `[write:user]` | 403 `[write:user]` | 403 `[write:repository]` | — |
| `POST /repos/vcc/<無い名前>/branch_protections` に `{}` | 404 | 404 | 403 `[write:repository]` | 403 `[write:repository]` | — |

権限の検査は、本文の検査やリポジトリの検索より先に行われる。そのため、検査で断られれば 403 に足りない権限の名前が出て、通れば 422／404 で必ず断られる。どちらもサーバーの状態は変わらない。トークンの権限そのものを読み出す API（`GET /users/{name}/tokens`）は、パスワードでのサインインが要るので使わない。

## 改名されたリポジトリの古い名前での再取り込み（2026-12-02 追記）

`server/compose.yaml` で、この PC の Docker に別の試験用のサーバーを立てて確かめた（`COMPOSE_PROJECT_NAME=vcc-git-sync-fj-rename-test`、`FORGEJO_ROOT_URL=http://localhost:38282/`、`FORGEJO_BIND=127.0.0.1`、Forgejo 15.0.12）。既存の本番のサーバーには接続せず、設定（`VCC_GIT_SYNC_CONFIG`）と ALCOM の一覧（`--root`）は一時フォルダに向けた。試験の後は `docker compose down -v` で、このとき立てたものだけ片付けた。

| 操作 | 結果 |
|---|---|
| API でリポジトリを作成 → `PATCH /api/v1/repos/vcc/<name>` で改名 → 改名前の名前へ `GET /api/v1/repos/vcc/<old>`（転送を追わない） | `301 Moved Permanently`、`Location: /api/v1/repos/vcc/<new>`（大文字小文字が違う問い合わせでも同じ 301）。その後 `POST /api/v1/user/repos` で古い名前を指定すると `201 Created` で新しい ID のリポジトリが作られ、古い転送は置き換わった |
| CLI: 一時フォルダのプロジェクトを `sandbox-copy` → `app plan` → `app start --name RenameTrial` で取り込む | 終了コード 0、`手順: init, marker, create, protect, commit, push, release`（リポジトリ ID 3） |
| API で `vcc/RenameTrial` を `vcc/RenameTrial-old` に改名し、`GET /api/v1/repos/vcc/RenameTrial` を確認 | `301 Moved Permanently`、`Location: /api/v1/repos/vcc/RenameTrial-old` |
| CLI: 別の一時フォルダで同じ名前の `app plan --in-place --name RenameTrial` → `app start --in-place --name RenameTrial` | `plan` は転送エラーにならず「始められます」。`start` は終了コード 0、`手順: record-in-place, init, marker, create, protect, commit, push, release` |
| 取り込み後の API 確認 | `vcc/RenameTrial`（新しい ID 4、非空）と `vcc/RenameTrial-old`（古い ID 3、非空）が両方存在し、`GET /api/v1/repos/vcc/RenameTrial` は `200 OK` で新しいリポジトリを返した |

クライアントは転送を一切追わず（`redirects(0)`）、`GET /api/v1/repos/{owner}/{repo}` の 301／302／307／308 のうち `Location` が同じサーバー（同じ scheme・host・port とパス接頭辞）の別の `owner/repo` の API パスを指すときだけ「その名前は空き」とみなす。

## `FORGEJO_ROOT_URL` の食い違い検知の確認（2026-12-02 追記）

`server/compose.yaml` で、この PC の Docker に別の試験用のサーバーを立てて確かめた（`COMPOSE_PROJECT_NAME=vcc-git-sync-fj-rooturl-test`、`FORGEJO_HTTP_PORT=38383`、`FORGEJO_BIND=127.0.0.1`、Forgejo 15.0.12）。既存の本番のサーバーには接続せず、設定（`VCC_GIT_SYNC_CONFIG`）と ALCOM の一覧（`VCC_GIT_SYNC_VCC_ROOT`）は一時フォルダに向け、トークンは `--token-env` 経由で渡した（OS の資格情報ストアには書いていない）。試験の後は `docker compose down -v` で、このとき立てたものだけ片付けた。

| サーバーの `FORGEJO_ROOT_URL` | 操作（`--server http://localhost:38383/`） | 結果 |
|---|---|---|
| `http://192.168.1.20:38383/`（わざと別アドレス） | `app plan`（LFS 1件あり、フル権限トークン、`GET /api/v1/user` 200 の `html_url`） | `止める理由:` に「サーバーの設定では、このサーバーのアドレスは `http://192.168.1.20:38383/` ですが、この PC は `http://localhost:38383/` でつないでいます。…`FORGEJO_ROOT_URL` を `http://localhost:38383/` にして…」が出て「このままでは始められません。」 |
| 同上 | `app plan`（LFS 0件、フル権限トークン） | `確認してください（送信は止めません）:` に同じ文が出て「始められます（app start で実行）。」 |
| 同上 | `app plan`（LFS 1件あり、`write:repository` のみ、`GET /api/v1/user` 403 の `url`） | `write:user` 不足に加えて、`FORGEJO_ROOT_URL` 食い違いも同じ文で `止める理由:` に出た |
| 同上 | `app server-list`（フル権限トークン） | `注意:` に同じ食い違いの文が出た |
| 同上 | `app start`（LFS 1件あり、フル権限トークン） | `状態: blocked`・終了コード 1 で停止。`.git` もサーバーのリポジトリも作られず、食い違いの文は1回だけ出力 |
| `http://localhost:38383/` に直して `docker compose up -d` | `app plan`（LFS 1件あり、フル権限トークン） | 食い違いの文は出ず「始められます（app start で実行）。」 |
| 同上 | `app plan`（LFS 1件あり、`write:repository` のみ） | `write:user` 不足だけが `止める理由:` に出て、食い違いの文は出ない |
| 同上 | `app server-list`（フル権限トークン） | 食い違いの注意は出ない |
| 同上 | `cargo test -p vcc-git-sync --test m4_forgejo`（フル権限・`write:repository` のみの両方で `check_access` の `root_url_status == Ok` を検証） | 合格（約17秒） |

## `setup.sh`・`setup.ps1` と合言葉でつなぐ確認（2026-12-02 追記）

この PC（Windows）の Docker に、`server/` の一時コピーから試験用のサーバーを立てて確かめた（`COMPOSE_PROJECT_NAME=vcc-pair-check`、`FORGEJO_HTTP_PORT=3918`、`FORGEJO_BIND=127.0.0.1`、Forgejo 15.0.12）。`setup.sh` は Git Bash の `sh` で、`setup.ps1` は Windows PowerShell 5.1 で、画面なし（`--root-url http://127.0.0.1:3918 --yes`、`-RootUrl … -Yes`）で動かした。つなぐ側は CLI の `app pair --from-env`。PC ごとに設定（`VCC_GIT_SYNC_CONFIG`）を一時フォルダに分け、資格情報は `GIT_CONFIG_GLOBAL` で一時フォルダのファイルに保存する helper を使い（`GIT_CONFIG_NOSYSTEM=1`）、OS の資格情報ストアには触れていない。PC の名前は `VCC_GIT_SYNC_HOST`（`pc-a` など）で決めた。終わったら `docker compose -p vcc-pair-check down -v` で片付けた。

まず仕組みの前提を、同じ版の別の試験用サーバーで確かめた：

| 確かめたこと | 結果 |
|---|---|
| サイト管理者が、Basic 認証（パスワード）で別のユーザー（`vcc`）のトークンを作れるか | 201。できたトークンは `vcc` のもの |
| 同じ名前のトークンをもう一度 | 400 `access token name has been used already` |
| 違うパスワード | 401（Forgejo の形の JSON） |
| `admin user change-password` の既定 | 「パスワードを変える必要あり」が付き、API は 403 `You must change your password`。`--must-change-password=false` なら通る |
| 作ったアカウントを消したとき | そのアカウントが作った `vcc` のトークンは残る |
| パスワードの最短の長さ | 8 文字（7 文字は断られる） |
| イメージの中の `sqlite3`・`curl` | どちらもある |

`setup.sh`（Git Bash の `sh`）：

| 操作 | 結果 |
|---|---|
| 初回（`.env` に `FORGEJO_ROOT_URL` なし） | `.env` に `FORGEJO_ROOT_URL=http://127.0.0.1:3918/` を足し（ほかの行はそのまま）、起動、`init` を待って、アドレスと合言葉を表示 |
| その合言葉で `app pair`（小文字で入力） | 登録済み、トークン `vcc-git-sync-pc-a`、`root_url_status: ok`、権限はすべてあり。スクリプトは「つながりました（…pc-a）」と出して終了コード 0 |
| 使った後の合言葉 | 401。一時アカウントは消えている |
| `pair --timeout 15` で使わずに待つ | 待っている間は合言葉が通り（200）、時間が来ると「時間が来たので…」と出て終了コード 2、その後は 401 |
| `pair` を動かして SIGINT（Ctrl+C と同じ） | 終了コード 130、その後は 401、一時アカウントは消えている |
| もう一度 `setup.sh`（設定済みのサーバー） | `.env` はそのまま、新しい合言葉（前と違う）。`pc-b` でつないで `vcc-git-sync-pc-b` ができた。`pc-a` のトークンもそのまま使える |
| 同じ PC 名でもう一度 | `vcc-git-sync-pc-a-2` になった |
| `setup.sh password` | 20 文字の新しいパスワードを表示し、それで `vcc` の Basic 認証が通った |
| `docker compose logs init` | `Connection :` の行はこれまでどおりある |
| アドレスの選択（入力なし・番号の間違い・`forgejo.example.test` と入力） | 入力なしと番号の間違いは理由を出して止まる。名前を入れると `http://forgejo.example.test:3919/` のようにポートを足して `.env` に書く |

`setup.ps1`（Windows PowerShell 5.1）：

| 操作 | 結果 |
|---|---|
| 初回（新しいボリューム） | `setup.sh` と同じ。`app pair` で `vcc-git-sync-pc-a`、`root_url_status: ok`、使った後は 401 |
| `setup.ps1 pair` を2回目 | 合言葉は前と違い、`pc-b` でつないで `vcc-git-sync-pc-b`。両方のトークンが使える |
| `-Timeout 6`・`-Timeout 12` で使わずに待つ | 終了コード 2、その後は 401 |
| `setup.ps1 password` | 新しいパスワードで Basic 認証が通った |
| もう一度 `setup.ps1 -Yes`（設定済み） | `.env` は変わらない |

見つけて直したこと：`setup.ps1` で、ときどき一時アカウントに合言葉を設定できなかった。.NET Framework の子プロセスの標準入力が、コンソールの文字コードが UTF-8 のとき BOM から始まり、`curl -K -` が1行目を読めなかったため。コンテナの中で BOM のバイトを落としてから渡すようにし、入力の文字コードを BOM つきの UTF-8 にした場合となしの場合の両方で通ることを確かめた。

未確認：Linux・macOS・NAS の本物のホストでの `setup.sh`。別の PC から LAN や Tailscale のアドレスでつなぐこと（この PC の Tailscale の名前とアドレスが候補に出ることだけは見た）。`setup.ps1` での Ctrl+C（同じ `finally` を通る時間切れは確かめた）。アプリの画面からの「合言葉で登録」（自動テストだけ）。

## 未確認

- **アプリの画面からの接続**: デスクトップアプリの画面そのものを操作して、トークンを登録し、この HTTP のサーバーと同期すること。画面の下の処理（`AppService::token_register_with`）は自動テストで、GCM が HTTP のサーバーに資格情報を渡すことは上の「Git Credential Manager と HTTP」で確かめたが、画面を通した一続きの操作はしていない。
- **macOS・Linux・NAS で立てること**: 試したのは Windows の Docker（Docker Desktop の Linux コンテナ）だけ。スクリプトはすべてイメージの中の BusyBox で動くので、OS による違いは小さいと見ているが、試していない。SELinux のある Linux では、`./scripts` のマウントに `:z` が要る可能性がある。
- **止めずに取ったバックアップからの戻し**（取れることだけは確かめた）。
- **`forgejo dump`**: 使っていない。ボリュームを写す方法だけを用意した。
- **版の更新**（15.0.12 から先へ）と、別の系列（17.x）での動作。
- **LAN の別の PC からの接続**: 試験は `127.0.0.1` だけに公開して、同じ PC から行った。`FORGEJO_BIND=0.0.0.0` で別の PC から届くことは試していない。
- **外へ出す構成**（リバースプロキシ、Tailscale、Cloudflare Tunnel）: README で案内しただけ。Cloudflare の 100MB の上限は Cloudflare の公開情報によるもので、試していない。
- **数台からの同時の送信**と、SQLite での負荷。
- **Web 画面でのブランチ保護の設定**: API でだけ確かめた。

## 画面の「合言葉で登録」と「接続の文字列」の確認（2026-12-02 追記）

デスクトップアプリ（`vcc-git-sync-desktop`、リリースビルド）の本物のウィンドウを、WebView2 の DevTools プロトコル（CDP、`WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--remote-debugging-port=…`）で操作して確かめた。サーバーは `server/` の一時コピーを `setup.sh`（Git Bash の `sh`、`--root-url http://127.0.0.1:3929/ --yes --timeout 3000`）で立てた試験用のもの（`COMPOSE_PROJECT_NAME=vcc-ui-check`、`FORGEJO_HTTP_PORT=3929`、`FORGEJO_BIND=127.0.0.1`）。

つなぐ側の PC は、同じ PC の上で起動したアプリを PC ごとに分けた：設定（`VCC_GIT_SYNC_CONFIG`）、ALCOM の一覧（`VCC_GIT_SYNC_VCC_ROOT`、空の一時フォルダ）、WebView2 のデータ（`WEBVIEW2_USER_DATA_FOLDER`）を一時フォルダに置き、資格情報は `GIT_CONFIG_NOSYSTEM=1` と `GIT_CONFIG_GLOBAL`（一時フォルダのファイルに保存するシェル関数の helper。アプリはこれを受け付ける）にした。OS の資格情報ストアと、本物の設定には触れていない。PC 名は `VCC_GIT_SYNC_HOST` で決めた（以下 `pc-a`・`pc-b` と書く）。合言葉・接続の文字列は、スクリプトの出力やクリップボードから一時ファイルに取り、CDP で欄に入れた（画面に表示せず、記録にも残していない）。

### 結果（見たこと）

| 項目 | 結果 | 画面の文言（そのまま） |
|---|---|---|
| (a) 登録の欄の並び | 「アクセストークン」の中が、上から「サーバーのアドレスと合言葉で登録」→「接続の文字列で登録」（と「接続の文字列をコピー（ほかの PC 用）」）→ http を許可するチェック →「手で入れる場合」（サーバーの URL・ユーザー名・トークン）の順 | 見出し: 「サーバーのアドレスと合言葉で登録」「接続の文字列で登録」「手で入れる場合」 |
| (b) 正しい合言葉（ハイフンつきの大文字）で `pc-a` から登録 | 登録された。サーバーに `vcc-git-sync-pc-a` ができ、一時アカウントは消えた。`setup.sh` は「つながりました（この PC 用のトークン: vcc-git-sync-pc-a）。合言葉はもう使えません。」と出して終了コード 0。合言葉の欄は空に戻った。約 3.5 秒 | 下の表示: 「この PC のトークン「vcc-git-sync-pc-a」を登録しました。合言葉はもう要りません。 この接続は暗号化されていません。家の LAN や VPN の中だけで使ってください。」 欄の状態: 「登録済みです（トークン自体は表示しません）。 この接続は暗号化されていません。家の LAN や VPN の中だけで使ってください。」「サーバーに届き、トークンが有効で、取り込み（リポジトリの作成）と同期に要る権限があることを確かめました。サーバーのアドレスの設定も合っています。」 |
| (c) 違う合言葉（形は正しい） | 断られた。一時アカウントは残り、正しい合言葉はそのまま使えた（(g) と (b) の順で確かめた） | 「合言葉が違うか、期限が切れています（401）。サーバーで setup.sh pair（Windows は setup.ps1 pair）をもう一度実行して、表示された新しい合言葉を入れてください。」 |
| (d) 使った後の合言葉（別の新しい設定から） | 断られた。トークンは増えない | (c) と同じ文言 |
| (e) `setup.sh pair` をもう一度 → `pc-b` から小文字で入力 | 合言葉は前と違うもの。登録され、`vcc-git-sync-pc-b` ができた（`pc-a` とは別の名前）。`setup.sh` は「つながりました（この PC 用のトークン: vcc-git-sync-pc-b）。…」で終了コード 0 | 「この PC のトークン「vcc-git-sync-pc-b」を登録しました。合言葉はもう要りません。 この接続は暗号化されていません。…」 |
| (f) 「接続の文字列をコピー（ほかの PC 用）」 | `pc-a` で押すと、クリップボードに `vccsync1:` で始まる1行が入った。これを標準入力で `vcc-git-sync app connect` に渡すと、別の一時設定で登録でき、`ROOT_URL: ok`。また、新しい一時設定のアプリの「接続の文字列」の欄に Ctrl+V（CDP のキー入力）で貼り付けて「接続の文字列で登録」を押すと登録された | コピー: 「接続の文字列をコピーしました。ほかの PC のアプリに貼り付けてください。パスワードと同じ秘密なので、チャットや公開の場所には貼らないでください。」 登録: 「接続の文字列で登録しました。 この接続は暗号化されていません。家の LAN や VPN の中だけで使ってください。」 |
| (g) 断られる helper（`store`）で合言葉を入れる | 断られた。サーバーのトークンの一覧は変わらず、一時アカウントも残り、その同じ合言葉で (b) が成功した。helper なし（空の設定）でも同じく、サーバーには何もできなかった | `store`: 「safety: credential.helper が store（平文ファイル）です。トークンは保存しませんでした。OS の資格情報ストアに切り替えてください。」（起動直後から欄の状態にも同じ文） helper なし: 「Git の認証情報ヘルパーが設定されていません。Windows は Git Credential Manager、macOS は osxkeychain を設定してください。トークンは保存しませんでした。」 |

サーバーのトークンは、Forgejo のデータベースを読み取り専用で見て数えた（初回の `vcc-git-sync` のほかは、(b) と (e) の2つだけ）。

### 見つけたこと（直していない）

- **結果の表示がページのいちばん下に出る。** 合言葉のボタンはページの下のほうにあり、結果や断られた理由は、さらに下の共通の表示（`#message`）に出る。この確認の画面の大きさでは、ボタンを押した位置から結果が見えるかは試していない（CDP では見た目のスクロール位置を確かめていない）。
- **`store` の helper の断りの文が「safety: 」で始まる。** 内部のエラーの種類の名前がそのまま画面に出ている。
- **ウィンドウが前面にないと「接続の文字列をコピー」が失敗する。** CDP から前面に出さずに押すと「NotAllowedError: Failed to execute 'writeText' on 'Clipboard': Document is not focused.」が出た。人がクリックするときはウィンドウが前面にあるので起きにくいと見ている（推測）。トレイのメニューなどから押す経路はない。
- **同じ PC でアプリを2つ起動すると、2つ目が起動できない**（WebView2 のデータのフォルダが同じため、`0x8007139F` で終了）。この確認では `WEBVIEW2_USER_DATA_FOLDER` で分けて避けた。ふつうの使い方（1台に1つ）では起きない。なお、WebView2 のデータは `LOCALAPPDATA` の環境変数ではなく、OS の既定の場所（`%LOCALAPPDATA%\app.vcc-git-sync.desktop`）に作られる。1つ目の起動でそこにできたフォルダは確認の後で消した。

### 未確認

- **トレイのアイコンと OS の通知**: CDP からは見えない。
- **人の目で見た画面の見え方**（ウィンドウの大きさ、スクロール、結果の文が目に入るか）: 確かめたのは CDP のスクリーンショット（ページ全体）だけ。
- **キーボードで1文字ずつ打つ入力**: 合言葉は CDP で欄の値として入れた（貼り付けは (f) で Ctrl+V のキー入力として確かめた）。
- **同じ PC 名でもう一度つないだときの名前の連番（`-2`）を画面から**: CLI では前に確かめた（上の「`setup.sh`・`setup.ps1` と合言葉でつなぐ確認」）。
- **`setup.ps1` で立てたサーバーに画面からつなぐこと、別の PC や Tailscale のアドレスからつなぐこと**: 同じ PC の `127.0.0.1` だけで試した。
- **https のサーバー**: 暗号化された接続での表示（http の注意が出ないこと）は試していない。
