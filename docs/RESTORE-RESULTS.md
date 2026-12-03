# 過去の状態に戻す操作：手順と試行の結果（2026-12-02）

このツールは Unity を閉じるたび（と保存のあと）に自動で commit して送るので、サーバーと各 PC に履歴がたまっている。その履歴を使って、Git を知らなくても「昨日の状態に戻す」「間違えて消したファイルを取り戻す」ための操作を入れた。判断の理由は `docs/DESIGN.md` §22 の「追記（2026-12-02）過去の状態に戻す操作」、バックアップとしての位置づけは §11。

画面はまだ無い（VRCLibMan に統合するときに作る）。いまは CLI で使う。画面から呼ぶ形（`AppService::history`・`restore_view`・`restore_apply`）は用意してある。確かめた計画のとおりにだけ戻す `AppService::restore_apply_expecting`（`restore_view` の `head` を渡す。確かめたあとに履歴が進んだか、戻す前の同期でほかの PC の変更を受け取ったら、戻さずに断る。2026-12-03、§22 の「追記（2026-12-03）組み込み先のための口」）もある。

## しくみ（要点）

- 戻した結果は**新しい記録（commit）**として積み、いつもどおり送る。履歴を書き換えない（巻き戻さない、強制送信しない）。だから、ほかの PC はいつもの同期で同じ状態になり、「戻したこと」自体も履歴に残り、戻す前の時点にもまた戻せる。
- 戻す前に、いつもの同期をする（未保存の変更を記録 → サーバーの変更を取り込む → 未送信を送る）。それができないとき（オフライン、ほかの PC が使用中、競合で止まっている、Unity が開いている）は**戻さない**。
- 一部だけ戻すときは、ファイルと `.meta` を組で、フォルダは中身と `.meta` ごと戻す。`.meta` が欠ける戻し方は断る。
- `Library` などの追跡していないフォルダには触らない。戻すと現れるファイルの場所に、追跡していないファイルがあれば、上書きせずに止める。
- LFS のファイルは、作業フォルダを変える前にその時点の実体を取ってくる。取れなければ何も変えない。

## CLI の使い方

対象は、同期の対象になっているフォルダ（マーク済みサンドボックス、または `app start --in-place` で同期を始めた本物のプロジェクト）だけ。`--remote` を省くと、そのフォルダの `origin` を使う。どれも `--json` を付けると、画面と同じ形の JSON を出す。

```text
# 履歴（新しい順。既定 20 件、最大 200 件）。読むだけ。サーバーには問い合わせない
vcc-git-sync sync --repo <フォルダ> history [--limit 20] [--skip 0]

# ある時点といまの差分（増える・減る・変わる）。読むだけ
vcc-git-sync sync --repo <フォルダ> show <id> [--path <相対パス>]...

# 戻す。--confirm が無ければ、何が変わるかを出すだけで何も変えない
vcc-git-sync sync --repo <フォルダ> restore <id> [--path <相対パス>]...
vcc-git-sync sync --repo <フォルダ> restore <id> [--path <相対パス>]... --confirm
```

