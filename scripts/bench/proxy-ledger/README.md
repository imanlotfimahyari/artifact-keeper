# Proxy ledger experiment for #6430

Use a disposable PostgreSQL server with a freshly migrated, idle
`artifact_registry` database and no real data. Set the standard libpq
environment variables and run `bash scripts/bench/proxy-ledger/bench.sh`.
It creates a separate database named `ak_6430_scratch`. Destroy the
disposable server when finished. The experiment intentionally cannot
reuse an existing database.

Each trial uses 64 clients and 16 distinct catalog entries per client.
Timing covers the database transaction, excluding storage and HTTP.
Use repeated runs and rotate trial order before making latency claims.

The prototype expects a seeded base row. Before rollout, switch proxy
capacity, quota, repository/project listings, admin stats and reconciliation
to a consistent snapshot. Integrate with migration 446's transaction-local
hosted and OCI accounting, test repository deletion and missing bases,
bound fold work, and verify mixed-version readers before changing commit
durability. The experiment makes no change to application defaults.
