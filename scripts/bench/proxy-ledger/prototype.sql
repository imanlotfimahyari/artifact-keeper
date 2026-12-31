-- Experimental only. Run against a fresh disposable migrated database.
-- Do not install on a live instance. Production readers are not switched.
DO $$ BEGIN
    IF current_database() <> 'ak_6430_scratch' OR
       EXISTS (SELECT 1 FROM repositories WHERE key <> 'bench-6430') THEN
        RAISE EXCEPTION 'expected an isolated benchmark database';
    END IF;
END $$;

-- Logged, unlike migration 446's transaction-local staging area. A successful
-- fill may outlive its writer, and an unfolded charge must survive restart.
CREATE TABLE proxy_usage_deltas (
    repository_id uuid NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    bytes bigint NOT NULL CHECK (bytes <> 0)
);
CREATE INDEX ON proxy_usage_deltas (repository_id) INCLUDE (bytes);

CREATE VIEW effective_proxy_usage AS
SELECT r.id AS repository_id,
       (coalesce(l.proxy_bytes, 0) + coalesce(d.pending, 0))::bigint AS proxy_bytes
FROM repositories r
LEFT JOIN repository_usage_ledger l ON l.repository_id = r.id
LEFT JOIN LATERAL (
    SELECT sum(bytes) AS pending FROM proxy_usage_deltas WHERE repository_id = r.id
) d ON true;

CREATE OR REPLACE FUNCTION ak_usage_ledger_proxy_cache() RETURNS trigger AS $$
BEGIN
    IF TG_OP = 'UPDATE' AND NEW.repository_id = OLD.repository_id THEN
        INSERT INTO proxy_usage_deltas
        SELECT NEW.repository_id, coalesce(NEW.size_bytes, 0) - coalesce(OLD.size_bytes, 0)
        WHERE coalesce(NEW.size_bytes, 0) <> coalesce(OLD.size_bytes, 0);
        RETURN NEW;
    END IF;
    IF TG_OP <> 'INSERT' AND coalesce(OLD.size_bytes, 0) <> 0 THEN
        INSERT INTO proxy_usage_deltas SELECT id, -OLD.size_bytes FROM repositories
        WHERE id = OLD.repository_id;
    END IF;
    IF TG_OP <> 'DELETE' AND coalesce(NEW.size_bytes, 0) <> 0 THEN
        INSERT INTO proxy_usage_deltas VALUES (NEW.repository_id, NEW.size_bytes);
    END IF;
    RETURN NULL; -- AFTER trigger
END;
$$ LANGUAGE plpgsql;

-- Fold and recompute share a transaction-scoped lock. Never skip locked
-- delta rows or clamp a partial sum. A missing base, negative result or
-- failed update aborts the transaction, restoring every deleted delta.
CREATE FUNCTION fold_proxy_usage() RETURNS void LANGUAGE plpgsql AS $$
DECLARE item record;
BEGIN
    PERFORM pg_advisory_xact_lock(hashtext('proxy-usage-fold-6430'));
    FOR item IN
        WITH batch AS (DELETE FROM proxy_usage_deltas RETURNING repository_id, bytes)
        SELECT repository_id, sum(bytes)::bigint AS delta FROM batch
        GROUP BY repository_id ORDER BY repository_id
    LOOP
        UPDATE repository_usage_ledger
           SET proxy_bytes = proxy_bytes + item.delta, updated_at = now()
         WHERE repository_id = item.repository_id AND proxy_bytes + item.delta >= 0;
        IF NOT FOUND THEN RAISE EXCEPTION 'ledger base missing or out of sync'; END IF;
    END LOOP;
END $$;

CREATE FUNCTION reconcile_proxy_usage(repo uuid) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_advisory_xact_lock(hashtext('proxy-usage-fold-6430'));
    WITH cleared AS (DELETE FROM proxy_usage_deltas WHERE repository_id = repo)
    INSERT INTO repository_usage_ledger(repository_id, hosted_bytes, proxy_bytes, oci_bytes, updated_at)
    SELECT repo, 0, coalesce(sum(size_bytes), 0), 0, now()
    FROM proxy_cache_artifacts WHERE repository_id = repo
    ON CONFLICT (repository_id) DO UPDATE SET proxy_bytes = excluded.proxy_bytes, updated_at = now();
END $$;

CREATE FUNCTION check_proxy_usage() RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM effective_proxy_usage u WHERE u.proxy_bytes IS DISTINCT FROM
        (SELECT coalesce(sum(size_bytes), 0) FROM proxy_cache_artifacts c
          WHERE c.repository_id = u.repository_id)
    ) THEN RAISE EXCEPTION 'reader and live catalog disagree'; END IF;
END $$;