- `<id>` は `history` の左端の 7 文字（先頭 4 文字以上なら可）。
- `--path` は複数指定できる。ファイルでもフォルダでもよい。`\` 区切りでもよい。指定したファイルの `.meta`、フォルダの中身とフォルダの `.meta` は自動で含まれる。
- 一覧の続きは、最後に出る「続き: --skip N」をそのまま付ける。
- 戻したあと「元に戻すには: sync restore <id> --confirm」と出る。その id が戻す直前の状態。
- 確認の表示の「比べたいまの状態: <id>」を `--confirm --expect-head <id>` で渡すと、確かめたあとに履歴が進んだときや、戻す前の同期でほかの PC の変更を受け取ったときは戻さない（終了コード 1）。
- 終了コード：`history`・`show` は 0。`restore` は、確認だけで戻せるとき・何も変わらないとき・戻して送れたときが 0。戻さなかった（理由を表示）・戻したがまだ送れていない・確認の時点で戻せない（`.meta` が欠けるなど）ときが 1。戻して送れたが VPM の復元（resolve）だけ終わっていないときが 2。

### 戻らなかったとき

| 表示 | 意味と、すること |
|---|---|
| サーバーに届かないため…戻していません | オフライン。未保存の変更はこの PC に記録してある。つながってから、同じ `restore` をもう一度 |
| ほかの PC が使用中（ロック） | そのPCで Unity を閉じ、同期が終わってからもう一度 |
| 競合で止まっている | 先に `sync recover`（競合の解決）を済ませる |
| Unity が開いています | Unity を閉じてからもう一度 |
| その時点の LFS のファイルを取れなかった | 何も変わっていない。つながってからもう一度 |
| 同じ場所に追跡していないファイルがある | そのファイルを別の場所へ移してからもう一度（このツールは消さない） |
| `.meta` が無くなります | 選んだファイル・フォルダの `.meta` がその時点に無い。`.meta` を含む時点を選ぶか、フォルダごと戻す |
| phase: `pending-push`（戻しました） | 戻した記録はこの PC にあり、まだ送れていない。つながってから `sync push` |
| phase: `lfs-incomplete`（戻しました） | LFS の書き出しに失敗した。Unity を閉じたまま `sync pull` でそろえてから `sync push` |

## 通しで試した結果（Windows、2026-12-02）

一時フォルダに、2台ぶんのフォルダ（PC-A・PC-B）とローカルの bare（サーバーの代わり）を作って試した。以下、`<試行フォルダ>` はその一時フォルダ。PC 名は `pc-a`・`pc-b` を指定した。ALCOM・VCC のデータ、本物のプロジェクト、Forgejo サーバー、標準の設定の場所には触れていない。git 2.54.0、git-lfs 3.7.1。

### 用意

- 元のプロジェクト：`Assets/note.txt`、`Assets/Textures/pic.png`（LFS。ランダムな 200,000 バイト）、`Assets/Prefabs/cube.prefab`、それぞれの `.meta` とフォルダの `.meta`、`Packages/vpm-manifest.json`、`Library/cache.bin`（追跡しない）。
- PC-A：`sandbox-copy` → `sync init` → `sync push`（最初の記録 `ca6f5e6`）。
- PC-B：bare から `git clone` → `sandbox-mark`。両方の `Library/cache.bin` に、それぞれ別の中身を書いた。

### 手順と結果

1. **PC-A で変更して送る**：`note.txt` を書き換え、`cube.prefab` と `.meta` を削除、`pic.png` を別のランダムな 300,000 バイトに差し替えて `sync push` → `synced`（`20177a5`）。
2. **PC-A で履歴を見る**（`sync history`）：

   ```text
   20177a5  2026-12-02 08:45  pc-a  追加 0 / 変更 2 / 削除 2  [いまの状態]
       削除 Assets/Prefabs/cube.prefab, 変更 Assets/Textures/pic.png, 変更 Assets/note.txt, 削除 Assets/Prefabs/cube.prefab.meta
   ca6f5e6  2026-12-02 08:44  pc-a  追加 14 / 変更 0 / 削除 0
       追加 .gitattributes, 追加 .gitignore, 追加 Assets/Prefabs/cube.prefab, 追加 Assets/Textures/pic.png, 追加 Assets/note.txt, ほか 9 件
   ```

3. **最初の時点との差分**（`sync show ca6f5e6`、`sync restore ca6f5e6`（`--confirm` 無し））：増える 2 件（`cube.prefab` と `.meta`）、変わる 2 件（`pic.png`、`note.txt`）。確認だけでは `HEAD` は `20177a5` のまま。
4. **未保存の変更を残したまま戻す**：PC-A の `note.txt` を書き換え（commit しない）、`sync restore ca6f5e6 --confirm` →
   - まず未保存の変更が記録されて送られた（`8635ce4`、`(+1/-0 files)`）。
   - 続けて戻した記録 `09da67b`（`auto: pc-a … restore ca6f5e6… (+4/-0 files)`）を作って送った。`phase: synced`、ロックは解放済み。
   - PC-A のファイル：`note.txt` は最初の中身、`cube.prefab` は戻った、`pic.png` の SHA-256 は最初のものと一致（`5fd4db13…`）。`Library/cache.bin` は PC-A の中身のまま。
5. **PC-B はいつもの同期で届く**（`sync pull`）：`synced`。`note.txt`・`cube.prefab` は最初の中身、`pic.png` の SHA-256 は最初のものと一致（LFS の実体も届いた）。`Library/cache.bin` は PC-B の中身のまま。PC-B の履歴の先頭は `09da67b  … pc-a … [いまの状態・ca6f5e6 に戻した]`。
6. **PC-B から「戻す前」に戻す**（`sync restore 8635ce4 --confirm`）：`fad41cb`（`auto: pc-b … restore 8635ce4… (+2/-2 files)`）を送って `synced`。PC-B の `note.txt` は手順4の未保存だった中身、`cube.prefab` は無く、`pic.png` は2つ目の中身（`bb1a6962…`）。
7. **PC-A もいつもの同期で届く**（`sync pull`）：`synced`。PC-A の `note.txt` と `pic.png` も手順6と同じ。
8. **一部だけ戻す**（PC-A、`sync restore ca6f5e6 --path Assets/Prefabs/cube.prefab`、確認のあと `--confirm`）：範囲は `.meta` を含めて 2 件。`6857737`（`(+2/-0 files)`）を送って `synced`。`cube.prefab` と `.meta` だけが最初の中身で戻り、`note.txt` は手順6の中身のまま。
9. **サーバーの `main`**：

   ```text
   6857737 auto: pc-a … restore ca6f5e6… (+2/-0 files)
   fad41cb auto: pc-b … restore 8635ce4… (+2/-2 files)
   09da67b auto: pc-a … restore ca6f5e6… (+4/-0 files)
   8635ce4 auto: pc-a … (+1/-0 files)
   20177a5 auto: pc-a … (+2/-2 files)
   ca6f5e6 auto: pc-a … (+14/-0 files)
   ```

   どの時点（`ca6f5e6`・`20177a5`・`8635ce4`・`09da67b`）も `main` の祖先に残っている（`merge-base --is-ancestor` で確認）。サーバーの ref は `refs/heads/main` だけ（ロックは残っていない）。

### 試行で見つけて直したこと

最初の試行では、手順8（一部だけ戻す）が `Unable to create '…/pc-a/pc-a\.git\vcc-git-sync\restore.index.lock'` で失敗した。CLI に `--repo pc-a` と相対パスを渡すと、一時 index のパスも相対になり、Git がプロジェクトのフォルダで動くため二重に解釈されていた。失敗は commit を作る前なので、作業フォルダと `main` は変わっていなかった。一時 index を絶対パスにして直した（同じ書き方の、競合のファイルごとの採用（§6.5 ④）の一時 index も直した）。上の結果は、直したあとに試行フォルダを作り直して最初から通したもの。

### 自動テスト

`crates/core/tests/m5_restore.rs`（12件、一時フォルダとローカルの bare）。上の流れに加えて、Unity が開いているとき、ほかの PC のロック、オフライン、LFS の実体が取れないとき、送る途中の失敗、追跡していないファイルの上書き、`.meta` が欠ける戻し方を確かめる。テスト名は §22 の表。2026-12-03 に `restore_expecting` の5件を足した（17件。確かめたあとのほかの PC の送信で断ること、この PC 自身の変更では断らないこと、`HEAD` が動いていれば何もしないこと、一部だけ戻すときも同じこと、`restore` は従来どおりであること）。

## まだ確かめていないこと

- 本物の Unity プロジェクトで戻したあと、Unity で開いて GUID 参照が保たれること（`.meta` を組で戻すので保たれるはず）と、`Library` の再インポートの量。
- 本物の Forgejo サーバー越しの戻し：**2026-12-02 に一部を確かめた**。本物のプロジェクト1つと本物のサーバー（HTTPS、トークンは環境変数）で、Windows で戻してサーバーの `main` と一致し、macOS で戻したものは Windows が `sync pull` で受け取った。戻す前の LFS の確認・取得もサーバー越しに通った（`docs/REAL-PROJECT-RESULTS.md` の「結果」）。ただし足して戻したのはテキスト2ファイル（ファイルと `.meta`）だけで、**LFS の中身が変わる時点への戻し（その時点の実体をサーバーから取ってくること）は、本物では試していない**。
- `Packages/vpm-manifest.json` が変わる時点に戻したときの `vrc-get resolve`（流れは pull と同じものを使っている。試行のプロジェクトには VPM パッケージが無い）。
- macOS での動作：**2026-12-02 に確かめた**（上と同じ本物の確認。macOS で足す前の時点に `sync restore` し、Windows で `sync pull` すると足したファイルが消えた。両方とも `synced`、ロックは残らない）。LFS の中身が変わる戻し方は、macOS でも試していない。
- 大きなプロジェクト（数千ファイル・数 GB の LFS）での所要時間。一部だけ戻すときも、その時点の LFS の実体をすべて取ってくる。
