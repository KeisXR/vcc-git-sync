# Put a backup made by backup.sh back into the Forgejo volume (/data).
# Runs in the `restore` container as root, with Forgejo stopped:
#   docker compose run --rm restore forgejo-<time>.tar [--overwrite]
#
# Refuses to write into a volume that already has data unless --overwrite
# is given; with it, everything in the volume is deleted first.
#
# POSIX sh (BusyBox).
set -eu

file=${1:-}
overwrite=${2:-}

if [ -z "$file" ]; then
  echo "restore: name the backup file. Files in the backup folder:" >&2
  ls -1 /backups 2>/dev/null | grep '\.tar$' >&2 || echo "  (none)" >&2
  exit 2
fi
path=/backups/$(basename "$file")
if [ ! -f "$path" ]; then
  echo "restore: $(basename "$file") is not in the backup folder." >&2
  exit 2
fi
if ! tar -tf "$path" | grep -qx './gitea/forgejo.db.backup'; then
  echo "restore: $(basename "$path") does not look like a backup made by backup.sh." >&2
  exit 2
fi

if [ -n "$(ls -A /data 2>/dev/null)" ]; then
  if [ "$overwrite" != "--overwrite" ]; then
    echo "restore: the volume already has data. Stop Forgejo, then add --overwrite" >&2
    echo "         to delete that data and restore $(basename "$path") in its place." >&2
    exit 3
  fi
  echo "restore: deleting the current contents of the volume."
  find /data -mindepth 1 -maxdepth 1 -exec rm -rf {} +
fi

tar -C /data -xpf "$path"
mv /data/gitea/forgejo.db.backup /data/gitea/forgejo.db
# Forgejo runs as uid 1000 and must be able to write the database.
chown 1000:1000 /data/gitea/forgejo.db
echo "restore: done. Start Forgejo with:  docker compose up -d"
