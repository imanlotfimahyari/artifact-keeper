//! A single local writer for the scanner image's Grype v6 database.
use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Utc};
use tokio::process::Command;
use tokio::sync::RwLock;
use tokio::time::{sleep, timeout};
use tracing::{info, warn};

use super::{grype_db_env, grype_db_status_path, grype_on_path, GRYPE_DB_STATUS_TIMEOUT};
use crate::services::scanner_service::parse_grype_db_status;

// Shared by the inline and worker scanner instances. Only the short directory
// switch takes the write lock. Readers key both status caches by generation.
pub(super) static LIVE: RwLock<u64> = RwLock::const_new(0);

fn schedule(
    enabled: Option<&str>,
    interval: Option<&str>,
    queue: bool,
    worker: bool,
) -> Result<Option<Duration>> {
    if !crate::config::parse_opt_in_flag(enabled) || (queue && !worker) {
        return Ok(None);
    }
    let secs = interval.unwrap_or("86400").trim().parse::<u64>()?;
    ensure!(secs > 0, "interval must be positive");
    Ok(Some(Duration::from_secs(secs)))
}

/// Called once at startup. No new work, probes or downloads by default.
pub fn spawn_grype_db_refresh(queue: bool, worker: bool) {
    let interval = match schedule(
        std::env::var("GRYPE_DB_BACKGROUND_UPDATE_ENABLED")
            .ok()
            .as_deref(),
        std::env::var("GRYPE_DB_BACKGROUND_UPDATE_INTERVAL_SECS")
            .ok()
            .as_deref(),
        queue,
        worker,
    ) {
        Ok(Some(interval)) => interval,
        Ok(None) => return,
        Err(error) => {
            warn!(%error, "Invalid GRYPE_DB_BACKGROUND_UPDATE_INTERVAL_SECS; refresh disabled");
            return;
        }
    };
    let Some(binary) = grype_on_path() else {
        warn!("Grype DB refresh requested but grype is absent; use the scanner image");
        return;
    };
    let Some((_, root)) = grype_db_env()
        .into_iter()
        .find(|(k, _)| *k == "GRYPE_DB_CACHE_DIR")
    else {
        warn!("Set GRYPE_DB_CACHE_DIR to a private writable cache to enable Grype DB refresh");
        return;
    };

    tokio::spawn(async move {
        sleep(Duration::from_secs(rand::random_range(5..=60))).await;
        loop {
            for attempt in 0..3 {
                match refresh(&binary, Path::new(&root), &LIVE).await {
                    Ok(changed) => {
                        info!(changed, "Grype DB refresh finished");
                        break;
                    }
                    Err(error) => {
                        warn!(attempt = attempt + 1, error = %format!("{error:#}"), "Grype DB refresh failed");
                        if attempt < 2 {
                            sleep(Duration::from_secs(30 << attempt)).await;
                        }
                    }
                }
            }
            sleep(interval).await;
        }
    });
}

async fn run(binary: &Path, root: &Path, args: &[&str], budget: Duration) -> Result<String> {
    // Inherit Grype's mirror, proxy and trust settings. Never emit subprocess
    // output in errors: it can contain authenticated mirror URLs.
    let mut command = Command::new(binary);
    command
        .args(args)
        .envs(grype_db_env())
        .env("GRYPE_DB_CACHE_DIR", root)
        .env("GRYPE_DB_VALIDATE_BY_HASH_ON_START", "true")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let output = timeout(budget, command.output())
        .await
        .context("Grype timed out")??;
    ensure!(
        output.status.success(),
        "Grype exited with {}",
        output.status
    );
    Ok(String::from_utf8(output.stdout)?)
}

