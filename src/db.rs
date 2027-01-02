use crate::Error;
use rusqlite::Connection;
use tracing::{info, warn};

const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/0001_baseline.sql"),
    include_str!("../migrations/0002_santa_participant_guild_fk.sql"),
    include_str!("../migrations/0003_santa_auto_draw.sql"),
    include_str!("../migrations/0004_santa_budget_rules.sql"),
    include_str!("../migrations/0005_santa_reminders.sql"),
    include_str!("../migrations/0006_santa_role.sql"),
];

pub fn migrate(conn: &mut Connection) -> Result<(), Error> {
    // Read which schema version this database file is at.
    let current: usize = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;

    let num_migrations = MIGRATIONS.len();

    info!(current, latest = num_migrations, "Checking database schema");

    // Check to make sure the current DB version is not newer than the code expects, indicating
    // code rollback or similar.
    if current > num_migrations {
        warn!(
            current,
            latest = num_migrations,
            "Database schema is newer than this build"
        );
        return Ok(());
    }

    // Skip running migrations if the current DB is up to date
    if current == num_migrations {
        info!(
            current,
            latest = num_migrations,
            "Database schema is up to date, skipping migrations"
        );
        return Ok(());
    }

    // Back up the existing file database before applying pending migrations.
    backup_database(conn, current)?;

    // Disable foreign key enforcement to avoid deletion cascades
    conn.pragma_update(None, "foreign_keys", false)?;

    // Apply migrations
    let result = apply_pending(conn, current);

    // Re-enable FK enforcement
    conn.pragma_update(None, "foreign_keys", true)?;

    result
}

fn has_user_tables(conn: &Connection) -> Result<bool, rusqlite::Error> {
    conn.prepare(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' LIMIT 1",
    )?
    .exists([])
}

fn backup_database(conn: &Connection, current: usize) -> Result<(), Error> {
    let Some(db_path) = conn.path().filter(|path| !path.is_empty()) else {
        return Ok(());
    };

    if current == 0 && !has_user_tables(conn)? {
        return Ok(());
    }

    let backup_path = format!("{db_path}.v{current}.bak");

    conn.execute("VACUUM INTO ?1", [&backup_path])
        .map_err(|err| format!("Failed to back up database to {backup_path}: {err}"))?;

    info!(
        path = %backup_path,
        version = current,
        "Backed up database before migration"
    );

    Ok(())
}

