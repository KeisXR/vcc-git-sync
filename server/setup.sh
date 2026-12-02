#!/bin/sh
# Sets up the Forgejo in compose.yaml and connects PCs to it with a short
# one-time passphrase (合言葉). Linux and macOS; setup.ps1 is the same for
# Windows. See README.md.
#
#   sh setup.sh                 first run: address, start, then `pair`
#   sh setup.sh pair            one more PC: show address + new passphrase
#   sh setup.sh password        set and show a new web password for the admin
#
# Options: --root-url <url>  --yes  --timeout <seconds>  (also
# VCC_PAIR_TIMEOUT). Run it again any time; it keeps what is there.
#
# How a passphrase works (docs/DESIGN.md §22 「合言葉でつなぐ」): `pair`
# creates the site-admin account vcc-git-sync-pair with a random password
# from Forgejo, sets its password to the passphrase over the API (from
# inside the container, the secret on curl's stdin, never in arguments),
# waits until the admin account has a new token or the time is up, then
# deletes the account, also on Ctrl-C. The app signs in as that account
# with the passphrase once, to create a token for the admin account. The
# admin's own password is never touched.
#
# POSIX sh, no bashisms.
set -eu

PAIR=vcc-git-sync-pair
ALPHABET=ABCDEFGHJKMNPQRSTUVWXYZ23456789
# Git Bash would rewrite /data/... arguments for docker into Windows paths.
MSYS_NO_PATHCONV=1
MSYS2_ARG_CONV_EXCL='*'
export MSYS_NO_PATHCONV MSYS2_ARG_CONV_EXCL

cd "$(dirname "$0")"

say() { printf '%s\n' "$*"; }
die() {
  printf '%s\n' "エラー: $*" >&2
  exit 1
}

usage() {
  cat <<'TXT'
使い方（server フォルダの中で）:
  sh setup.sh              はじめて立てる（アドレスを選び、起動し、1台目をつなぐ）
  sh setup.sh pair         PC をもう1台つなぐ（新しい合言葉を出す）
  sh setup.sh password     管理者のブラウザ用パスワードを新しくして表示する
オプション:
  --root-url <URL>    PC がつなぐアドレス（例: http://192.168.1.20:3000/）。選ぶ画面を出さない
  --yes               確認を出さない（アドレスの候補が1つ目に決まる）
  --timeout <秒>      合言葉の有効時間（既定 600 秒。環境変数 VCC_PAIR_TIMEOUT でも可）
TXT
}

ACTION=setup
ROOT_URL_ARG=
YES=0
TIMEOUT=${VCC_PAIR_TIMEOUT:-600}
while [ $# -gt 0 ]; do
  case "$1" in
    setup | pair | password) ACTION=$1 ;;
    help | -h | --help)
      usage
      exit 0
      ;;
    --root-url)
      [ $# -ge 2 ] || die "--root-url のあとに URL を書いてください"
      ROOT_URL_ARG=$2
      shift
      ;;
    --root-url=*) ROOT_URL_ARG=${1#--root-url=} ;;
    --yes | -y) YES=1 ;;
    --timeout)
      [ $# -ge 2 ] || die "--timeout のあとに秒数を書いてください"
      TIMEOUT=$2
      shift
      ;;
    --timeout=*) TIMEOUT=${1#--timeout=} ;;
    *)
      usage >&2
      die "分からない指定です: $1"
      ;;
  esac
  shift
done
case "$TIMEOUT" in
  '' | *[!0-9]*) die "--timeout は秒数（数字）で書いてください" ;;
esac

# ---------------------------------------------------------------- .env

# The value of KEY in .env (last one wins), without quotes or CR.
env_value() {
  [ -f .env ] || return 0
  sed -n "s/^[[:space:]]*$1[[:space:]]*=[[:space:]]*//p" .env | tr -d '\r' | tail -n 1 |
    sed -e 's/[[:space:]]*$//' -e 's/^"\(.*\)"$/\1/' -e "s/^'\\(.*\\)'\$/\\1/"
}

