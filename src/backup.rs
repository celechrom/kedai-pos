//! Daily database backups. A consistent copy is written with SQLite's `VACUUM INTO` (safe while the app is
//! running), one file per UTC day, keeping the newest `KEDAI_BACKUP_KEEP` (default 14).
//! Location: `KEDAI_BACKUP_DIR`, or a `backups` folder next to the database file.
//!
//! The database holds every business on this server, so backups are for whoever runs the server; they are
//! never offered for download inside the app.

use std::path::{Path, PathBuf};

use sqlx::SqlitePool;

/// The database file behind a `sqlite://...` URL (None for in-memory databases).
pub fn db_file(url: &str) -> Option<PathBuf> {
    let rest = url.strip_prefix("sqlite://").or_else(|| url.strip_prefix("sqlite:"))?;
    let path = rest.split('?').next().unwrap_or("");
    if path.is_empty() || path.contains(":memory:") {
        return None;
    }
    Some(PathBuf::from(path))
}

pub fn backup_dir(db_url: &str) -> Option<PathBuf> {
    if let Ok(d) = std::env::var("KEDAI_BACKUP_DIR") {
        if !d.trim().is_empty() {
            return Some(PathBuf::from(d));
        }
    }
    let file = db_file(db_url)?;
    let parent = file.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    Some(parent.join("backups"))
}

/// Write today's backup if it doesn't exist yet, then prune old ones. Returns the file written, if any.
pub async fn run_once(db: &SqlitePool, dir: &Path, keep: usize) -> anyhow::Result<Option<PathBuf>> {
    std::fs::create_dir_all(dir)?;
    let day = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let target = dir.join(format!("kedai-{day}.db"));
    let mut written = None;
    if !target.exists() {
        let tmp = dir.join(format!(".kedai-{day}.db.partial"));
        let _ = std::fs::remove_file(&tmp);
        let tmp_s = tmp.to_string_lossy().replace('\'', "''");
        sqlx::query(&format!("VACUUM INTO '{tmp_s}'")).execute(db).await?;
        std::fs::rename(&tmp, &target)?;
        written = Some(target);
    }
    prune(dir, keep)?;
    Ok(written)
}

fn prune(dir: &Path, keep: usize) -> anyhow::Result<()> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("kedai-") && n.ends_with(".db"))
                .unwrap_or(false)
        })
        .collect();
    files.sort(); // names sort by date
    let excess = files.len().saturating_sub(keep.max(1));
    for f in files.into_iter().take(excess) {
        let _ = std::fs::remove_file(f);
    }
    Ok(())
}

/// Start the daily backup loop (first run a minute after start-up).
pub fn start_daily(db: SqlitePool, db_url: &str) {
    let Some(dir) = backup_dir(db_url) else {
        tracing::info!("backups: in-memory database, skipping");
        return;
    };
    let keep = std::env::var("KEDAI_BACKUP_KEEP").ok().and_then(|k| k.parse().ok()).unwrap_or(14);
    tracing::info!("backups: daily to {} (keeping {keep})", dir.display());
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        loop {
            match run_once(&db, &dir, keep).await {
                Ok(Some(f)) => tracing::info!("backup written: {}", f.display()),
                Ok(None) => {}
                Err(e) => tracing::error!("backup failed: {e:#}"),
            }
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await; // checks hourly, writes once a day
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_database_file() {
        assert_eq!(db_file("sqlite:///data/kedai.db"), Some(PathBuf::from("/data/kedai.db")));
        assert_eq!(db_file("sqlite://kedai.db"), Some(PathBuf::from("kedai.db")));
        assert_eq!(db_file("sqlite::memory:"), None);
    }

    #[tokio::test]
    async fn writes_one_backup_per_day_and_prunes() {
        let dir = std::env::temp_dir().join(format!("kedai-backup-test-{}", uuid::Uuid::new_v4().simple()));
        let dbfile = dir.join("src.db");
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::db::connect(&format!("sqlite://{}", dbfile.display())).await.unwrap();
        let out = dir.join("backups");
        // pre-existing old backups get pruned down to `keep`
        std::fs::create_dir_all(&out).unwrap();
        for d in ["2020-01-01", "2020-01-02", "2020-01-03"] {
            std::fs::write(out.join(format!("kedai-{d}.db")), b"old").unwrap();
        }
        let first = run_once(&pool, &out, 2).await.unwrap();
        assert!(first.is_some());
        let second = run_once(&pool, &out, 2).await.unwrap();
        assert!(second.is_none(), "only one backup per day");
        let mut names: Vec<String> = std::fs::read_dir(&out).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        assert_eq!(names.len(), 2);
        assert_eq!(names[0], "kedai-2020-01-03.db");
        // the backup is a real SQLite database with the schema
        let copy = crate::db::connect(&format!("sqlite://{}", out.join(&names[1]).display())).await.unwrap();
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE name = 'receipts'").fetch_one(&copy).await.unwrap();
        assert_eq!(n, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
