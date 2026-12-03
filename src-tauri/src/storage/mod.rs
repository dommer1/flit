pub mod accounts;
pub mod aliases;
pub mod contacts;
pub mod invites;
pub mod mailboxes;
pub mod messages;
pub mod scheduled;
pub mod search;
pub mod settings;
pub mod signatures;
pub mod summaries;

use std::path::Path;
use std::time::Duration;

use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous,
};

use crate::error::AppError;

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!();

/// Serializes the app's bulk write transactions.
///
/// why this exists: SQLite has exactly one writer. Without it, several
/// accounts syncing at once each open a write transaction and then sit
/// blocked on that single writer — while still holding a connection from the
/// pool. Enough of those and the pool is empty, so every read the UI needs
/// waits out its acquire timeout and then fails. Measured on 2026-08-16: a
/// run ended with twenty queries timing out at exactly 30s and the poller,
/// the IDLE supervisor and the send-later sweep all reporting "pool timed
/// out while waiting for an open connection".
///
/// Holding this costs no throughput — SQLite would serialize these writes
/// anyway. The difference is that the waiting now happens here, holding
/// nothing, instead of inside the pool holding a connection.
///
/// why a static rather than a field on the pool wrapper: every storage
/// function takes `&SqlitePool`, and threading a second argument through all
/// of them to express "there is one database" would be a lot of noise for no
/// added truth.
pub static WRITE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Open the app database (creating the file if missing) and bring the schema
/// up to date.
pub async fn init(db_path: &Path) -> Result<SqlitePool, AppError> {
    // why timed: this whole function sits between app launch and the first
    // painted pixel (lib.rs block_on's it), so it is the cold-start budget.
    let _t = crate::timing::start("storage::init");
    // why: filename() instead of a "sqlite://…" URL — the macOS app data dir
    // contains a space ("Application Support") and a plain path sidesteps URL
    // parsing entirely.
    let options = SqliteConnectOptions::new()
        .filename(db_path)
        .create_if_missing(true)
        // why: WAL lets readers proceed alongside a writer; sqlx keeps
        // SQLite's default journal mode (DELETE) unless set explicitly.
        .journal_mode(SqliteJournalMode::Wal)
        // why NORMAL: under WAL, SQLite's default (FULL) syncs the log to
        // disk on every commit; NORMAL syncs at checkpoints. The file can't
        // be corrupted either way, and an app crash loses nothing. Only a
        // power cut or OS crash can drop the last moments of commits — mail
        // comes back with the next sync, a setting saved in that second
        // would need saving again. Measured here: 1,000 small commits,
        // 47 ms -> 11 ms. SQLite's docs recommend NORMAL for WAL.
        .synchronous(SqliteSynchronous::Normal)
        // why: SQLite ships with foreign keys OFF per connection — without
        // this, deleting an account would strand its cached messages.
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(5));

    // why more than a handful: writes are serialized by WRITE_LOCK, so these
    // connections are almost all readers — the list query, the folder counts,
    // the thread view and the poller can now all be in flight at once without
    // queueing behind each other.
    //
    // why an explicit acquire_timeout: sqlx defaults to 30 seconds, and that
    // default is what a starved pool actually looked like — half a minute of
    // a frozen window and then a query that failed anyway. Failing in two
    // seconds is not a fix for contention, but it turns an unexplained freeze
    // into an error we can see and act on.
    let pool = SqlitePoolOptions::new()
        .max_connections(16)
        .acquire_timeout(Duration::from_secs(2))
        .connect_with(options)
        .await?;

    {
        let _t = crate::timing::start("storage::init/migrate");
        MIGRATOR.run(&pool).await?;
    }

    Ok(pool)
}

/// The round of one-off data repairs this build knows about. Bump it when a
/// new repair is added below.
pub const MAINTENANCE_REV: i64 = 1;