# Set KEY=VALUE in .env, keeping every other line.
env_set() {
  if [ -f .env ] && grep -q "^[[:space:]]*$1[[:space:]]*=" .env; then
    tmp=.env.setup.$$
    awk -v key="$1" -v value="$2" '
      $0 ~ "^[[:space:]]*" key "[[:space:]]*=" { print key "=" value; next }
      { print }' .env >"$tmp"
    cat "$tmp" >.env
    rm -f "$tmp"
  else
    printf '%s=%s\n' "$1" "$2" >>.env
  fi
}

owner_name() {
  name=$(env_value FORGEJO_ADMIN_USER)
  name=${name:-vcc}
  case "$name" in
    *[!A-Za-z0-9._-]*) die "FORGEJO_ADMIN_USER に使えない文字があります: $name" ;;
  esac
  printf '%s' "$name"
}

root_url_ok() {
  case "$1" in
    *'<'* | *'>'* | *' '*) return 1 ;;
    http://?* | https://?*) return 0 ;;
    *) return 1 ;;
  esac
}

# ---------------------------------------------------------------- docker

compose() { docker compose "$@"; }
fj() {
  docker compose exec -T -u git forgejo forgejo --config /data/gitea/conf/app.ini \
    --work-path /data/gitea "$@"
}

check_docker() {
  command -v docker >/dev/null 2>&1 ||
    die "docker が見つかりません。Docker（Docker Desktop か Docker Engine）を入れてから、もう一度実行してください。"
  docker compose version >/dev/null 2>&1 ||
    die "docker compose が使えません。Docker Compose v2 を入れてください（docker compose version で確かめられます）。"
  docker info >/dev/null 2>&1 ||
    die "Docker が動いていないか、使う権限がありません。Docker を起動するか、sudo を付けて実行してください。"
}

forgejo_running() {
  [ -n "$(compose ps -q --status running forgejo 2>/dev/null)" ]
}

# Wait for `init` (admin user and first token) to finish. `compose wait`
# does it at once; the loop also covers a Compose without `wait`.
wait_init() {
  compose wait init >/dev/null 2>&1 || true
  code=
  i=0
  while [ $i -lt 300 ]; do
    cid=$(compose ps -aq init 2>/dev/null | head -n 1)
    if [ -n "$cid" ] && [ "$(docker inspect -f '{{.State.Status}}' "$cid" 2>/dev/null)" = exited ]; then
      code=$(docker inspect -f '{{.State.ExitCode}}' "$cid")
      break
    fi
    sleep 2
    i=$((i + 1))
  done
  [ "${code:-1}" = 0 ] ||
    die "初期設定（init）が失敗しました。docker compose logs init を見て、README の「困ったとき」を確かめてください。"
}

# ---------------------------------------------------------------- addresses

# LAN IPv4 addresses of this machine, one per line (no loopback,
# link-local, Docker bridges or the Tailscale interface).
lan_addresses() {
  if command -v ip >/dev/null 2>&1; then
    ip -4 -o addr show scope global 2>/dev/null |
      awk '$2 !~ /^(docker|br-|veth|tailscale|virbr|cni|flannel|lo)/ { split($4, a, "/"); print a[1] }'
  elif command -v ifconfig >/dev/null 2>&1; then
    ifconfig 2>/dev/null | awk '$1 == "inet" { sub("addr:", "", $2); print $2 }'
  elif command -v ipconfig.exe >/dev/null 2>&1; then
    ipconfig.exe 2>/dev/null | LC_ALL=C tr -d '\r' |
      LC_ALL=C sed -n 's/.*IPv4[^:]*:[[:space:]]*\([0-9.]*\).*/\1/p'
  fi | grep -Ev '^(127\.|169\.254\.|100\.(6[4-9]|[7-9][0-9]|1[01][0-9]|12[0-7])\.)' |
    awk 'NF && !seen[$0]++'
}

