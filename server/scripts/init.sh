# First-run setup for the Forgejo in compose.yaml. Runs in the `init`
# container as the git user (uid 1000), after Forgejo reports healthy.
#
# - Creates the admin user and an access token for vcc-git-sync with the
#   scopes it needs (write:repository, write:user), and prints them once.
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

if [ -f "$MARK" ]; then
  echo "init: already set up ($(cat "$MARK")). Nothing to do."
  exit 0
fi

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
 App token  : ${token}
              scopes: ${SCOPES}
================================================================

MSG
