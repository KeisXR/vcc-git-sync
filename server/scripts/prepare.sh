# Runs as root before Forgejo starts (the `prepare` service).
#
# Forgejo's container leaves SECRET_KEY empty when the browser installer
# is skipped. Give it a random one, kept in the volume (so backups carry
# it) and read through SECRET_KEY_URI. Never replaced once written: the
# key encrypts stored secrets such as two-factor settings.
#
# POSIX sh (BusyBox).
set -eu

dir=/data/gitea
key=$dir/secret_key

mkdir -p "$dir"
if [ ! -s "$key" ]; then
  umask 077
  head -c 48 /dev/urandom | base64 | tr -d '\n' > "$key.tmp"
  mv "$key.tmp" "$key"
  echo "prepare: created a SECRET_KEY for this server."
fi
chown 1000:1000 "$dir" "$key"
chmod 600 "$key"