# The Tailscale name and address of this machine, if the CLI is here.
# Read-only calls; no Tailscale setting is changed.
tailscale_addresses() {
  ts=tailscale
  if ! command -v tailscale >/dev/null 2>&1; then
    ts=/Applications/Tailscale.app/Contents/MacOS/Tailscale
    [ -x "$ts" ] || return 0
  fi
  name=$("$ts" status --json 2>/dev/null | tr -d '\r' |
    awk '/"Self"[[:space:]]*:/ { self = 1 } self && /"DNSName"/ { print; exit }' |
    sed -n 's/.*"DNSName"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | sed 's/\.$//')
  [ -n "$name" ] && printf '%s\n' "$name"
  "$ts" ip -4 2>/dev/null | tr -d '\r' | head -n 1
}

# Ask which address the PCs use. Everything shown goes to stderr; the
# chosen URL is the only thing on stdout.
choose_root_url() {
  port=$(env_value FORGEJO_HTTP_PORT)
  port=${port:-3000}
  list=.env.setup.list.$$
  {
    tailscale_addresses | sed "s|^|tailscale |"
    lan_addresses | sed "s|^|lan |"
  } | awk 'NF == 2' >"$list"
  {
    say ""
    say "PC がこのサーバーにつなぐときのアドレスを決めます。すべての PC が同じアドレスを使います。"
    say "外からもつなぐなら Tailscale などの VPN のアドレス、家の中だけなら LAN のアドレスを選んでください。"
  } >&2
  n=0
  while read -r kind host; do
    n=$((n + 1))
    case "$kind" in
      tailscale) label="Tailscale" ;;
      *) label="LAN" ;;
    esac
    say "  $n) http://$host:$port/   ($label)" >&2
  done <"$list"
  [ $n -gt 0 ] || say "  （このマシンのアドレスを見つけられませんでした）" >&2
  if [ "$YES" = 1 ]; then
    if [ $n -eq 0 ]; then
      rm -f "$list"
      die "アドレスの候補がありません。--root-url http://<アドレス>:$port/ で指定してください。"
    fi
    pick=1
  else
    printf '番号を選ぶか、アドレスを入力してください（例: http://nas.local:%s/）: ' "$port" >&2
    read -r pick || pick=
    pick=$(printf '%s' "$pick" | tr -d '\r' | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//')
  fi
  case "$pick" in
    '')
      rm -f "$list"
      die "アドレスが選ばれませんでした。--root-url で指定するか、--yes で1つ目を使ってください。"
      ;;
    *[!0-9]*) chosen=$pick ;;
    *)
      host=$(sed -n "${pick}p" "$list" | awk '{ print $2 }')
      if [ -z "$host" ]; then
        rm -f "$list"
        die "その番号はありません: $pick"
      fi
      chosen="http://$host:$port/"
      ;;
  esac
  rm -f "$list"
  case "$chosen" in
    http://* | https://*) ;;
    *) chosen="http://$chosen" ;;
  esac
  # A bare http host gets the port.
  printf '%s' "$chosen" | sed -E "s|^(http://[^/:]+)(/.*)?\$|\\1:$port\\2|"
}

normalize_root_url() {
  url=$1
  case "$url" in
    */) ;;
    *) url="$url/" ;;
  esac
  printf '%s' "$url"
}

# ---------------------------------------------------------------- API

# One API call from inside the forgejo container, with the user:password
# on curl's stdin (never an argument). Prints the HTTP status only.
api_status() { # method path user:password json
  # `docker compose exec` now and then fails to start; try again.
  try=1
  while :; do
    code=$({
      printf 'url = "http://127.0.0.1:3000/api/v1/%s"\n' "$2"
      printf 'request = "%s"\n' "$1"
      printf 'user = "%s"\n' "$3"
      printf 'header = "Content-Type: application/json"\n'
      printf 'data = "%s"\n' "$(printf '%s' "$4" | sed 's/"/\\"/g')"
    } | compose exec -T forgejo curl -sS -o /dev/null -w '%{http_code}' -K - 2>/dev/null) || true
    case "$code" in
      [1-5][0-9][0-9]) break ;;
    esac
    [ $try -lt 3 ] || break
    try=$((try + 1))
    sleep 1
  done
  printf '%s' "$code"
}