async fn build(binary: &Path, root: &Path) -> Result<DateTime<Utc>> {
    let raw = run(
        binary,
        root,
        &["db", "status", "-o", "json"],
        GRYPE_DB_STATUS_TIMEOUT,
    )
    .await?;
    let status: serde_json::Value = serde_json::from_str(&raw)?;
    ensure!(status["valid"] == true, "invalid Grype database");
    let file = root.join("6/vulnerability.db");
    ensure!(
        grype_db_status_path(&raw).as_deref() == Some(file.as_path())
            && fs::symlink_metadata(root.join("6"))?.is_dir()
            && fs::symlink_metadata(file)?.is_file(),
        "expected the local Grype v6 database"
    );
    parse_grype_db_status(&raw)
        .and_then(|db| db.published_at)
        .context("missing Grype database build timestamp")
}

async fn refresh(binary: &Path, root: &Path, live: &RwLock<u64>) -> Result<bool> {
    let root = root
        .canonicalize()
        .context("GRYPE_DB_CACHE_DIR must exist")?;
    let stage = tempfile::Builder::new()
        .prefix(".ak-grype-")
        .tempdir_in(&root)
        .context("GRYPE_DB_CACHE_DIR must be writable")?;
    // The pinned Grype release stores the DB and its metadata under 6/.
    // Switch that directory so the cache root can itself be a volume mount.
    run(
        binary,
        stage.path(),
        &["db", "update"],
        Duration::from_secs(600),
    )
    .await
    .context("staged grype db update failed")?;
    let candidate = build(binary, stage.path())
        .await
        .context("invalid staged DB")?;
    let current = root.join("6");
    {
        let _reader = live.read().await;
        if current.try_exists()?
            && build(binary, &root).await.context("checking current DB")? >= candidate
        {
            return Ok(false);
        }
    }

    // One writer per cache. No await between the two renames, rollback and
    // generation change: cancellation cannot interrupt this critical section.
    let mut generation = live.write().await;
    activate(
        &current,
        &stage.path().join("6"),
        &root.join(".ak-grype-previous"),
    )?;
    *generation += 1;
    drop(generation);
    let previous = root.join(".ak-grype-previous");
    if previous.exists() {
        if let Err(error) = fs::remove_dir_all(previous) {
            warn!(%error, "Could not remove previous Grype DB; inspect the cache before next refresh");
        }
    }
    Ok(true)
}

fn activate(current: &Path, candidate: &Path, previous: &Path) -> Result<()> {
    // Never let TempDir cleanup delete the only good copy after a failed rollback.
    ensure!(
        !previous.try_exists()?,
        "previous Grype DB retained; inspect .ak-grype-previous"
    );
    let replacing = current.try_exists()?;
    if replacing {
        fs::rename(current, previous).context("moving current Grype DB aside")?;
    }
    if let Err(error) = fs::rename(candidate, current) {
        if replacing {
            fs::rename(previous, current)
                .context("rollback failed; restore .ak-grype-previous manually")?;
        }
        return Err(error).context("activating staged Grype DB");
    }
    Ok(())
}

