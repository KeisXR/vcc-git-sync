# First-run setup for the Forgejo in compose.yaml. Runs in the `init`
# container as the git user (uid 1000), after Forgejo reports healthy.
#
# - Creates the admin user and an access token for vcc-git-sync with the
#   scopes it needs (write:repository, write:user), and prints them once.
#   The token is printed inside a connection string (`vccsync1:` + base64url
#   of {"v":1,"url":...,"user":...,"token":...}), which the app takes in one
#   paste (docs/DESIGN.md "接続の文字列").
# - Writes /data/gitea/.vcc-git-sync-init-done; later runs print a short note and
#   exit 0 without touching anything.
#
# POSIX sh (BusyBox), no bashisms. compose feeds it through `tr -d '\r'`,
# so a checkout with CRLF line endings still works.
set -eu

CONF=/data/gitea/conf/app.ini
MARK=/data/gitea/.vcc-git-sync-init-done
USER_NAME=${FORGEJO_ADMIN_USER:-vcc}
EMAIL=${FORGEJO_ADMIN_EMAIL:-vcc@forgejo.example.test}
TOKEN_NAME=${FORGEJO_TOKEN_NAME:-vcc-git-sync}
SCOPES=write:repository,write:user

fj() { forgejo --config "$CONF" --work-path /data/gitea "$@"; }

# A JSON string body: \ and " escaped. Control characters cannot be in a
# URL, a user name or a token, so they stop the script instead.
json_str() {
  case "$1" in
    *[[:cntrl:]]*)
      echo "init: $2 contains a control character; cannot build the connection string." >&2
      return 1 ;;
  esac
  printf '%s' "$1" | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g'
}

# vccsync1: + base64url without padding of the JSON (one line).
connection_string() {
  url=$(json_str "$1" FORGEJO_ROOT_URL) || return 1
  user=$(json_str "$2" FORGEJO_ADMIN_USER) || return 1
  tok=$(json_str "$3" "the token") || return 1
  printf 'vccsync1:'
  printf '{"v":1,"url":"%s","user":"%s","token":"%s"}' "$url" "$user" "$tok" |
    base64 | tr '+/' '-_' | tr -d '=\n'
}

if [ -f "$MARK" ]; then
  echo "init: already set up ($(cat "$MARK")). Nothing to do."
  exit 0
fi

# Refuse values the connection string cannot carry before anything is made.
json_str "${FORGEJO_ROOT_URL:-}" FORGEJO_ROOT_URL >/dev/null
json_str "$USER_NAME" FORGEJO_ADMIN_USER >/dev/null

if [ ! -f "$CONF" ]; then
  echo "init: $CONF not found; Forgejo has not finished its first start." >&2
  exit 1
fi

if fj admin user list | awk 'NR > 1 { print $2 }' | grep -qx "$USER_NAME"; then
  # A previous run stopped between creating the user and writing the
  # marker. Keep the user and its password; only issue a token.
  password=""
  password_note="(unchanged: the user already existed. README: パスワードを忘れたとき)"
else
  password=${FORGEJO_ADMIN_PASSWORD:-}
  if [ -z "$password" ]; then
    password=$(head -c 48 /dev/urandom | base64 | tr -dc 'A-Za-z0-9' | cut -c1-24)
    password_note="(generated now; not stored anywhere else)"
  else
    password_note="(from FORGEJO_ADMIN_PASSWORD in .env)"
  fi
  fj admin user create --admin --username "$USER_NAME" --email "$EMAIL" \
    --password "$password" --must-change-password=false >/dev/null
fi

# Token names are unique per user; add the time if this one is taken.
token=$(fj admin user generate-access-token --username "$USER_NAME" \
  --token-name "$TOKEN_NAME" --scopes "$SCOPES" --raw 2>/dev/null) ||
token=$(fj admin user generate-access-token --username "$USER_NAME" \
  --token-name "$TOKEN_NAME-$(date -u +%Y%m%d%H%M%S)" --scopes "$SCOPES" --raw)

connection=$(connection_string "${FORGEJO_ROOT_URL}" "$USER_NAME" "$token")

date -u +%Y-%m-%dT%H:%M:%SZ > "$MARK"

shown_password=${password:-********}

cat <<MSG

================================================================
 Forgejo is ready. Copy these now; they are shown only here.
 After copying, run   docker compose rm -f init   to clear this
 log. Later 'up' runs will not create or show them again.

 Server URL : ${FORGEJO_ROOT_URL}
 Admin user : ${USER_NAME}
 Password   : ${shown_password}
              ${password_note}
 Connection : ${connection}
              Paste this one line into the app (接続の文字列).
              It holds the app token (scopes: ${SCOPES}):
              keep it secret like a password.
================================================================

MSG