fn apply_pending(conn: &mut Connection, current: usize) -> Result<(), Error> {
    let tx = conn.transaction()?;

    for (i, sql) in MIGRATIONS.iter().enumerate().skip(current) {
        let version = i + 1;
        tx.execute_batch(sql)?;
        info!(version, "Running database migration");
    }

    tx.pragma_update(None, "user_version", MIGRATIONS.len())?;
    let broken = tx.prepare("PRAGMA foreign_key_check")?.exists([])?;
    if broken {
        return Err("Migrations left broken foreign keys".into());
    }
    tx.commit()?;

    info!(version = MIGRATIONS.len(), "Database upgraded");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(conn: &Connection) -> usize {
        conn.pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn fresh_database_reaches_latest() {
        let mut conn = Connection::open_in_memory().unwrap();

        migrate(&mut conn).unwrap();

        assert_eq!(version(&conn), MIGRATIONS.len());
    }

    #[test]
    fn migrate_is_idempotent() {
        let mut conn = Connection::open_in_memory().unwrap();

        migrate(&mut conn).unwrap();

        assert!(migrate(&mut conn).is_ok());

        assert_eq!(version(&conn), MIGRATIONS.len());
    }

    #[test]
    fn existing_schema_keeps_data() {
        let mut conn = Connection::open_in_memory().unwrap();

        conn.pragma_update(None, "foreign_keys", false).unwrap();

        // The `INTERER` typo is on purpose (this time ;))
        conn.execute_batch(
            r"
                CREATE TABLE IF NOT EXISTS santa_participants (
                    id              INTEGER PRIMARY KEY AUTOINCREMENT,
                    guild_id        TEXT NOT NULL
                                        REFERENCES santa_guilds(id)
                                        ON DELETE CASCADE,
                    user_id         TEXT NOT NULL,
                    registered_at   INTEGER NOT NULL,
                    steam           TEXT,
                    UNIQUE (guild_id, user_id)
                );

                CREATE TABLE IF NOT EXISTS santa_assignments (
                    participant_id  INTEGER NOT NULL
                                        REFERENCES santa_participants(id)
                                        ON DELETE CASCADE,
                    giftee_id       INTEGER NOT NULL
                                        REFERENCES santa_participants(id)
                                        ON DELETE CASCADE,
                    PRIMARY KEY (participant_id)
                );

                CREATE TABLE IF NOT EXISTS santa_guilds (
                    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
                    guild_id            TEXT NOT NULL UNIQUE,
                    draw_at             INTEGER,
                    gift_at             INTEGER,
                    created_at          INTEGER,
                    drawing_event_id    INTEGER,
                    gifting_event_id    INTERER
                );
            ",
        )
        .unwrap();

        conn.execute("INSERT INTO santa_guilds (guild_id) VALUES (?1)", ["123"])
            .unwrap();

        conn.execute(
            "INSERT INTO santa_participants (guild_id, user_id, registered_at) VALUES (?1, ?2, ?3)",
            ("123", "1", 0),
        )
        .unwrap();
        let p1_id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO santa_participants (guild_id, user_id, registered_at) VALUES (?1, ?2, ?3)",
            ("123", "2", 0),
        )
        .unwrap();
        let p2_id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO santa_assignments (participant_id, giftee_id) VALUES (?1, ?2)",
            [p1_id, p2_id],
        )
        .unwrap();

        assert_eq!(version(&conn), 0);

        migrate(&mut conn).unwrap();

        let guild_id: String = conn
            .query_row("SELECT guild_id FROM santa_guilds", [], |row| row.get(0))
            .unwrap();

        let assignment_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM santa_assignments", [], |row| {
                row.get(0)
            })
            .unwrap();

        assert_eq!(guild_id, "123");
        assert_eq!(assignment_count, 1);
        assert_eq!(version(&conn), MIGRATIONS.len());
    }

    #[test]
    fn foreign_keys_enforced_after_migrate() {
        let mut conn = Connection::open_in_memory().unwrap();

        migrate(&mut conn).unwrap();

        // Test that FK enforcement is on and guild_id points to the santa_guilds table
        let result = conn.execute(
            "INSERT INTO santa_participants (guild_id, user_id, registered_at) VALUES (?1, ?2, ?3)",
            ("999", "42", 0),
        );

        assert!(result.is_err());
    }

    #[test]
    fn participant_insert_succeeds_after_migrate() {
        let mut conn = Connection::open_in_memory().unwrap();

        migrate(&mut conn).unwrap();

        conn.execute("INSERT INTO santa_guilds (guild_id) VALUES (?1)", ["123"])
            .unwrap();

        conn.execute(
            "INSERT INTO santa_participants (guild_id, user_id, registered_at) VALUES (?1, ?2, ?3)",
            ("123", "1", 0),
        )
        .unwrap();
    }

    struct TempDir {
        path: std::path::PathBuf,
    }

    impl TempDir {
        fn new(name: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

            let id = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "protobot-db-test-{name}-{}-{id}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn file(&self, name: &str) -> std::path::PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn migrate_to(conn: &mut Connection, target: usize) {
        conn.pragma_update(None, "foreign_keys", false).unwrap();
        let tx = conn.transaction().unwrap();
        for sql in MIGRATIONS.iter().take(target) {
            tx.execute_batch(sql).unwrap();
        }
        tx.pragma_update(None, "user_version", target).unwrap();
        tx.commit().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
    }

    #[test]
    fn file_migration_creates_readable_backup() {
        let dir = TempDir::new("backup");
        let db_path = dir.file("protobot.sqlite3");
        let old_version = MIGRATIONS.len() - 1;
        let backup_path = dir.file(&format!("protobot.sqlite3.v{old_version}.bak"));

        let mut conn = Connection::open(&db_path).unwrap();
        migrate_to(&mut conn, old_version);
        conn.execute("INSERT INTO santa_guilds (guild_id) VALUES (?1)", ["123"])
            .unwrap();
        conn.execute(
            "INSERT INTO santa_participants (guild_id, user_id, registered_at) VALUES (?1, ?2, ?3)",
            ("123", "42", 100),
        )
        .unwrap();

        migrate(&mut conn).unwrap();

        assert_eq!(version(&conn), MIGRATIONS.len());
        assert!(backup_path.exists());

        let backup_conn = Connection::open(&backup_path).unwrap();
        assert_eq!(version(&backup_conn), old_version);

        let user_id: String = backup_conn
            .query_row(
                "SELECT user_id FROM santa_participants WHERE guild_id = ?1",
                ["123"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(user_id, "42");
    }

    #[test]
    fn up_to_date_file_database_skips_backup() {
        let dir = TempDir::new("up_to_date");
        let db_path = dir.file("protobot.sqlite3");

        let mut conn = Connection::open(&db_path).unwrap();
        migrate(&mut conn).unwrap();
        migrate(&mut conn).unwrap();

        let bak_files: Vec<_> = std::fs::read_dir(&dir.path)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "bak"))
            .collect();
        assert!(bak_files.is_empty());
    }

    #[test]
    fn fresh_file_database_skips_backup() {
        let dir = TempDir::new("fresh");
        let db_path = dir.file("protobot.sqlite3");
        let v0_backup = dir.file("protobot.sqlite3.v0.bak");

        let mut conn = Connection::open(&db_path).unwrap();
        migrate(&mut conn).unwrap();

        assert_eq!(version(&conn), MIGRATIONS.len());
        assert!(!v0_backup.exists());
    }

    #[test]
    fn legacy_unversioned_file_database_creates_v0_backup() {
        let dir = TempDir::new("legacy_v0");
        let db_path = dir.file("protobot.sqlite3");
        let backup_path = dir.file("protobot.sqlite3.v0.bak");

        let mut conn = Connection::open(&db_path).unwrap();
        conn.pragma_update(None, "foreign_keys", false).unwrap();
        conn.execute_batch(
            r"
                CREATE TABLE santa_guilds (
                    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
                    guild_id            TEXT NOT NULL UNIQUE,
                    draw_at             INTEGER,
                    gift_at             INTEGER,
                    created_at          INTEGER,
                    drawing_event_id    INTEGER,
                    gifting_event_id    INTEGER
                );
                CREATE TABLE santa_participants (
                    id              INTEGER PRIMARY KEY AUTOINCREMENT,
                    guild_id        TEXT NOT NULL REFERENCES santa_guilds(id) ON DELETE CASCADE,
                    user_id         TEXT NOT NULL,
                    registered_at   INTEGER NOT NULL,
                    steam           TEXT,
                    UNIQUE (guild_id, user_id)
                );
                CREATE TABLE santa_assignments (
                    participant_id  INTEGER NOT NULL REFERENCES santa_participants(id) ON DELETE CASCADE,
                    giftee_id       INTEGER NOT NULL REFERENCES santa_participants(id) ON DELETE CASCADE,
                    PRIMARY KEY (participant_id)
                );
            ",
        )
        .unwrap();
        conn.execute("INSERT INTO santa_guilds (guild_id) VALUES (?1)", ["777"])
            .unwrap();

        migrate(&mut conn).unwrap();

        assert_eq!(version(&conn), MIGRATIONS.len());
        assert!(backup_path.exists());

        let backup_conn = Connection::open(&backup_path).unwrap();
        assert_eq!(version(&backup_conn), 0);
        let guild_id: String = backup_conn
            .query_row("SELECT guild_id FROM santa_guilds", [], |row| row.get(0))
            .unwrap();
        assert_eq!(guild_id, "777");
    }

    #[test]
    fn backup_failure_aborts_migration() {
        let dir = TempDir::new("backup_failure");
        let db_path = dir.file("protobot.sqlite3");
        let old_version = MIGRATIONS.len() - 1;
        let backup_path = dir.file(&format!("protobot.sqlite3.v{old_version}.bak"));

        let mut conn = Connection::open(&db_path).unwrap();
        migrate_to(&mut conn, old_version);

        // Pre-creating the target path forces VACUUM INTO to fail.
        std::fs::write(&backup_path, b"existing backup").unwrap();

        let err = migrate(&mut conn).unwrap_err();
        assert!(
            err.to_string().contains(&backup_path.display().to_string()),
            "unexpected error: {err}"
        );
        assert_eq!(version(&conn), old_version);
        assert_eq!(std::fs::read(&backup_path).unwrap(), b"existing backup");
    }
}