/// One-off repairs of already-cached data, run at most once per revision.
///
/// why not in `init`: every one of these scans the whole message table, and
/// `init` is block_on'd before the window exists. Measured on a real mailbox:
/// 1.6 s of a 1.7 s cold start, on every single launch.
///
/// why a stored revision and not the LIKE filters: those filters were meant
/// to double as the idempotency guard, but a snippet that legitimately
/// contains "http" mid-text matches forever — so 699 rows were rewritten at
/// every launch, each rewrite reindexing that message's body for search.
pub async fn run_maintenance(pool: &SqlitePool) -> Result<(), AppError> {
    let _t = crate::timing::start("storage::run_maintenance");
    if settings::maintenance_rev(pool).await? >= MAINTENANCE_REV {
        return Ok(());
    }

    // why: data fix, not a schema change — migrations are pure SQL but the
    // snippet rules live in Rust, so a one-time backfill corrects previews
    // cached by older builds (idempotent; see backfill_url_snippets).
    let fixed = messages::backfill_url_snippets(pool).await?;
    if fixed > 0 {
        eprintln!("backfilled {fixed} message snippet(s) to strip leading URLs");
    }

    // why: same idea for snippets polluted by quoted reply history — the
    // quote splitter now stops before it, so cached previews catch up once.
    let fixed = messages::backfill_quoted_snippets(pool).await?;
    if fixed > 0 {
        eprintln!("backfilled {fixed} message snippet(s) to stop before quoted history");
    }

    // why: same idea for snippets carrying literal "&zwnj;" entity padding —
    // the parser now strips it, so cached previews catch up once.
    let fixed = messages::backfill_entity_snippets(pool).await?;
    if fixed > 0 {
        eprintln!("backfilled {fixed} message snippet(s) to drop entity padding");
    }

    // why: rows cached before the has_attachments column existed know their
    // attachments only through the metadata table — adopt that once
    // (idempotent; new rows are kept in sync by upsert/set_body).
    {
        let _t = crate::timing::start("storage::maintenance/adopt_attachment_flags");
        sqlx::query(
            "UPDATE messages SET has_attachments = 1
             WHERE has_attachments = 0
               AND id IN (SELECT DISTINCT message_id FROM message_attachments)",
        )
        .execute(pool)
        .await?;
    }

    // why: sync only harvests headers it newly fetches — messages cached
    // before the contacts table existed seed it here, once (no-op after).
    let seeded = contacts::backfill(pool).await?;
    if seeded > 0 {
        eprintln!("seeded contacts from {seeded} cached message(s)");
    }

    settings::set_maintenance_rev(pool, MAINTENANCE_REV).await?;
    Ok(())
}

