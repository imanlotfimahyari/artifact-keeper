# Refreshing a local Grype database

Refresh is off by default. Offline deployments can continue to use the database
seeded in the scanner image. Scans never download updates.

To opt in, set these variables on the process running Grype (a scan worker
when the queue is enabled, or the in-process scanner otherwise).

```dotenv
GRYPE_DB_BACKGROUND_UPDATE_ENABLED=true
GRYPE_DB_BACKGROUND_UPDATE_INTERVAL_SECS=86400
GRYPE_DB_CACHE_DIR=/var/lib/grype
```

Use one writable local directory per process. The scanner image ships a
read-only seed under `/home/artifact/.cache/grype`. Copy its contents into the
writable cache before starting, with permissions that let the scanner user
replace and remove the copied directories. An empty cache has no database
until the first successful update. Do not mount over the seed or share the
cache with other writers. The plain image has no Grype binary.

The first check starts 5–60 seconds after startup. Each cycle downloads a
fresh database into a temporary directory in the cache. Allow disk space
for the active database, the download and its unpacked copy. The update
inherits Grype's mirror, proxy and CA configuration. Downloads time out
after ten minutes and status checks after 30 seconds. On failure the worker
retries twice, after 30 and 60 seconds, then waits the configured interval.
The interval defaults to one day. Zero or invalid values disable refresh.

The worker validates the staged v6 database and skips equal or older builds.
Running scans and status probes finish before the directory switch. A failed
install restores the old directory. If the process stops between renames or
rollback fails, stop the worker and inspect `.ak-grype-previous` under the
cache root. If `6` is absent, rename the backup to `6` and verify it with
`grype db status` before restarting. If both exist, verify the live build
before removing the backup.

Activation invalidates local build and freshness probes. Other API pods
learn the worker version on the next heartbeat. A new database date changes
the scanner version and may cause cached proxy results to be scanned again.
Plan for the extra CPU and pull latency when choosing an interval.
