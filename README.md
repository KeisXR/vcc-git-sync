# vcc-git-sync

ALCOM（VCC）で管理している VRChat の Unity プロジェクト（アバター・ワールド）を、Git + Git LFS と、自分で立てた Forgejo のサーバーを通して、複数の PC（Windows・macOS）の間で同期するツール。利用者は Git を操作しなくてよい。設計は `docs/DESIGN.md`。

## いまの状態

- **開発中**。中身（`crates/core`）、CLI（`crates/cli`）、常駐のデスクトップアプリ（`apps/desktop`、Tauri）がある。
- 形になったら [VRCLibMan](https://github.com/KeisXR/VRCLibMan) に統合する予定（`docs/VRCLIBMAN-INTEGRATION.md`）。そのため、**このツール単体の配布物（インストーラなど）は作らない**。使うには自分でビルドする。
- 確かめた範囲と、まだ確かめていないことは `docs/HANDOFF.md` と各 `docs/*-RESULTS.md` にある。とくに画面の操作の多くは、本物のプロジェクトではまだ確かめていない。

## できること

- ALCOM の一覧にあるプロジェクトを、その場で同期の対象にする（画面の「この場所で同期を始める」、CLI の `app start --in-place`）。または、コピーを作って取り込む。
- サーバーにあって手元に無いプロジェクトを、別の PC で受け取る（clone、LFS の取得、vrc-get での VPM パッケージの復元まで）。
- 常駐アプリが、保存のあと・Unity を閉じたあとに送り、定期的に取得する。Unity が開いている間は何も書かない。
- 2台が同時に使わないよう、サーバー上のロックで「どの PC が使用中か」を示す。両方で別々に変わったときは自動で混ぜず、両方を残して利用者に選ばせる。
- 過去の状態に戻す（CLI の `sync history` → `show` → `restore`。履歴は書き換えず、戻した結果を新しい記録として送る）。

本物のプロジェクトのフォルダには、利用者が同期を始めたときにだけ、`.git/`・`.gitignore`・`.gitattributes`・`.vcc-git-sync/project.json` を足す。ほかのファイルは消さず、移動せず、中身も変えない。ALCOM のデータ（`vrc-get.db` など）は読むだけ。手順と、やめて元に戻す方法は `docs/REAL-PROJECT-RESULTS.md`。

## ビルド

Rust 1.90 以上（`cargo`）と Node.js（`npm`）が要る。各 PC には Git、git-lfs、vrc-get も要る（`docs/SETUP.md`）。

```sh
npm ci
npm run tauri build                         # デスクトップアプリ
cargo build --release -p vcc-git-sync-cli     # CLI（vcc-git-sync）
```

- **macOS**: `target/release/bundle/macos/vcc-git-sync.app` と `.dmg` ができる（署名はアドホック、macOS 14 以降）。通知は `.app` から起動したときだけ出る。自動起動を使うときは、`.app` を `/Applications` に入れてから、そこから起動してオンにする（`docs/MAC-RESULTS.md`）。
- **Windows**: インストーラは作らない（`bundle.active` は `false`）。`cargo build --release -p vcc-git-sync-desktop` の実行ファイルをそのまま使う。通知の扱いは `docs/WINDOWS-NOTIFICATIONS.md`。

テストは `cargo test --workspace` と `node --test apps/desktop/ui/app.test.cjs`。アイコンは `apps/desktop/icons/source/app-icon.svg` を元に `npx tauri icon` で作る（`icon.ico` と `icon.png` は Windows 向けの別物なので上書きしない）。

## サーバー

同期先の Forgejo は、Docker で `server/` から `docker compose up -d` で立てられる。手順は `server/README.md`。家の LAN や VPN（Tailscale など）の中に置く前提で、`http://` のサーバーにトークンを渡すのは、LAN・VPN の中のアドレスに見えるときだけ（それ以外は明示の許可が要る）。

## 注意

- **購入したアセットを含むプロジェクトは、非公開のサーバー・非公開のリポジトリにだけ置く。** 多くのアセットは再配布が禁止されている。`server/` の構成は、すべてのリポジトリを非公開にする。
- **同期はバックアップの代わりにならない。** 消した・壊したという変更も、ほかの PC に届く。同期を始める前に ALCOM のバックアップ（ZIP）を取り、サーバーのデータも別にバックアップする（`server/README.md`）。
- 開発中のため、大事なプロジェクトで使う前に、試験用のコピーで動きを確かめること。

## ライセンス

MPL-2.0（`LICENSE`）。