/// In-memory database with migrations applied, for tests.
#[cfg(test)]
pub(crate) async fn test_pool() -> SqlitePool {
    use std::str::FromStr;

    // why: every connection to :memory: opens its OWN empty database, so the
    // pool is capped at one connection to keep all queries on the same DB.
    let options = SqliteConnectOptions::from_str("sqlite::memory:")
        .unwrap()
        .foreign_keys(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    MIGRATOR.run(&pool).await.unwrap();
    pool
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn maintenance_repairs_once_and_then_leaves_the_data_alone() {
        let pool = test_pool().await;
        let account = crate::storage::accounts::insert(&pool, &sample_account())
            .await
            .unwrap();
        // How an older build cached it: the snippet still leads with the URL
        // the current rules strip.
        let seed = |uid: i64| {
            sqlx::query(
                "INSERT INTO messages (account_id, uid, uid_validity, date, body_text, snippet)
                 VALUES (?, ?, 1, '2026-08-16T10:00:00Z', ?, ?)",
            )
            .bind(account.id)
            .bind(uid)
            .bind("https://example.com/x Assigned you to a task")
            .bind("https://example.com/x Assigned you to a task")
            .execute(&pool)
        };
        seed(1).await.unwrap();

        run_maintenance(&pool).await.unwrap();

        let snippet = |pool: SqlitePool| async move {
            sqlx::query_scalar::<_, String>("SELECT snippet FROM messages WHERE uid = 1")
                .fetch_one(&pool)
                .await
                .unwrap()
        };
        assert_eq!(snippet(pool.clone()).await, "Assigned you to a task");

        // why put it back and run again: the LIKE filters used to be the only
        // guard, so a snippet that still matched them was rewritten on every
        // single launch — 699 rows a launch on a real mailbox, each one
        // reindexing a message body for search. The stored revision is what
        // makes the second run free.
        sqlx::query("UPDATE messages SET snippet = ? WHERE uid = 1")
            .bind("https://example.com/x Assigned you to a task")
            .execute(&pool)
            .await
            .unwrap();

        run_maintenance(&pool).await.unwrap();

        assert_eq!(
            snippet(pool.clone()).await,
            "https://example.com/x Assigned you to a task",
            "a database already at this revision must not be scanned again"
        );
    }

    #[tokio::test]
    async fn the_app_database_syncs_to_disk_at_checkpoints_not_every_commit() {
        let dir = std::env::temp_dir().join(format!("flit-init-{}", std::process::id()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let pool = init(&dir.join("flit.db")).await.unwrap();

        let journal: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&pool)
            .await
            .unwrap();
        let synchronous: i64 = sqlx::query_scalar("PRAGMA synchronous")
            .fetch_one(&pool)
            .await
            .unwrap();
        pool.close().await;
        tokio::fs::remove_dir_all(&dir).await.unwrap();

        assert_eq!(journal, "wal");
        // 1 = NORMAL. SQLite's default, FULL (2), syncs on every commit.
        assert_eq!(synchronous, 1);
    }

    #[tokio::test]
    async fn migrations_create_accounts_table() {
        let pool = test_pool().await;

        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'accounts'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();

        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn migrations_create_messages_table() {
        let pool = test_pool().await;

        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'messages'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();

        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn the_utc_migration_shifts_cached_dates_and_spares_the_rest() {
        let pool = test_pool().await;
        let account = crate::storage::accounts::insert(&pool, &sample_account())
            .await
            .unwrap();
        // How older builds cached them: the sender's own zone, an already
        // normalized row, and one whose Date header was missing.
        for (uid, date) in [
            (1, "2026-07-24T23:03:32-06:00"),
            (2, "2026-07-25T09:02:20Z"),
            (3, ""),
        ] {
            sqlx::query(
                "INSERT INTO messages (account_id, uid, uid_validity, date) VALUES (?, ?, 1, ?)",
            )
            .bind(account.id)
            .bind(uid)
            .bind(date)
            .execute(&pool)
            .await
            .unwrap();
        }

        // The migration already ran on this pool with no rows to fix —
        // running the very same file again proves it is idempotent too.
        sqlx::raw_sql(include_str!(
            "../../migrations/0026_message_dates_to_utc.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();

        let dates: Vec<String> = sqlx::query_scalar("SELECT date FROM messages ORDER BY uid")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(dates, ["2026-07-25T05:03:32Z", "2026-07-25T09:02:20Z", ""]);
    }

    fn sample_account() -> crate::models::NewAccount {
        crate::models::NewAccount {
            name: "Personal".to_string(),
            email: "a@example.com".to_string(),
            imap_host: "imap.example.com".to_string(),
            imap_port: 993,
            smtp_host: "smtp.example.com".to_string(),
            smtp_port: 587,
            username: "a@example.com".to_string(),
        }
    }

    #[tokio::test]
    async fn deleting_an_account_cascades_its_messages() {
        let pool = test_pool().await;
        let account = crate::storage::accounts::insert(&pool, &sample_account())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO messages (account_id, uid, uid_validity, date) VALUES (?, 1, 1, '2026-01-01T00:00:00Z')",
        )
        .bind(account.id)
        .execute(&pool)
        .await
        .unwrap();

        crate::storage::accounts::delete(&pool, account.id)
            .await
            .unwrap();

        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM messages")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    async fn fts_hits(pool: &SqlitePool, needle: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM messages_fts WHERE messages_fts MATCH ?")
            .bind(needle)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn fts_matches_subject_ignoring_diacritics() {
        let pool = test_pool().await;
        let account = crate::storage::accounts::insert(&pool, &sample_account())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO messages (account_id, uid, uid_validity, date, subject, to_addr)
             VALUES (?, 1, 1, '2026-07-01T00:00:00Z', 'Faktúra za jún', 'Ján <jan@example.com>')",
        )
        .bind(account.id)
        .execute(&pool)
        .await
        .unwrap();

        // Slovak reality: people type without diacritics; both must hit.
        assert_eq!(fts_hits(&pool, "faktura").await, 1);
        assert_eq!(fts_hits(&pool, "faktúra").await, 1);
        // The new to_addr column is indexed too.
        assert_eq!(fts_hits(&pool, "to_addr: jan").await, 1);
    }

    #[tokio::test]
    async fn fts_index_follows_body_updates_and_deletes() {
        let pool = test_pool().await;
        let account = crate::storage::accounts::insert(&pool, &sample_account())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO messages (account_id, uid, uid_validity, date, subject)
             VALUES (?, 1, 1, '2026-07-01T00:00:00Z', 'Hello')",
        )
        .bind(account.id)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(fts_hits(&pool, "ponuka").await, 0);

        sqlx::query("UPDATE messages SET body_text = 'cenová ponuka v prílohe'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(fts_hits(&pool, "ponuka").await, 1);

        sqlx::query("DELETE FROM messages")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(fts_hits(&pool, "ponuka").await, 0);
    }

    #[tokio::test]
    async fn changing_a_column_the_index_ignores_leaves_it_alone() {
        // The update trigger used to fire on every column, so marking a mail
        // read deleted and re-tokenized its whole body in the search index —
        // about 10x the work of the flag itself, on every read/unread change
        // made here or synced from the server.
        let pool = test_pool().await;
        let account = crate::storage::accounts::insert(&pool, &sample_account())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO messages (account_id, uid, uid_validity, date, subject, body_text)
             VALUES (?, 1, 1, '2026-07-01T00:00:00Z', 'Hello', 'cenová ponuka')",
        )
        .bind(account.id)
        .execute(&pool)
        .await
        .unwrap();
        let index_rows = || async {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM messages_fts_data")
                .fetch_one(&pool)
                .await
                .unwrap()
        };
        let before = index_rows().await;

        sqlx::query("UPDATE messages SET read = 1, thread_key = 'k', mailbox = 'Archive'")
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(index_rows().await, before);
        assert_eq!(fts_hits(&pool, "ponuka").await, 1);
    }

    #[tokio::test]
    async fn deleting_an_account_keeps_fts_in_sync() {
        let pool = test_pool().await;
        let account = crate::storage::accounts::insert(&pool, &sample_account())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO messages (account_id, uid, uid_validity, date, subject)
             VALUES (?, 1, 1, '2026-07-01T00:00:00Z', 'zmluva o dielo')",
        )
        .bind(account.id)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(fts_hits(&pool, "zmluva").await, 1);

        crate::storage::accounts::delete(&pool, account.id)
            .await
            .unwrap();

        // The cascade delete must not leave stale index entries behind.
        assert_eq!(fts_hits(&pool, "zmluva").await, 0);
    }
}
