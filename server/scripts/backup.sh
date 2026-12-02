# Copy the whole Forgejo volume (/data) to /backups/forgejo-<UTC time>.tar.
# Runs in the `backup` container as root:  docker compose run --rm backup
#
# The database is copied with SQLite's online backup, so that part is
# consistent even while Forgejo runs. Repositories and LFS files are copied
# as they are on disk; stop Forgejo first (README) so that no push lands
# half-way through the copy.
#
# POSIX sh (BusyBox).
set -eu

DB=/data/gitea/forgejo.db
SNAP=/data/gitea/forgejo.db.backup
stamp=$(date -u +%Y%m%d-%H%M%S)
out=/backups/forgejo-$stamp.tar
part=$out.partial

if [ ! -f "$DB" ]; then
  echo "backup: no database in the volume; nothing to back up." >&2
  exit 1
fi

rm -f "$SNAP"
sqlite3 "$DB" ".timeout 10000" ".backup '$SNAP'"
# Same owner as the live database (Forgejo runs as uid 1000).
chown 1000:1000 "$SNAP"

# The live database files are left out; the snapshot goes in instead and
# restore.sh puts it back in place.
tar -C /data -cf "$part" \
  --exclude ./gitea/forgejo.db \
  --exclude ./gitea/forgejo.db-journal \
  --exclude ./gitea/forgejo.db-wal \
  --exclude ./gitea/forgejo.db-shm \
  .
rm -f "$SNAP"
mv "$part" "$out"

size=$(du -h "$out" | cut -f1)
echo "backup: wrote $(basename "$out") ($size) to the backup folder."