random_text() { # alphabet length
  LC_ALL=C tr -dc "$1" </dev/urandom 2>/dev/null | head -c "$2"
}

PAIR_OPEN=0
pair_close() {
  if [ "$PAIR_OPEN" = 1 ]; then
    PAIR_OPEN=0
    fj admin user delete --username "$PAIR" >/dev/null 2>&1 ||
      say "注意: 一時アカウント $PAIR を消せませんでした。もう一度 sh setup.sh pair を実行すると消えます。" >&2
  fi
  PASSPHRASE=
}

# Create the pairing account and set its password to $1. Its random first
# password comes from Forgejo on stdout and lives only in this function.
pair_account_open() {
  fj admin user delete --username "$PAIR" >/dev/null 2>&1 || true
  out=$(fj admin user create --admin --username "$PAIR" --email "$PAIR@pair.invalid" \
    --random-password --random-password-length 40 --must-change-password=false 2>/dev/null) ||
    die "一時アカウントを作れませんでした。サーバーが動いているか（docker compose ps）確かめてください。"
  first=$(printf '%s\n' "$out" | sed -n "s/^generated random password is '\\(.*\\)'\$/\\1/p")
  out=
  [ -n "$first" ] || die "一時アカウントの準備に失敗しました。"
  PAIR_OPEN=1
  status=$(api_status PATCH "admin/users/$PAIR" "$PAIR:$first" \
    "{\"login_name\":\"$PAIR\",\"source_id\":0,\"password\":\"$1\",\"must_change_password\":false}")
  first=
  [ "$status" = 200 ] || {
    pair_close
    die "一時アカウントに合言葉を設定できませんでした（$status）。"
  }
}

# Highest access token id of the owner (0 when none, empty on error).
last_token_id() {
  compose exec -T -u git forgejo sqlite3 -readonly /data/gitea/forgejo.db \
    "select coalesce(max(id),0) from access_token where uid=(select id from user where lower_name=lower('$1'));" \
    2>/dev/null | tr -d '\r' || true
}

token_name_of() {
  compose exec -T -u git forgejo sqlite3 -readonly /data/gitea/forgejo.db \
    "select name from access_token where id=$1;" 2>/dev/null | tr -d '\r' || true
}