#[cfg(ak_test_shard = "services-1")]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::grype_scanner::GrypeScanner;

    #[test]
    fn disabled_and_api_only_instances_skip_scheduling() {
        for off in [None, Some("false"), Some("invalid")] {
            assert_eq!(schedule(off, Some("bad"), false, true).unwrap(), None);
        }
        assert_eq!(schedule(Some("1"), None, true, false).unwrap(), None);
        assert_eq!(
            schedule(Some("true"), None, true, true).unwrap(),
            Some(Duration::from_secs(86400))
        );
        assert_eq!(
            schedule(Some("1"), Some("3600"), false, false).unwrap(),
            Some(Duration::from_secs(3600))
        );
        assert!(schedule(Some("true"), Some("0"), true, true).is_err());
        assert!(schedule(Some("true"), Some("bad"), true, true).is_err());
    }

    #[test]
    fn failed_install_restores_the_original_directory() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("6");
        let backup = root.path().join("previous");
        fs::create_dir(&db).unwrap();
        fs::write(db.join("vulnerability.db"), "working").unwrap();
        assert!(activate(&db, &root.path().join("missing"), &backup).is_err());
        assert_eq!(fs::read(db.join("vulnerability.db")).unwrap(), b"working");
        assert!(!backup.exists());
        fs::create_dir(&backup).unwrap();
        assert!(activate(&db, &root.path().join("missing"), &backup).is_err());
        assert!(backup.exists());
    }

    #[cfg(unix)]
    fn fixture() -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("grype");
        fs::create_dir(root.path().join("6")).unwrap();
        fs::write(root.path().join("6/vulnerability.db"), "2026-01-02").unwrap();
        fs::write(
            &bin,
            r#"#!/bin/sh
set -eu
test "$GRYPE_DB_AUTO_UPDATE" = false
test "$GRYPE_CHECK_FOR_APP_UPDATE" = false
test "$GRYPE_DB_VALIDATE_BY_HASH_ON_START" = true
root=$(dirname "$0")
file="$GRYPE_DB_CACHE_DIR/6/vulnerability.db"
case "$*" in
  "db update")
    test "$GRYPE_DB_CACHE_DIR" != "$root"
    mkdir "$GRYPE_DB_CACHE_DIR/6"
    cp "$root/next" "$file"
    ;;
  "db status -o json")
    date=$(cat "$file")
    valid=true
    if [ "$date" = bad ]; then valid=false; date=2026-01-04; fi
    printf '{"schemaVersion":"v6.1.10","valid":%s,"path":"%s","built":"%sT00:00:00Z"}' "$valid" "$file" "$date"
    ;;
  *) exit 2 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(bin, fs::Permissions::from_mode(0o700)).unwrap();
        root
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn download_validation_and_stale_candidates_keep_live_db() {
        let tmp = fixture();
        let root = tmp.path();
        let bin = root.join("grype");
        let live = RwLock::new(0);
        // Missing "next" fails the download.
        assert!(refresh(&bin, root, &live).await.is_err());
        fs::write(root.join("next"), "bad").unwrap();
        assert!(refresh(&bin, root, &live).await.is_err());
        for date in ["2026-01-01", "2026-01-02"] {
            fs::write(root.join("next"), date).unwrap();
            assert!(!refresh(&bin, root, &live).await.unwrap());
        }
        assert_eq!(*live.read().await, 0);
        assert_eq!(
            fs::read(root.join("6/vulnerability.db")).unwrap(),
            b"2026-01-02"
        );
        assert_eq!(fs::read_dir(root).unwrap().count(), 3);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn activation_waits_for_readers_and_invalidates_both_probes() {
        let tmp = fixture();
        let root = tmp.path();
        let bin = root.join("grype");
        let live = RwLock::new(0);
        let scanner = GrypeScanner::new(String::new());
        let old = scanner.probes(0);
        old.build
            .set_with_age(Some("old".into()), Duration::ZERO)
            .await;
        *old.last_build.lock().unwrap() = Some("old".into());
        old.status.provenance(async { None }).await;
        fs::write(root.join("next"), "2026-01-03").unwrap();
        let reader = live.read().await;
        let pending = refresh(&bin, root, &live);
        tokio::pin!(pending);
        // Wait until the writer queues behind us. A fair Tokio lock will
        // reject new readers at that point, even though we hold a read lock.
        tokio::select! {
            result = &mut pending => panic!("switched with active reader: {result:?}"),
            _ = timeout(Duration::from_secs(10), async {
                while live.try_read().is_ok() {
                    tokio::task::yield_now().await;
                }
            }) => assert!(live.try_read().is_err()),
        }
        assert_eq!(
            fs::read(root.join("6/vulnerability.db")).unwrap(),
            b"2026-01-02"
        );
        drop(reader);
        assert!(pending.await.unwrap());
        assert_eq!(
            fs::read(root.join("6/vulnerability.db")).unwrap(),
            b"2026-01-03"
        );
        let new = scanner.probes(*live.read().await);
        assert_eq!(new.build.peek().await, None);
        assert_eq!(*new.last_build.lock().unwrap(), None);
        assert!(new.status.entry.lock().await.is_none());
        assert!(!root.join(".ak-grype-previous").exists());
    }
}
