#!/usr/bin/env bash
# Run with bash against a fresh migrated artifact_registry on disposable PostgreSQL.
# Supply libpq PGHOST, PGPORT, PGUSER and authentication via the environment.
set -euo pipefail
cd "$(dirname "$0")"
export PGDATABASE=ak_6430_scratch
createdb -T artifact_registry "$PGDATABASE"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
sql() { psql -X -q -v ON_ERROR_STOP=1 "$@"; }
sql <<'SQL'
INSERT INTO repositories (id, key, name, storage_path, repo_type, format, upstream_url)
VALUES (md5('bench')::uuid, 'bench-6430', 'bench', 'bench', 'remote', 'generic', 'https://example.test');
INSERT INTO repository_usage_ledger(repository_id, hosted_bytes, proxy_bytes, oci_bytes, updated_at)
VALUES (md5('bench')::uuid, 0, 0, 0, now()) ON CONFLICT DO NOTHING;
SQL
cat > "$work/fill" <<'SQL'
WITH item AS (SELECT gen_random_uuid()::text AS path)
INSERT INTO proxy_cache_artifacts (repository_id, path, storage_key, metadata_key, size_bytes, checksum_sha256)
SELECT md5('bench')::uuid, path, 'proxy-cache/' || path, path || '.meta', 4096, repeat('a',64)
FROM item ON CONFLICT (repository_id, path) DO UPDATE SET size_bytes = excluded.size_bytes;
SQL
trial() {
    local label=$1 sync=$2
    PGOPTIONS="-c synchronous_commit=$sync" pgbench -n -c 64 -j 4 -t 16 -l \
        --log-prefix="$work/$label" -f "$work/fill" > "$work/result-$label"
    grep 'transactions actually processed' "$work/result-$label"
    awk '{print $3}' "$work/$label".* | sort -n | awk -v mode="$label" '
        { a[NR]=$1 } END {
            if (NR != 1024) exit 1
            printf "%s count=%d p99_ms=%.3f\n", mode, NR, a[int(NR*0.99+0.999)]/1000
        }'
}
case "${BASELINE_ORDER:-sync-first}" in
    sync-first) trial baseline_sync on; trial baseline_async off ;;
    async-first) trial baseline_async off; trial baseline_sync on ;;
    *) echo "Invalid BASELINE_ORDER" >&2; exit 1 ;;
esac
sql -f prototype.sql
trial delta_sync on
sql <<'SQL'
SELECT check_proxy_usage();
BEGIN;
SELECT fold_proxy_usage();
SELECT check_proxy_usage();
ROLLBACK;
DO $$ BEGIN
    IF (SELECT count(*) FROM proxy_usage_deltas) <> 1024 THEN
        RAISE EXCEPTION 'rollback lost deltas';
    END IF;
END $$;
-- A missing target must abort rather than consume any charge.
BEGIN;
DELETE FROM repository_usage_ledger WHERE repository_id = md5('bench')::uuid;
DO $$ BEGIN
    BEGIN
        PERFORM fold_proxy_usage();
        RAISE EXCEPTION 'expected fold to reject a missing ledger base';
    EXCEPTION WHEN raise_exception THEN
        IF SQLERRM <> 'ledger base missing or out of sync' THEN RAISE; END IF;
    END;
    IF (SELECT count(*) FROM proxy_usage_deltas) <> 1024 THEN
        RAISE EXCEPTION 'failed fold lost deltas';
    END IF;
END $$;
ROLLBACK;
UPDATE proxy_cache_artifacts SET size_bytes = 100;
SELECT check_proxy_usage();
SELECT fold_proxy_usage();
SELECT check_proxy_usage();
DELETE FROM proxy_cache_artifacts;
SELECT check_proxy_usage();
SELECT reconcile_proxy_usage(md5('bench')::uuid);
SELECT check_proxy_usage();
SQL
trial concurrent_sync on &
fills=$!
for i in {1..16}; do
    sql -c 'SELECT fold_proxy_usage()' -c 'SELECT check_proxy_usage()' > /dev/null &
    fold=$!
    sql -c "SELECT reconcile_proxy_usage(md5('bench')::uuid)" -c 'SELECT check_proxy_usage()' > /dev/null
    wait "$fold"
done
wait "$fills"
sql -c 'SELECT check_proxy_usage()' -c 'SELECT fold_proxy_usage()' -c 'SELECT check_proxy_usage()'
echo 'proxy accounting checks passed'