do_pair() {
  forgejo_running || die "サーバーが動いていません。先に sh setup.sh を実行してください。"
  owner=$(owner_name)
  url=$(env_value FORGEJO_ROOT_URL)
  before=$(last_token_id "$owner")
  [ -n "$before" ] || die "サーバーのデータベースを読めませんでした。少し待ってからもう一度実行してください。"
  raw=$(random_text "$ALPHABET" 10)
  [ ${#raw} -eq 10 ] || die "合言葉を作れませんでした（/dev/urandom が読めません）。"
  PASSPHRASE=$raw
  raw=
  trap 'pair_close; exit 130' INT
  trap 'pair_close; exit 143' TERM HUP
  trap 'pair_close' EXIT
  pair_account_open "$PASSPHRASE"
  shown=$(printf '%s' "$PASSPHRASE" | sed 's/^\(.....\)/\1-/')
  minutes=$(((TIMEOUT + 59) / 60))
  say ""
  say "================================================================"
  say " PC をつなぐ準備ができました。つなぐ PC のアプリで:"
  say "   設定 → アクセストークン →「サーバーのアドレスと合言葉で登録」"
  say ""
  say "   サーバーのアドレス : $url"
  say "   合言葉             : $shown"
  if [ "$owner" != vcc ]; then
    say "   ユーザー名         : $owner"
  fi
  say ""
  say " を入れて「合言葉で登録」を押してください。"
  say " 合言葉は1回だけ、$minutes 分のあいだ使えます。使われるか時間が来ると、"
  say " 使えなくなります（Ctrl-C でもすぐ止まります）。"
  say " 別の PC をつなぐときは、もう一度  sh setup.sh pair  を実行します。"
  say "================================================================"
  say ""
  say "待っています…"
  start=$(date +%s)
  result=timeout
  while :; do
    now=$(last_token_id "$owner")
    if [ -n "$now" ] && [ "$now" -gt "$before" ] 2>/dev/null; then
      result=used
      break
    fi
    [ $(($(date +%s) - start)) -lt "$TIMEOUT" ] || break
    sleep 2
  done
  pair_close
  trap - INT TERM HUP EXIT
  if [ "$result" = used ]; then
    name=$(token_name_of "$now")
    say "つながりました（この PC 用のトークン: ${name:-不明}）。合言葉はもう使えません。"
    say "PC をもう1台つなぐときは  sh setup.sh pair  を実行してください。"
  else
    say "時間が来たので合言葉を使えなくしました。つなぐときは  sh setup.sh pair  をもう一度実行してください。"
    return 2
  fi
}

do_password() {
  forgejo_running || die "サーバーが動いていません。先に sh setup.sh を実行してください。"
  owner=$(owner_name)
  new=$(random_text 'ABCDEFGHJKMNPQRSTUVWXYZabcdefghijkmnpqrstuvwxyz23456789' 20)
  [ ${#new} -eq 20 ] || die "パスワードを作れませんでした。"
  trap 'pair_close; exit 130' INT
  trap 'pair_close; exit 143' TERM HUP
  trap 'pair_close' EXIT
  temp=$(random_text "$ALPHABET" 24)
  pair_account_open "$temp"
  status=$(api_status PATCH "admin/users/$owner" "$PAIR:$temp" \
    "{\"login_name\":\"$owner\",\"source_id\":0,\"password\":\"$new\",\"must_change_password\":false}")
  temp=
  pair_close
  trap - INT TERM HUP EXIT
  [ "$status" = 200 ] || die "パスワードを変えられませんでした（$status）。"
  say ""
  say "管理者（$owner）のブラウザ用のパスワードを新しくしました。いま表示するだけで、どこにも保存しません:"
  say ""
  say "   $new"
  say ""
  say "$(env_value FORGEJO_ROOT_URL) にブラウザでサインインするときに使います。アプリには要りません。"
}

do_setup() {
  check_docker
  [ -f compose.yaml ] || die "compose.yaml が見つかりません。server フォルダの中の setup.sh を実行してください。"
  if [ ! -f .env ]; then
    if [ -f .env.example ]; then cp .env.example .env; else : >.env; fi
  fi
  current=$(env_value FORGEJO_ROOT_URL)
  if [ -n "$ROOT_URL_ARG" ]; then
    url=$(normalize_root_url "$ROOT_URL_ARG")
  elif root_url_ok "$current"; then
    url=$current
  else
    chosen=$(choose_root_url) || exit 1
    url=$(normalize_root_url "$chosen")
  fi
  root_url_ok "$url" || die "アドレスの形が違います: $url（例: http://192.168.1.20:3000/）"
  if [ "$url" != "$current" ]; then
    if root_url_ok "$current"; then
      say "注意: アドレスを $current から $url に変えます。つないだ PC は登録し直しが要ります。"
    fi
    env_set FORGEJO_ROOT_URL "$url"
  fi
  say "サーバーを起動します（はじめてのときは、ダウンロードに数分かかります）…"
  compose up -d ||
    die "起動できませんでした。上のメッセージと README の「困ったとき」を確かめてください。"
  wait_init
  say "サーバーが動いています: $url"
  do_pair
}

case "$ACTION" in
  setup) do_setup ;;
  pair)
    check_docker
    do_pair
    ;;
  password)
    check_docker
    do_password
    ;;
esac
