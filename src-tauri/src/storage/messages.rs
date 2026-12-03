use sqlx::SqlitePool;

use crate::error::AppError;
use crate::mail::parse::{safe_filename, snippet_of, AttachmentMeta, InlineImage};
use crate::models::{AuthResults, MessageAttachment, MessageHeader};
use crate::timing;

/// The columns every `MessageHeader` query projects from a `messages` row
/// aliased `$t`, in `MessageHeader` field order.
///
/// why a macro and not a `const`: sqlx 0.9 only runs `&'static str` SQL
/// (`SqlSafeStr`), and `concat!` splices a macro's literal into one at
/// compile time — a `const` would need `format!` plus an `AssertSqlSafe`
/// bypass at every call site.
macro_rules! header_columns {
    ($t:literal) => {
        concat!(
            $t,
            ".id, ",
            $t,
            ".account_id, ",
            $t,
            ".mailbox, ",
            $t,
            ".from_addr AS \"from\", ",
            $t,
            ".to_addr AS \"to\", ",
            $t,
            ".cc_addr AS cc, ",
            $t,
            ".reply_to_addr AS reply_to, ",
            $t,
            ".bcc_addr AS bcc, ",
            $t,
            ".subject, ",
            $t,
            ".snippet, ",
            $t,
            ".date, ",
            $t,
            ".read, ",
            $t,
            ".has_attachments, ",
            "COALESCE(",
            $t,
            ".message_id_hdr, '') AS message_id, ",
            $t,
            ".references_hdr AS \"references\""
        )
    };
}
pub(crate) use header_columns;

/// Header data as it arrives from an IMAP fetch, before it has a row id.
#[derive(Debug, Clone, Default)]
pub struct FetchedHeader {
    pub uid: i64,
    pub uid_validity: i64,
    pub from: String,
    pub to: String,
    pub cc: String,
    pub reply_to: String,
    pub bcc: String,
    pub has_attachments: bool,
    pub subject: String,
    pub date: String,
    pub snippet: String,
    pub read: bool,
    /// Message-ID without angle brackets; empty when the sender set none.
    pub message_id: String,
    /// The Message-ID this message replies to; empty for non-replies.
    pub in_reply_to: String,
    /// The References ancestor chain, root first.
    pub references: Vec<String>,
}

impl FetchedHeader {
    /// The identity set threading matches on: ancestors first (References
    /// starts at the root), then the direct parent, then the message itself.
    /// The first element doubles as the key when a new thread starts here.
    fn thread_refs(&self) -> Vec<String> {
        let mut refs: Vec<String> = Vec::new();
        for id in self
            .references
            .iter()
            .chain([&self.in_reply_to, &self.message_id])
        {
            if !id.is_empty() && !refs.contains(id) {
                refs.push(id.clone());
            }
        }
        refs
    }
}

/// Insert or refresh header rows. On conflict only the read flag is updated —
/// header fields don't change server-side, and body columns must survive.
pub async fn upsert_headers(
    pool: &SqlitePool,
    account_id: i64,
    mailbox: &str,
    headers: &[FetchedHeader],
) -> Result<(), AppError> {
    // why one transaction: a backfill batch is hundreds of headers and each
    // header runs several statements (key lookup, insert, contact sightings).
    // Autocommit would WAL-sync every single one; one commit per batch is
    // far cheaper and makes the batch land atomically.
    //
    // why the lock comes first: accounts sync in parallel, so without it two
    // of these transactions block each other on SQLite's single writer while
    // each holds a pooled connection — which is how the pool ran dry and the
    // UI's reads started failing. See storage::WRITE_LOCK.
    let _write = super::WRITE_LOCK.lock().await;
    let mut tx = pool.begin().await?;
    for header in headers {
        let thread_key = assign_thread_key(&mut tx, account_id, header).await?;
        sqlx::query(
            "INSERT INTO messages
               (account_id, mailbox, uid, uid_validity, from_addr, to_addr, cc_addr, reply_to_addr, bcc_addr, subject, date, snippet, read, has_attachments,
                message_id_hdr, in_reply_to_hdr, references_hdr, thread_key)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (account_id, mailbox, uid) DO UPDATE SET read = excluded.read",
        )
        .bind(account_id)
        .bind(mailbox)
        .bind(header.uid)
        .bind(header.uid_validity)
        .bind(&header.from)
        .bind(&header.to)
        .bind(&header.cc)
        .bind(&header.reply_to)
        .bind(&header.bcc)
        .bind(&header.subject)
        .bind(&header.date)
        .bind(&header.snippet)
        .bind(header.read)
        .bind(header.has_attachments)
        .bind(&header.message_id)
        .bind(&header.in_reply_to)
        .bind(header.references.join(" "))
        .bind(&thread_key)
        .execute(&mut *tx)
        .await?;
        // why here: every sync path funnels through this upsert, so one hook
        // keeps the contacts book fed no matter how headers arrive.
        crate::storage::contacts::harvest_on(
            &mut tx,
            &[
                &header.from,
                &header.to,
                &header.cc,
                &header.reply_to,
                &header.bcc,
            ],
            &header.date,
        )
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Pick the thread key for an incoming message: adopt the key of any cached
/// relative (a message it references, or one whose thread key its chain
/// names), else start a new thread at the chain's root. A message bridging
/// several threads — its parents arrived out of order and were keyed apart —
/// merges them all onto one key.
///
/// why indexed-match only: a relative is found via message_id_hdr or
/// thread_key (both indexed). Scanning every row's references_hdr would also
/// catch two replies whose common parent never arrived, but that edge is rare
/// (Gmail misses it too) and not worth a table scan on every insert.
pub(crate) async fn assign_thread_key(
    conn: &mut sqlx::SqliteConnection,
    account_id: i64,
    header: &FetchedHeader,
) -> Result<Option<String>, AppError> {
    let refs = header.thread_refs();
    let Some(root) = refs.first() else {
        return Ok(None);
    };

    // Existing keys in refs order, so adoption prefers the root-most thread.
    let mut keys: Vec<String> = Vec::new();
    for reference in &refs {
        // why UNION instead of one OR: SQLite refuses the two-index OR
        // optimization here and falls back to walking the account's whole
        // (account_id, thread_key) index, touching every row behind it —
        // measured 221 ms per call on an 89k-row cache, and this runs per
        // reference per header. Split into two equality probes, each branch
        // is a covering-index lookup (~40 µs); UNION dedupes like the old
        // DISTINCT did.
        let found: Vec<String> = sqlx::query_scalar(
            "SELECT thread_key FROM messages
             WHERE account_id = ? AND message_id_hdr = ? AND thread_key IS NOT NULL
             UNION
             SELECT thread_key FROM messages
             WHERE account_id = ? AND thread_key = ?",
        )
        .bind(account_id)
        .bind(reference)
        .bind(account_id)
        .bind(reference)
        .fetch_all(&mut *conn)
        .await?;
        for key in found {
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
    }

    let Some(adopted) = keys.first() else {
        return Ok(Some(root.clone()));
    };
    for other in keys.iter().skip(1) {
        sqlx::query("UPDATE messages SET thread_key = ? WHERE account_id = ? AND thread_key = ?")
            .bind(adopted)
            .bind(account_id)
            .bind(other)
            .execute(&mut *conn)
            .await?;
    }
    Ok(Some(adopted.clone()))
}

/// Rows cached before the threading migration, `(row id, uid)` — their
/// header ids were never parsed (message_id_hdr IS NULL; new inserts always
/// store at least ''). Oldest first, so roots get keyed before replies when
/// the backfill walks them.
pub async fn rows_missing_threading(
    pool: &SqlitePool,
    account_id: i64,
    mailbox: &str,
) -> Result<Vec<(i64, i64)>, AppError> {
    Ok(sqlx::query_as(
        "SELECT id, uid FROM messages
         WHERE account_id = ? AND mailbox = ? AND message_id_hdr IS NULL
         ORDER BY date",
    )
    .bind(account_id)
    .bind(mailbox)
    .fetch_all(pool)
    .await?)
}

/// Repair one pre-migration row: store its re-fetched header ids and key it
/// into a thread with the same adoption/merge logic fresh inserts use.
pub async fn backfill_threading(
    pool: &SqlitePool,
    account_id: i64,
    row_id: i64,
    header: &FetchedHeader,
) -> Result<(), AppError> {
    // why acquire: the key lookup runs on a plain connection now that the
    // batch upsert hands it its transaction — this one-row repair path just
    // borrows a connection from the pool instead.
    let mut conn = pool.acquire().await?;
    let thread_key = assign_thread_key(&mut conn, account_id, header).await?;
    sqlx::query(
        "UPDATE messages
         SET message_id_hdr = ?, in_reply_to_hdr = ?, references_hdr = ?, thread_key = ?
         WHERE id = ?",
    )
    .bind(&header.message_id)
    .bind(&header.in_reply_to)
    .bind(header.references.join(" "))
    .bind(&thread_key)
    .bind(row_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Recompute the snippets of every row with a body whose stored snippet
/// matches `filter` (a SQL predicate over `snippet`), using the current
/// `snippet_of` rules. Returns how many rows actually changed.
///
/// why the `snippet <> ?` guard: the LIKE filters below are broad on
/// purpose (legit "&#" prose, fully-quoted bodies, "httpd" in a word), so
/// most matches recompute to the very same string. Skipping those keeps
/// the count honest and, more importantly, leaves the FTS index alone —
/// every UPDATE of a snippet re-triggers it, even to an identical value.
async fn backfill_snippets(pool: &SqlitePool, filter: &'static str) -> Result<u64, AppError> {
    // why AssertSqlSafe: sqlx 0.9 only runs `&'static str` SQL unless told
    // the string was audited. `filter` is `&'static str` too, so it can only
    // be one of the literals written below — never user input.
    let sql = sqlx::AssertSqlSafe(format!(
        "SELECT id, body_text FROM messages WHERE body_text IS NOT NULL AND ({filter})"
    ));
    let stale: Vec<(i64, String)> = sqlx::query_as(sql).fetch_all(pool).await?;

    let mut fixed = 0;
    for (id, body_text) in stale {
        let snippet = snippet_of(&body_text);
        let changed = sqlx::query("UPDATE messages SET snippet = ? WHERE id = ? AND snippet <> ?")
            .bind(&snippet)
            .bind(id)
            .bind(&snippet)
            .execute(pool)
            .await?;
        fixed += changed.rows_affected();
    }
    Ok(fixed)
}

/// Recompute stored snippets that still carry a URL, using the current
/// `snippet_of` rules. Runs once at startup: rows already cached by an older
/// build kept the raw URL the parser now strips, and a re-fetch would never
/// touch them (their body is present). The `LIKE '%http%'` filter is both the
/// work-list and the idempotency guard — a corrected snippet no longer matches,
/// so a second startup finds nothing to do.
pub async fn backfill_url_snippets(pool: &SqlitePool) -> Result<u64, AppError> {
    let _t = timing::start("storage::backfill_url_snippets");
    backfill_snippets(pool, "snippet LIKE '%http%'").await
}

/// Recompute stored snippets that still carry quoted history ("Uhradené.
/// \> On Monday, X wrote: …"), using the current snippet rules. Runs once
/// at startup: the LIKE filter doubles as the work-list — a corrected
/// snippet no longer matches it (fully-quoted bodies re-run, as cheap
/// no-ops).
pub async fn backfill_quoted_snippets(pool: &SqlitePool) -> Result<u64, AppError> {
    let _t = timing::start("storage::backfill_quoted_snippets");
    backfill_snippets(
        pool,
        "snippet LIKE '%> %' OR snippet LIKE '%wrote:%'
         OR snippet LIKE '%napísal%' OR snippet LIKE '%Original Message%'",
    )
    .await
}

/// Recompute stored snippets that still carry literal entity padding
/// ("Bistro.sk &zwnj; &zwnj; …"), using the current snippet rules. Runs
/// once at startup: the LIKE filter doubles as the work-list — a corrected
/// snippet no longer matches it (rows with legit "&#" prose re-run, as
/// cheap no-ops).
pub async fn backfill_entity_snippets(pool: &SqlitePool) -> Result<u64, AppError> {
    let _t = timing::start("storage::backfill_entity_snippets");
    backfill_snippets(
        pool,
        "snippet LIKE '%&zwnj;%' OR snippet LIKE '%&zwj;%'
         OR snippet LIKE '%&shy;%' OR snippet LIKE '%&nbsp;%'
         OR snippet LIKE '%&#%'",
    )
    .await
}

/// Headers of one mailbox for one account — or across all accounts when
/// `account_id` is `None` (the "All Inboxes" view), newest first. `limit`
/// caps the rows (the UI reveals more as the user scrolls); `None` = all.
pub async fn list(
    pool: &SqlitePool,
    account_id: Option<i64>,
    mailbox: &str,
    limit: Option<i64>,
) -> Result<Vec<MessageHeader>, AppError> {
    let _t = timing::start("storage::list");
    // why unwrap_or(-1): SQLite treats a negative LIMIT as "no limit", which
    // keeps the query one static string (sqlx 0.9 rejects runtime-built SQL).
    let limit = limit.unwrap_or(-1);
    let headers = match account_id {
        Some(id) => {
            sqlx::query_as(concat!(
                "SELECT ",
                header_columns!("m"),
                " FROM messages m WHERE m.account_id = ? AND m.mailbox = ? ORDER BY m.date DESC LIMIT ?"
            ))
            .bind(id)
            .bind(mailbox)
            .bind(limit)
            .fetch_all(pool)
            .await?
        }
        None => {
            sqlx::query_as(concat!(
                "SELECT ",
                header_columns!("m"),
                " FROM messages m WHERE m.mailbox = ? ORDER BY m.date DESC LIMIT ?"
            ))
            .bind(mailbox)
            .bind(limit)
            .fetch_all(pool)
            .await?
        }
    };
    Ok(headers)
}

/// One row per conversation for the viewed mailbox, newest first — the
/// newest message in the folder represents its thread. Unlike `list`, the
/// count/unread columns look across the whole account (minus trash, junk
/// and drafts), matching what the conversation view shows on click.
///
/// why the date is the thread's, not the row's: my own reply is filed in
/// Sent, so a folder-scoped date would leave the conversation sitting under
/// yesterday's incoming message right after I answered it. The row keeps the
/// folder's message as its face (sender, subject, snippet) but sorts and
/// dates by the newest message of the whole exchange.
///
/// why 'row:'||id as the fallback key: rows without a Message-ID can never
/// thread, so each groups under a synthetic key only it can match.
/// why COUNT(DISTINCT mkey): servers list one RFC message in several folders
/// (Gmail's All Mail, aliased Sent) — copies share a Message-ID and must
/// count once.
///
/// why the page is built before the stats: an earlier shape grouped every
/// cached message first and joined the folder's rows onto that. On a real
/// mailbox that meant computing stats for 49,487 conversations to show the
/// inbox's 33 — 197 ms, of which 184 ms was that one grouping, on every
/// mailbox switch and every sync event. Narrowing to the folder first and
/// then looking up only those conversations' members returns byte-identical
/// rows in 13 ms. Verified against a copy of a 96,910-message database
/// across the unified inbox, a single account's inbox, Sent and All Mail.
///
/// The stats are still computed for every conversation in the folder, not
/// just the page's worth, because the sort key is the thread's date rather
/// than the row's — so which conversations make the first page is not known
/// until they are. On Gmail's "All Mail" (45,119 conversations) that costs
/// ~0.96 s; bounding it properly would mean storing the thread date.
pub async fn list_threaded(
    pool: &SqlitePool,
    account_id: Option<i64>,
    mailbox: &str,
    limit: Option<i64>,
) -> Result<Vec<MessageHeader>, AppError> {
    let _t = timing::start("storage::list_threaded");
    let rows = sqlx::query_as(
        r#"WITH ranked AS (
             -- why named columns, not m.*: the CTE is sorted and carried
             -- through every step below, and m.* dragged each cached body
             -- along — twice as slow on a 57k-message folder.
             SELECT m.id, m.account_id, m.mailbox, m.from_addr, m.to_addr, m.cc_addr,
                    m.reply_to_addr, m.bcc_addr, m.subject, m.snippet, m.date, m.read,
                    m.has_attachments, m.message_id_hdr, m.references_hdr, m.thread_key,
                    ROW_NUMBER() OVER (
                      PARTITION BY m.account_id, COALESCE(m.thread_key, 'row:' || m.id)
                      ORDER BY m.date DESC, m.id DESC
                    ) AS rn
             FROM messages m
             WHERE m.mailbox = ?2 AND (?1 IS NULL OR m.account_id = ?1)
           ),
           -- One row per conversation, already narrowed to this folder.
           --
           -- why tkey is a column here and not an expression in the join
           -- below: SQLite indexes a materialised CTE on plain columns only,
           -- and an expression left it indexing account_id alone.
           page AS (SELECT *, COALESCE(thread_key, 'row:' || id) AS tkey
                    FROM ranked WHERE rn = 1),
           -- Thread members, gathered per conversation ON THE PAGE rather
           -- than by scanning every cached message. The two branches exist so
           -- the join is a plain equality the (account_id, thread_key) index
           -- can serve — folded into one with OR, SQLite gives up on the
           -- index and drives the join from a full table scan instead.
           visible AS (
             SELECT p.account_id AS account_id, p.thread_key AS tkey,
                    COALESCE(NULLIF(t.message_id_hdr, ''), 'row:' || t.id) AS mkey,
                    t.date, t.read, t.has_attachments,
                    (COALESCE(b.role, '') = 'drafts') AS is_draft
             FROM page p
             CROSS JOIN messages t
               ON t.account_id = p.account_id AND t.thread_key = p.thread_key
             LEFT JOIN mailboxes b ON b.account_id = t.account_id AND b.name = t.mailbox
             WHERE p.thread_key IS NOT NULL
               AND COALESCE(b.role, '') NOT IN ('trash', 'junk')
             UNION ALL
             -- A row without a Message-ID can never thread, so it is its own
             -- conversation and needs no lookup at all.
             SELECT p.account_id, 'row:' || p.id,
                    COALESCE(NULLIF(p.message_id_hdr, ''), 'row:' || p.id),
                    p.date, p.read, p.has_attachments,
                    (COALESCE(b.role, '') = 'drafts')
             FROM page p
             LEFT JOIN mailboxes b ON b.account_id = p.account_id AND b.name = p.mailbox
             WHERE p.thread_key IS NULL
               AND COALESCE(b.role, '') NOT IN ('trash', 'junk')
           ),
           stats AS (
             -- Drafts only feed the has-draft flag: an unsent reply is not
             -- a message of the exchange, so it counts into nothing else.
             SELECT account_id, tkey,
                    COUNT(DISTINCT CASE WHEN NOT is_draft THEN mkey END) AS thread_count,
                    MAX(CASE WHEN read = 0 AND NOT is_draft THEN 1 ELSE 0 END) AS thread_unread,
                    MAX(CASE WHEN is_draft THEN 0 ELSE has_attachments END) AS thread_attachments,
                    MAX(CASE WHEN NOT is_draft THEN date END) AS thread_date,
                    MAX(is_draft) AS thread_has_draft
             FROM visible
             GROUP BY account_id, tkey
           )
           -- Not header_columns!: date and has_attachments come from the
           -- thread stats here, not the row.
           SELECT r.id, r.account_id, r.mailbox, r.from_addr AS "from", r.to_addr AS "to",
                  r.cc_addr AS cc, r.reply_to_addr AS reply_to, r.bcc_addr AS bcc,
                  r.subject, r.snippet,
                  MAX(r.date, COALESCE(s.thread_date, r.date)) AS date,
                  r.read, s.thread_attachments AS has_attachments,
                  COALESCE(r.message_id_hdr, '') AS message_id,
                  r.references_hdr AS "references",
                  s.thread_count, s.thread_unread, s.thread_has_draft
           -- why CROSS JOIN: in SQLite this is not a cartesian product, it
           -- is the one way to pin join order. Left to choose, the planner
           -- drove from stats and indexed the page by account_id alone —
           -- every row of one side scanning all of the other. On Gmail's
           -- "All Mail" (45,119 conversations, all one account) that is
           -- 45,119 squared, and the folder took 80 seconds to open. Driving
           -- from the page instead lets stats be indexed on both columns:
           -- same rows, 0.96 s.
           FROM page r
           CROSS JOIN stats s ON s.account_id = r.account_id AND s.tkey = r.tkey
           ORDER BY date DESC, r.id DESC LIMIT ?3"#,
    )
    .bind(account_id)
    .bind(mailbox)
    .bind(limit.unwrap_or(-1))
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// The whole conversation of one message, oldest first, across the folders
/// the thread view shows (everything but trash/junk; an unsent reply in
/// Drafts rides along flagged `is_draft`, so the view can badge it). The
/// anchor itself is always included — even keyless or sitting in Trash —
/// so the viewer never comes up empty for the message the user clicked.
///
/// why the copy_rank window: one RFC message can be cached from several
/// folders (Gmail's All Mail lists everything again, some servers alias
/// Sent under two names) — the conversation shows it once, preferring the
/// copy outside the all/archive containers.
pub async fn thread_of(pool: &SqlitePool, message_id: i64) -> Result<Vec<MessageHeader>, AppError> {
    let _t = timing::start("storage::thread_of");
    let rows = sqlx::query_as(THREAD_OF_SQL)
        .bind(message_id)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

const THREAD_OF_SQL: &str = concat!(
    r#"SELECT id, account_id, mailbox, "from", "to", cc, reply_to, bcc, subject, snippet,
                  date, read, has_attachments, message_id, "references", is_draft
           FROM (
             SELECT "#,
    header_columns!("m"),
    r#",
                    (COALESCE(b.role, '') = 'drafts') AS is_draft,
                    ROW_NUMBER() OVER (
                      PARTITION BY COALESCE(NULLIF(m.message_id_hdr, ''), 'row:' || m.id)
                      ORDER BY (COALESCE(b.role, '') IN ('all', 'archive')), m.id
                    ) AS copy_rank
             -- why the ids subquery: with the anchor and its thread
             -- OR-ed together in one WHERE, SQLite could use only the
             -- account_id half of idx_messages_thread and walked the whole
             -- account (72 ms on a 99k-message DB). Listing the candidate
             -- ids first — the anchor, UNION its thread's members — gives
             -- each half its own index lookup (under 1 ms); the WHERE
             -- below still decides, exactly as before.
             FROM (SELECT ?1 AS id
                   UNION
                   SELECT t.id FROM messages anchor
                   JOIN messages t
                     ON t.account_id = anchor.account_id AND t.thread_key = anchor.thread_key
                   WHERE anchor.id = ?1) ids
             JOIN messages m ON m.id = ids.id
             JOIN messages a ON a.id = ?1 AND m.account_id = a.account_id
             LEFT JOIN mailboxes b ON b.account_id = m.account_id AND b.name = m.mailbox
             WHERE m.id = a.id
                OR (a.thread_key IS NOT NULL AND m.thread_key = a.thread_key
                    AND COALESCE(b.role, '') NOT IN ('trash', 'junk'))
           )
           WHERE copy_rank = 1
           ORDER BY date ASC, id ASC"#
);

/// `(row id, uid)` of every thread member sharing the anchor's folder,
/// anchor included — the unit a thread-row action (archive/trash/move)
/// operates on. Keyless anchors act alone.
pub async fn thread_rows_in_mailbox(
    pool: &SqlitePool,
    message_id: i64,
) -> Result<Vec<(i64, i64)>, AppError> {
    Ok(sqlx::query_as(
        "SELECT m.id, m.uid FROM messages m
         JOIN messages a ON a.id = ?
         WHERE m.account_id = a.account_id AND m.mailbox = a.mailbox
           AND (m.id = a.id OR (a.thread_key IS NOT NULL AND m.thread_key = a.thread_key))
         ORDER BY m.uid",
    )
    .bind(message_id)
    .fetch_all(pool)
    .await?)
}

/// Highest cached UID for incremental sync; `None` when nothing is cached.
///
/// why uid > 0 (here and in uid_set/uid_flags/stored_uid_validity): a draft
/// saved locally-first sits in the cache as a provisional row with a
/// NEGATIVE uid until its background push lands. Sync bookkeeping must only
/// ever see real server rows — a negative uid would break incremental
/// ranges and backfill paging, reconcile would delete the row as "gone from
/// the server", and its placeholder validity would fake a UIDVALIDITY
/// change and wipe the folder's cache.
pub async fn max_uid(
    pool: &SqlitePool,
    account_id: i64,
    mailbox: &str,
) -> Result<Option<i64>, AppError> {
    let uid = sqlx::query_scalar(
        "SELECT MAX(uid) FROM messages WHERE account_id = ? AND mailbox = ? AND uid > 0",
    )
    .bind(account_id)
    .bind(mailbox)
    .fetch_one(pool)
    .await?;
    Ok(uid)
}

/// Unread messages in every account's inbox — the number on the Dock icon.
pub async fn unread_inbox_count(pool: &SqlitePool) -> Result<i64, AppError> {
    let count =
        sqlx::query_scalar("SELECT count(*) FROM messages WHERE mailbox = 'INBOX' AND read = 0")
            .fetch_one(pool)
            .await?;
    Ok(count)
}

/// Counts for one list view; `account_id: None` spans all accounts (the
/// unified inbox). `threaded` must match how the view lists rows so
/// `list_rows` agrees with what an unlimited `list`/`list_threaded` returns.
///
/// Header totals (`list_rows`, `unread`) are scoped to the viewed folder;
/// the progress pair (`cached`, `server_total`) spans every folder of the
/// account (or of all accounts) — the user asked to see the backfill from
/// any view, not just the folder it happens to be working on.
pub async fn view_status(
    pool: &SqlitePool,
    account_id: Option<i64>,
    mailbox: &str,
    threaded: bool,
) -> Result<crate::models::ViewStatus, AppError> {
    let _t = timing::start("storage::view_status");
    let (view_count, unread): (i64, i64) = sqlx::query_as(
        "SELECT count(*), COALESCE(SUM(read = 0), 0) FROM messages
         WHERE mailbox = ?2 AND (?1 IS NULL OR account_id = ?1)",
    )
    .bind(account_id)
    .bind(mailbox)
    .fetch_one(pool)
    .await?;
    let list_rows = if threaded {
        // Mirrors list_threaded's grouping: one row per (account, thread),
        // keyless messages standing alone under a synthetic per-row key.
        sqlx::query_scalar(
            "SELECT count(DISTINCT account_id || '/' || COALESCE(thread_key, 'row:' || id))
             FROM messages WHERE mailbox = ?2 AND (?1 IS NULL OR account_id = ?1)",
        )
        .bind(account_id)
        .bind(mailbox)
        .fetch_one(pool)
        .await?
    } else {
        view_count
    };
    let cached: i64 =
        sqlx::query_scalar("SELECT count(*) FROM messages WHERE ?1 IS NULL OR account_id = ?1")
            .bind(account_id)
            .fetch_one(pool)
            .await?;
    // SUM of NULLs is NULL — folders never synced report no total rather
    // than a misleading zero.
    let server_total: Option<i64> = sqlx::query_scalar(
        "SELECT SUM(server_exists) FROM mailboxes WHERE ?1 IS NULL OR account_id = ?1",
    )
    .bind(account_id)
    .fetch_one(pool)
    .await?;
    Ok(crate::models::ViewStatus {
        list_rows,
        unread,
        cached,
        server_total,
    })
}

/// Every cached UID of the folder — what the header backfill diffs the
/// server's list against. Provisional local rows (uid < 0) are invisible
/// here — they exist only locally, so no server list can contain them.
pub async fn uid_set(
    pool: &SqlitePool,
    account_id: i64,
    mailbox: &str,
) -> Result<std::collections::HashSet<i64>, AppError> {
    let uids: Vec<i64> = sqlx::query_scalar(
        "SELECT uid FROM messages WHERE account_id = ? AND mailbox = ? AND uid > 0",
    )
    .bind(account_id)
    .bind(mailbox)
    .fetch_all(pool)
    .await?;
    Ok(uids.into_iter().collect())
}

/// UIDVALIDITY the cache was built against; `None` when nothing is cached.
/// Provisional local rows (uid < 0) are invisible here — see max_uid.
pub async fn stored_uid_validity(
    pool: &SqlitePool,
    account_id: i64,
    mailbox: &str,
) -> Result<Option<i64>, AppError> {
    let validity = sqlx::query_scalar(
        "SELECT uid_validity FROM messages
         WHERE account_id = ? AND mailbox = ? AND uid > 0 LIMIT 1",
    )
    .bind(account_id)
    .bind(mailbox)
    .fetch_optional(pool)
    .await?;
    Ok(validity)
}

/// What a body request needs from the cache: the stored bodies plus the
/// coordinates (account, mailbox, uid) for a lazy server fetch on miss.
#[derive(Debug, sqlx::FromRow)]
pub struct BodyRow {
    pub account_id: i64,
    pub mailbox: String,
    pub uid: i64,
    pub body_text: Option<String>,
    pub body_html: Option<String>,
    /// False for bodies cached before attachment metadata existed — the
    /// next open refetches once to harvest it.
    pub attachments_scanned: bool,
    /// Cached AuthResults as JSON; None = unknown (no header, or the body
    /// was cached before verdicts were harvested).
    pub auth_results: Option<String>,
    /// The stored From line ("Name <addr>"), for the sender check.
    pub from_addr: String,
    /// Retention removed the HTML (see drop_stale_html): the text is still
    /// here, and an open should fetch the HTML again.
    pub html_dropped: bool,
}

pub async fn get_body(pool: &SqlitePool, message_id: i64) -> Result<BodyRow, AppError> {
    let row = sqlx::query_as(
        "SELECT account_id, mailbox, uid, body_text, body_html, attachments_scanned, auth_results,
                from_addr, html_dropped
         FROM messages WHERE id = ?",
    )
    .bind(message_id)
    .fetch_one(pool)
    .await?;
    Ok(row)
}

/// Store a freshly fetched body; the snippet becomes real now that text exists.
///
/// why text coalesces to "": NULL in both body columns means "never fetched"
/// (see uids_missing_body). A message whose download parsed to nothing —
/// attachment-only mail, unparsable MIME — must still count as cached, or
/// the prefetcher would re-download it on every sync forever.
// why allow: the args mirror ParsedBody's fields one-to-one; tests set
// each independently, so bundling them into a param struct here would
// just add a second shape for the same data.
#[allow(clippy::too_many_arguments)]
pub async fn set_body(
    pool: &SqlitePool,
    message_id: i64,
    text: Option<&str>,
    html: Option<&str>,
    snippet: &str,
    images: &[InlineImage],
    attachments: &[AttachmentMeta],
    auth: Option<&AuthResults>,
    calendar: Option<&str>,
) -> Result<(), AppError> {
    // why .ok() instead of ?: a verdict that somehow fails to serialize
    // must not lose the whole body write.
    let auth_json = auth.and_then(|a| serde_json::to_string(a).ok());
    // why attachments_scanned = 1: this body was parsed by a build that
    // harvests attachment metadata, so no rescan is ever needed for it.
    sqlx::query(
        "UPDATE messages SET body_text = ?, body_html = ?, snippet = ?,
                             has_attachments = ?, attachments_scanned = 1,
                             auth_results = ?, html_dropped = 0 WHERE id = ?",
    )
    .bind(text.unwrap_or(""))
    .bind(html)
    .bind(snippet)
    .bind(!attachments.is_empty())
    .bind(auth_json)
    .bind(message_id)
    .execute(pool)
    .await?;
    // A freshly stored HTML body starts its retention period now.
    if html.is_some() {
        sqlx::query(
            "INSERT INTO html_touches (message_id, touched_at)
             VALUES (?, CAST(strftime('%s', 'now') AS INTEGER))
             ON CONFLICT (message_id) DO UPDATE SET touched_at = excluded.touched_at",
        )
        .bind(message_id)
        .execute(pool)
        .await?;
    } else {
        sqlx::query("DELETE FROM html_touches WHERE message_id = ?")
            .bind(message_id)
            .execute(pool)
            .await?;
    }
    // why: images live inside set_body, not a separate call — one write path
    // means a cached body can never drift apart from its cid images.
    sqlx::query("DELETE FROM message_images WHERE message_id = ?")
        .bind(message_id)
        .execute(pool)
        .await?;
    for image in images {
        sqlx::query(
            "INSERT INTO message_images (message_id, content_id, content_type, data)
             VALUES (?, ?, ?, ?)",
        )
        .bind(message_id)
        .bind(&image.content_id)
        .bind(&image.content_type)
        .bind(&image.data)
        .execute(pool)
        .await?;
    }
    // Same reasoning for the calendar part.
    sqlx::query("DELETE FROM message_calendars WHERE message_id = ?")
        .bind(message_id)
        .execute(pool)
        .await?;
    if let Some(ics) = calendar {
        sqlx::query("INSERT INTO message_calendars (message_id, ics) VALUES (?, ?)")
            .bind(message_id)
            .bind(ics)
            .execute(pool)
            .await?;
    }
    // Same reasoning: attachment metadata always mirrors the cached body.
    sqlx::query("DELETE FROM message_attachments WHERE message_id = ?")
        .bind(message_id)
        .execute(pool)
        .await?;
    for attachment in attachments {
        sqlx::query(
            "INSERT INTO message_attachments (message_id, part_index, filename, content_type, size)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(message_id)
        .bind(attachment.part_index)
        .bind(&attachment.filename)
        .bind(&attachment.content_type)
        .bind(attachment.size)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// The iCalendar part cached with a message's body, if it has one.
pub async fn calendar(pool: &SqlitePool, message_id: i64) -> Result<Option<String>, AppError> {
    let ics = sqlx::query_scalar("SELECT ics FROM message_calendars WHERE message_id = ?")
        .bind(message_id)
        .fetch_optional(pool)
        .await?;
    Ok(ics)
}

/// Attachment metadata of one cached message, in part order.
pub async fn attachments(
    pool: &SqlitePool,
    message_id: i64,
) -> Result<Vec<MessageAttachment>, AppError> {
    let rows: Vec<MessageAttachment> = sqlx::query_as(
        "SELECT id, message_id, part_index, filename, content_type, size
         FROM message_attachments WHERE message_id = ? ORDER BY part_index",
    )
    .bind(message_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(with_safe_filename).collect())
}

/// One attachment row by id — what the save commands start from.
pub async fn attachment(
    pool: &SqlitePool,
    attachment_id: i64,
) -> Result<MessageAttachment, AppError> {
    let row = sqlx::query_as(
        "SELECT id, message_id, part_index, filename, content_type, size
         FROM message_attachments WHERE id = ?",
    )
    .bind(attachment_id)
    .fetch_one(pool)
    .await?;
    Ok(with_safe_filename(row))
}

/// why on read as well as at parse time: rows cached before names were
/// sanitized still hold the raw sender-supplied name, and it must not
/// reach the save dialog. Sanitizing is idempotent, so clean rows pass
/// through unchanged.
fn with_safe_filename(mut attachment: MessageAttachment) -> MessageAttachment {
    attachment.filename = safe_filename(&attachment.filename);
    attachment
}

/// The cid: images cached for one message, for resolving `src="cid:..."`
/// references at render time.
pub async fn images(pool: &SqlitePool, message_id: i64) -> Result<Vec<InlineImage>, AppError> {
    let rows: Vec<(String, String, Vec<u8>)> = sqlx::query_as(
        "SELECT content_id, content_type, data FROM message_images WHERE message_id = ?",
    )
    .bind(message_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(content_id, content_type, data)| InlineImage {
            content_id,
            content_type,
            data,
        })
        .collect())
}

/// The body-prefetch work-list: `(id, uid)` of messages with no cached body,
/// newest first so recent mail becomes searchable soonest.
/// One cached message still waiting for its body.
#[derive(Debug, Clone, Copy, PartialEq, sqlx::FromRow)]
pub struct MissingBody {
    /// Row id.
    pub id: i64,
    pub uid: i64,
    /// Another cached copy of the same message (same Message-ID, same
    /// account — Gmail files one message in several folders) already has
    /// its body, so downloading this one would only store it twice.
    pub copy_has_body: bool,
}

pub async fn uids_missing_body(
    pool: &SqlitePool,
    account_id: i64,
    mailbox: &str,
    limit: i64,
) -> Result<Vec<MissingBody>, AppError> {
    let rows = sqlx::query_as(
        "SELECT m.id, m.uid,
                m.message_id_hdr <> '' AND EXISTS (
                  SELECT 1 FROM messages c
                  WHERE c.account_id = m.account_id
                    AND c.message_id_hdr = m.message_id_hdr
                    AND (c.body_text IS NOT NULL OR c.body_html IS NOT NULL)
                ) AS copy_has_body
         FROM messages m
         WHERE m.account_id = ? AND m.mailbox = ?
           AND m.body_text IS NULL AND m.body_html IS NULL AND m.prefetch_skipped = 0
         ORDER BY m.date DESC
         LIMIT ?",
    )
    .bind(account_id)
    .bind(mailbox)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Record that a message's HTML was shown at `now` (Unix seconds): its
/// retention period starts over. A message without cached HTML is left
/// alone.
pub async fn touch_html(pool: &SqlitePool, message_id: i64, now: i64) -> Result<(), AppError> {
    sqlx::query("UPDATE html_touches SET touched_at = ? WHERE message_id = ?")
        .bind(now)
        .bind(message_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Drop the HTML — and the cid images that only served it — of every
/// message whose HTML was last stored or shown before `cutoff` (Unix
/// seconds). The text stays; `html_dropped` tells an open to fetch the HTML
/// again. Returns how many bodies lost their HTML.
pub async fn drop_stale_html(pool: &SqlitePool, cutoff: i64) -> Result<u64, AppError> {
    // why the write lock: this is a bulk write — see storage::WRITE_LOCK.
    let _write = super::WRITE_LOCK.lock().await;
    let mut tx = pool.begin().await?;
    sqlx::query(
        "DELETE FROM message_images WHERE message_id IN
           (SELECT message_id FROM html_touches WHERE touched_at < ?)",
    )
    .bind(cutoff)
    .execute(&mut *tx)
    .await?;
    let dropped = sqlx::query(
        "UPDATE messages SET body_html = NULL, html_dropped = 1 WHERE id IN
           (SELECT message_id FROM html_touches WHERE touched_at < ?)",
    )
    .bind(cutoff)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    sqlx::query("DELETE FROM html_touches WHERE touched_at < ?")
        .bind(cutoff)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(dropped)
}

/// Take a message off the prefetch queue for good: the prefetcher decided
/// against its body (too large, or the server gave no size). Opening the
/// message still fetches the body on demand.
pub async fn skip_prefetch(pool: &SqlitePool, message_id: i64) -> Result<(), AppError> {
    sqlx::query("UPDATE messages SET prefetch_skipped = 1 WHERE id = ?")
        .bind(message_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Take every body-less message of one folder off the prefetch queue —
/// for folders whose mail is not worth downloading ahead (Spam, Trash).
/// Returns how many rows were newly skipped.
pub async fn skip_prefetch_in_mailbox(
    pool: &SqlitePool,
    account_id: i64,
    mailbox: &str,
) -> Result<u64, AppError> {
    let done = sqlx::query(
        "UPDATE messages SET prefetch_skipped = 1
         WHERE account_id = ? AND mailbox = ?
           AND body_text IS NULL AND body_html IS NULL AND prefetch_skipped = 0",
    )
    .bind(account_id)
    .bind(mailbox)
    .execute(pool)
    .await?;
    Ok(done.rows_affected())
}

/// Whether any cached message of this account, in any folder, still lacks
/// a body — lets the prefetcher skip connecting when there is nothing to do.
pub async fn has_missing_bodies(pool: &SqlitePool, account_id: i64) -> Result<bool, AppError> {
    // why EXISTS: the answer is yes/no, and count(*) walked all 80k
    // body-less rows of a real account (60 ms) to say "yes" every pass.
    let any: bool = sqlx::query_scalar(
        "SELECT EXISTS (
           SELECT 1 FROM messages
           WHERE account_id = ? AND body_text IS NULL AND body_html IS NULL
             AND prefetch_skipped = 0
         )",
    )
    .bind(account_id)
    .fetch_one(pool)
    .await?;
    Ok(any)
}

/// `(id, uid, read)` of cached rows in one folder from `min_uid` upwards, in
/// uid order — the local side of reconciliation. Provisional local rows
/// (uid < 0) are invisible here — see max_uid.
///
/// why the bound: reconciliation deletes cached rows the server did not
/// list, so both sides must describe the SAME uid range. A pass that swept
/// only the newest slice of the folder must compare against only that
/// slice — handed the whole cache, it would read every older row as deleted
/// and wipe the folder. Pass 0 for the full folder.
pub async fn uid_flags(
    pool: &SqlitePool,
    account_id: i64,
    mailbox: &str,
    min_uid: i64,
) -> Result<Vec<(i64, i64, bool)>, AppError> {
    let rows = sqlx::query_as(
        "SELECT id, uid, read FROM messages
         WHERE account_id = ? AND mailbox = ? AND uid > 0 AND uid >= ?
         ORDER BY uid",
    )
    .bind(account_id)
    .bind(mailbox)
    .bind(min_uid)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Row id of one folder's cached message by Message-ID header — how a
/// just-appended draft is found again after its folder syncs.
pub async fn find_by_message_id(
    pool: &SqlitePool,
    account_id: i64,
    mailbox: &str,
    message_id: &str,
) -> Result<Option<i64>, AppError> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM messages
         WHERE account_id = ? AND mailbox = ? AND message_id_hdr = ?",
    )
    .bind(account_id)
    .bind(mailbox)
    .bind(message_id)
    .fetch_optional(pool)
    .await?)
}

/// Remove every cached copy of one Message-ID across the whole account —
/// a draft version being replaced or discarded can exist several times at
/// once: provisional local row, mirrored server row, and server-side
/// mirror folders (Gmail lists drafts in All Mail too). Leaving any copy
/// behind would show the dead draft as an ordinary message until the next
/// full sync reconciles its folder.
pub async fn delete_by_message_id(
    pool: &SqlitePool,
    account_id: i64,
    message_id: &str,
) -> Result<(), AppError> {
    sqlx::query("DELETE FROM messages WHERE account_id = ? AND message_id_hdr = ?")
        .bind(account_id)
        .bind(message_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Retire a draft's provisional local row once its server copy is mirrored:
/// the cached body (and attachment metadata) moves onto the server row, so
/// the swap is invisible — no refetch, no empty card. A no-op while the
/// server copy has not arrived yet (append failed or still in flight).
pub async fn adopt_provisional_draft(
    pool: &SqlitePool,
    account_id: i64,
    mailbox: &str,
    message_id: &str,
) -> Result<(), AppError> {
    let ids: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT id, uid FROM messages
         WHERE account_id = ? AND mailbox = ? AND message_id_hdr = ?",
    )
    .bind(account_id)
    .bind(mailbox)
    .bind(message_id)
    .fetch_all(pool)
    .await?;
    let local = ids.iter().find(|(_, uid)| *uid < 0).map(|(id, _)| *id);
    let server = ids.iter().find(|(_, uid)| *uid > 0).map(|(id, _)| *id);
    let (Some(local), Some(server)) = (local, server) else {
        return Ok(());
    };
    sqlx::query(
        "UPDATE messages SET
           body_text = (SELECT body_text FROM messages WHERE id = ?1),
           body_html = (SELECT body_html FROM messages WHERE id = ?1),
           snippet = (SELECT snippet FROM messages WHERE id = ?1),
           has_attachments = (SELECT has_attachments FROM messages WHERE id = ?1),
           attachments_scanned = (SELECT attachments_scanned FROM messages WHERE id = ?1)
         WHERE id = ?2",
    )
    .bind(local)
    .bind(server)
    .execute(pool)
    .await?;
    // Attachment metadata and inline images follow the body they belong to.
    sqlx::query("UPDATE message_attachments SET message_id = ? WHERE message_id = ?")
        .bind(server)
        .bind(local)
        .execute(pool)
        .await?;
    sqlx::query("UPDATE message_images SET message_id = ? WHERE message_id = ?")
        .bind(server)
        .bind(local)
        .execute(pool)
        .await?;
    delete_by_id(pool, local).await
}

/// The compose fields of a cached draft — what reopening a draft needs,
/// mirroring `mail::parse::parse_draft`'s output shape (bare Message-IDs,
/// space-joined references, empty string = absent).
#[derive(Debug, sqlx::FromRow)]
pub struct CachedDraft {
    pub to: String,
    pub cc: String,
    pub bcc: String,
    pub subject: String,
    pub body: String,
    /// The draft's HTML part when it had one — carries the compose quote
    /// marker for drafts saved by this app.
    pub body_html: Option<String>,
    /// The stored From line ("Name <addr>"), for alias matching.
    pub from_addr: String,
    pub message_id: String,
    pub in_reply_to: String,
    pub references: String,
}

/// A draft the cache can serve whole: body cached and provably no
/// attachments. Attachment bytes are never cached, and an unscanned body
/// could hide some — both cases return None and reopen via the server.
pub async fn cached_draft(
    pool: &SqlitePool,
    message_id: i64,
) -> Result<Option<CachedDraft>, AppError> {
    Ok(sqlx::query_as(
        r#"SELECT to_addr AS "to", cc_addr AS cc, bcc_addr AS bcc, subject,
                  body_text AS body, body_html, from_addr,
                  COALESCE(message_id_hdr, '') AS message_id,
                  COALESCE(in_reply_to_hdr, '') AS in_reply_to,
                  COALESCE(references_hdr, '') AS "references"
           FROM messages m
           WHERE id = ? AND body_text IS NOT NULL AND attachments_scanned = 1
             AND NOT EXISTS (SELECT 1 FROM message_attachments a WHERE a.message_id = m.id)"#,
    )
    .bind(message_id)
    .fetch_optional(pool)
    .await?)
}

/// Remove one cached message (it vanished from the folder server-side).
pub async fn delete_by_id(pool: &SqlitePool, message_id: i64) -> Result<(), AppError> {
    sqlx::query("DELETE FROM messages WHERE id = ?")
        .bind(message_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Where a cached message lives on the server — the coordinates a UID
/// command (STORE, MOVE) needs.
#[derive(Debug, sqlx::FromRow)]
pub struct MessageLocation {
    pub account_id: i64,
    pub mailbox: String,
    pub uid: i64,
}

/// Look up one message's server coordinates by row id.
pub async fn location(pool: &SqlitePool, message_id: i64) -> Result<MessageLocation, AppError> {
    let row = sqlx::query_as("SELECT account_id, mailbox, uid FROM messages WHERE id = ?")
        .bind(message_id)
        .fetch_one(pool)
        .await?;
    Ok(row)
}

/// One message's own header row by id, whatever folder it sits in.
///
/// why not thread_of(...).find(id): the conversation query keeps one copy
/// of a message cached in several folders (Gmail's All Mail), so the very
/// row asked for can be the copy it drops.
pub async fn header(pool: &SqlitePool, message_id: i64) -> Result<MessageHeader, AppError> {
    let row = sqlx::query_as(concat!(
        "SELECT ",
        header_columns!("m"),
        " FROM messages m WHERE m.id = ?"
    ))
    .bind(message_id)
    .fetch_one(pool)
    .await?;
    Ok(row)
}

/// Adopt the server's read/unread state for one message.
pub async fn set_read(pool: &SqlitePool, message_id: i64, read: bool) -> Result<(), AppError> {
    sqlx::query("UPDATE messages SET read = ? WHERE id = ?")
        .bind(read)
        .bind(message_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Drop the cache for one mailbox — required when UIDVALIDITY changes
/// (RFC 3501: old UIDs are meaningless after that).
pub async fn clear_mailbox(
    pool: &SqlitePool,
    account_id: i64,
    mailbox: &str,
) -> Result<(), AppError> {
    sqlx::query("DELETE FROM messages WHERE account_id = ? AND mailbox = ?")
        .bind(account_id)
        .bind(mailbox)
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::NewAccount;
    use crate::storage::{accounts, test_pool};

    async fn account(pool: &SqlitePool, name: &str) -> i64 {
        accounts::insert(
            pool,
            &NewAccount {
                name: name.to_string(),
                email: format!("{}@example.com", name.to_lowercase()),
                imap_host: "imap.example.com".to_string(),
                imap_port: 993,
                smtp_host: "smtp.example.com".to_string(),
                smtp_port: 587,
                username: format!("{}@example.com", name.to_lowercase()),
            },
        )
        .await
        .unwrap()
        .id
    }

    #[tokio::test]
    async fn concurrent_header_batches_all_land() {
        // why: upsert_headers now takes storage::WRITE_LOCK before opening
        // its transaction, and accounts sync in parallel — if anything on
        // that path ever took the lock a second time, two overlapping syncs
        // would deadlock and the app would simply stop syncing. This is the
        // cheap guard against that.
        let pool = crate::storage::test_pool().await;
        let a = account(&pool, "a@example.com").await;
        let b = account(&pool, "b@example.com").await;

        let one = [header(1, "one", "2026-08-16T10:00:00Z", false)];
        let two = [header(1, "two", "2026-08-16T10:01:00Z", false)];
        let (first, second) = tokio::join!(
            upsert_headers(&pool, a, "INBOX", &one),
            upsert_headers(&pool, b, "INBOX", &two),
        );
        first.unwrap();
        second.unwrap();

        assert_eq!(list(&pool, Some(a), "INBOX", None).await.unwrap().len(), 1);
        assert_eq!(list(&pool, Some(b), "INBOX", None).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn counts_unread_inbox_mail_across_all_accounts() {
        let pool = test_pool().await;
        let work = account(&pool, "work").await;
        let home = account(&pool, "home").await;
        let date = "2026-08-16T10:00:00Z";
        let unread = [header(1, "new", date, false)];
        let mixed = [header(1, "new", date, false), header(2, "seen", date, true)];

        upsert_headers(&pool, work, "INBOX", &unread).await.unwrap();
        upsert_headers(&pool, home, "INBOX", &mixed).await.unwrap();
        // Unread mail filed elsewhere is not waiting for anyone.
        upsert_headers(&pool, home, "Junk", &unread).await.unwrap();

        assert_eq!(unread_inbox_count(&pool).await.unwrap(), 2);
    }

    fn header(uid: i64, subject: &str, date: &str, read: bool) -> FetchedHeader {
        FetchedHeader {
            uid,
            uid_validity: 7,
            from: "Alice <alice@example.com>".to_string(),
            to: "Bob <bob@example.com>".to_string(),
            cc: "Cara <cara@example.com>".to_string(),
            reply_to: "Alice Reply <reply@example.com>".to_string(),
            subject: subject.to_string(),
            date: date.to_string(),
            snippet: format!("snippet of {subject}"),
            read,
            ..Default::default()
        }
    }

    /// A header whose threading identity matters and nothing else does.
    fn threaded(
        uid: i64,
        message_id: &str,
        in_reply_to: &str,
        references: &[&str],
    ) -> FetchedHeader {
        FetchedHeader {
            uid,
            uid_validity: 7,
            date: format!("2026-07-{uid:02}T00:00:00Z"),
            message_id: message_id.to_string(),
            in_reply_to: in_reply_to.to_string(),
            references: references.iter().map(|r| r.to_string()).collect(),
            ..Default::default()
        }
    }

    async fn thread_keys(pool: &SqlitePool, account_id: i64) -> Vec<Option<String>> {
        sqlx::query_scalar(
            "SELECT thread_key FROM messages WHERE account_id = ? ORDER BY mailbox, uid",
        )
        .bind(account_id)
        .fetch_all(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn replies_inherit_the_roots_thread_key() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[
                threaded(1, "a@x", "", &[]),
                threaded(2, "b@x", "a@x", &["a@x"]),
                threaded(3, "c@x", "b@x", &["a@x", "b@x"]),
                threaded(4, "unrelated@x", "", &[]),
            ],
        )
        .await
        .unwrap();

        let keys = thread_keys(&pool, id).await;
        assert_eq!(keys[0], keys[1]);
        assert_eq!(keys[1], keys[2]);
        assert!(keys[0].is_some());
        assert_ne!(keys[3], keys[0]);
    }

    #[tokio::test]
    async fn threads_span_mailboxes_within_an_account() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(&pool, id, "INBOX", &[threaded(1, "a@x", "", &[])])
            .await
            .unwrap();
        upsert_headers(&pool, id, "Sent", &[threaded(1, "b@x", "a@x", &["a@x"])])
            .await
            .unwrap();

        let keys = thread_keys(&pool, id).await;
        assert_eq!(keys[0], keys[1]);
        assert!(keys[0].is_some());
    }

    #[tokio::test]
    async fn out_of_order_arrival_still_threads() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        // The reply lands in the cache before the message it answers.
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[
                threaded(1, "c@x", "b@x", &["a@x", "b@x"]),
                threaded(2, "a@x", "", &[]),
            ],
        )
        .await
        .unwrap();

        let keys = thread_keys(&pool, id).await;
        assert_eq!(keys[0], keys[1]);
    }

    #[tokio::test]
    async fn bridge_message_merges_split_threads() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        // A and C arrive first with no visible link (C only knows its direct
        // parent B) — two separate threads until B arrives and bridges them.
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[threaded(1, "a@x", "", &[]), threaded(2, "c@x", "b@x", &[])],
        )
        .await
        .unwrap();
        let before = thread_keys(&pool, id).await;
        assert_ne!(before[0], before[1]);

        upsert_headers(&pool, id, "INBOX", &[threaded(3, "b@x", "a@x", &["a@x"])])
            .await
            .unwrap();

        let keys = thread_keys(&pool, id).await;
        assert_eq!(keys[0], keys[1]);
        assert_eq!(keys[1], keys[2]);
    }

    /// Simulate a row cached by a build without the threading columns.
    async fn null_out_threading(pool: &SqlitePool, account_id: i64, uid: i64) {
        sqlx::query(
            "UPDATE messages SET message_id_hdr = NULL, in_reply_to_hdr = '',
             references_hdr = '', thread_key = NULL WHERE account_id = ? AND uid = ?",
        )
        .bind(account_id)
        .bind(uid)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn rows_missing_threading_lists_only_unparsed_rows() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[threaded(1, "a@x", "", &[]), threaded(2, "", "", &[])],
        )
        .await
        .unwrap();
        null_out_threading(&pool, id, 1).await;

        let missing = rows_missing_threading(&pool, id, "INBOX").await.unwrap();

        // uid 2 was parsed (its sender just set no Message-ID) — only the
        // NULLed pre-migration row needs a backfill.
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].1, 1);
    }

    #[tokio::test]
    async fn backfill_threading_joins_a_legacy_row_to_its_thread() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[
                threaded(1, "a@x", "", &[]),
                threaded(2, "b@x", "a@x", &["a@x"]),
            ],
        )
        .await
        .unwrap();
        null_out_threading(&pool, id, 2).await;
        let (row_id, _) = rows_missing_threading(&pool, id, "INBOX").await.unwrap()[0];

        backfill_threading(&pool, id, row_id, &threaded(2, "b@x", "a@x", &["a@x"]))
            .await
            .unwrap();

        let keys = thread_keys(&pool, id).await;
        assert_eq!(keys[0], keys[1]);
        assert!(keys[0].is_some());
        assert!(rows_missing_threading(&pool, id, "INBOX")
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn list_exposes_threading_identity_for_replies() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[
                threaded(1, "a@x", "", &[]),
                threaded(2, "b@x", "a@x", &["a@x"]),
            ],
        )
        .await
        .unwrap();

        let all = list(&pool, Some(id), "INBOX", None).await.unwrap();

        let reply = all.iter().find(|m| m.message_id == "b@x").unwrap();
        assert_eq!(reply.references, "a@x");
        let root = all.iter().find(|m| m.message_id == "a@x").unwrap();
        assert_eq!(root.references, "");
    }

    /// Folder roles the thread queries depend on: which folders count into
    /// a conversation (not trash/junk/drafts) comes from the mailboxes table.
    async fn seed_roles(pool: &SqlitePool, account_id: i64) {
        use crate::storage::mailboxes::DiscoveredMailbox;
        let found: Vec<DiscoveredMailbox> = [
            ("INBOX", Some("inbox")),
            ("Sent", Some("sent")),
            ("Trash", Some("trash")),
            ("Drafts", Some("drafts")),
        ]
        .into_iter()
        .map(|(name, role)| DiscoveredMailbox {
            name: name.to_string(),
            role: role.map(str::to_string),
        })
        .collect();
        crate::storage::mailboxes::replace(pool, account_id, &found)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn threaded_list_shows_one_row_per_conversation() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        seed_roles(&pool, id).await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[
                threaded(1, "a@x", "", &[]),
                threaded(3, "b@x", "a@x", &["a@x"]),
                threaded(4, "solo@x", "", &[]),
            ],
        )
        .await
        .unwrap();

        let rows = list_threaded(&pool, Some(id), "INBOX", None).await.unwrap();

        assert_eq!(rows.len(), 2);
        // Newest first: the solo message (uid 4 → date 07-04) precedes the
        // thread, represented by its newest inbox message (uid 3).
        assert_eq!(rows[0].message_id, "solo@x");
        assert_eq!(rows[0].thread_count, 1);
        assert_eq!(rows[1].message_id, "b@x");
        assert_eq!(rows[1].thread_count, 2);
    }

    #[tokio::test]
    async fn thread_count_spans_folders_but_trash_stays_out() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        seed_roles(&pool, id).await;
        upsert_headers(&pool, id, "INBOX", &[threaded(1, "a@x", "", &[])])
            .await
            .unwrap();
        upsert_headers(&pool, id, "Sent", &[threaded(1, "b@x", "a@x", &["a@x"])])
            .await
            .unwrap();
        upsert_headers(&pool, id, "Trash", &[threaded(1, "c@x", "a@x", &["a@x"])])
            .await
            .unwrap();

        let rows = list_threaded(&pool, Some(id), "INBOX", None).await.unwrap();

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].thread_count, 2);
    }

    #[tokio::test]
    async fn my_own_reply_dates_the_thread_row_and_lifts_it() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        seed_roles(&pool, id).await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[threaded(1, "a@x", "", &[]), threaded(10, "solo@x", "", &[])],
        )
        .await
        .unwrap();
        // The answer I sent is filed in Sent, not in the viewed folder.
        upsert_headers(&pool, id, "Sent", &[threaded(25, "b@x", "a@x", &["a@x"])])
            .await
            .unwrap();

        let rows = list_threaded(&pool, Some(id), "INBOX", None).await.unwrap();

        assert_eq!(rows.len(), 2);
        // The conversation sorts and dates by my reply, above the newer solo
        // message, while the inbox message still represents the row.
        assert_eq!(rows[0].message_id, "a@x");
        assert_eq!(rows[0].date, "2026-07-25T00:00:00Z");
        assert_eq!(rows[1].message_id, "solo@x");
    }

    #[tokio::test]
    async fn an_unsent_draft_does_not_lift_the_thread() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        seed_roles(&pool, id).await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[threaded(1, "a@x", "", &[]), threaded(10, "solo@x", "", &[])],
        )
        .await
        .unwrap();
        upsert_headers(&pool, id, "Drafts", &[threaded(25, "b@x", "a@x", &["a@x"])])
            .await
            .unwrap();

        let rows = list_threaded(&pool, Some(id), "INBOX", None).await.unwrap();

        // A draft is not a message of the exchange — it dates nothing.
        assert_eq!(rows[0].message_id, "solo@x");
        assert_eq!(rows[1].message_id, "a@x");
        assert_eq!(rows[1].date, "2026-07-01T00:00:00Z");
        assert!(rows[1].thread_has_draft);
    }

    #[tokio::test]
    async fn thread_unread_flags_any_unread_sibling() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        seed_roles(&pool, id).await;
        let mut root = threaded(1, "a@x", "", &[]);
        root.read = false;
        let mut reply = threaded(2, "b@x", "a@x", &["a@x"]);
        reply.read = true;
        upsert_headers(&pool, id, "INBOX", &[root, reply])
            .await
            .unwrap();

        let rows = list_threaded(&pool, Some(id), "INBOX", None).await.unwrap();

        assert_eq!(rows.len(), 1);
        // The representative (newest) is read, but the thread is not.
        assert!(rows[0].read);
        assert!(rows[0].thread_unread);
    }

    #[tokio::test]
    async fn keyless_messages_stay_single_rows() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        seed_roles(&pool, id).await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[threaded(1, "", "", &[]), threaded(2, "", "", &[])],
        )
        .await
        .unwrap();

        let rows = list_threaded(&pool, Some(id), "INBOX", None).await.unwrap();

        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.thread_count == 1));
    }

    #[tokio::test]
    async fn unified_threaded_list_keeps_accounts_apart() {
        let pool = test_pool().await;
        let first = account(&pool, "Personal").await;
        let second = account(&pool, "Work").await;
        seed_roles(&pool, first).await;
        seed_roles(&pool, second).await;
        upsert_headers(&pool, first, "INBOX", &[threaded(1, "a@x", "", &[])])
            .await
            .unwrap();
        upsert_headers(&pool, second, "INBOX", &[threaded(1, "a@x", "", &[])])
            .await
            .unwrap();

        let rows = list_threaded(&pool, None, "INBOX", None).await.unwrap();

        // Identical thread keys in different accounts must not collapse.
        assert_eq!(rows.len(), 2);
    }

    #[tokio::test]
    async fn thread_of_returns_the_conversation_oldest_first_across_folders() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        seed_roles(&pool, id).await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[
                threaded(1, "a@x", "", &[]),
                threaded(3, "c@x", "b@x", &["a@x", "b@x"]),
            ],
        )
        .await
        .unwrap();
        upsert_headers(&pool, id, "Sent", &[threaded(2, "b@x", "a@x", &["a@x"])])
            .await
            .unwrap();
        upsert_headers(
            &pool,
            id,
            "Trash",
            &[threaded(4, "d@x", "c@x", &["a@x", "b@x", "c@x"])],
        )
        .await
        .unwrap();
        let anchor = list(&pool, Some(id), "INBOX", None).await.unwrap()[0].id;

        let thread = thread_of(&pool, anchor).await.unwrap();

        let mids: Vec<&str> = thread.iter().map(|m| m.message_id.as_str()).collect();
        // Oldest first, Sent included, Trash excluded.
        assert_eq!(mids, vec!["a@x", "b@x", "c@x"]);
    }

    /// A provisional local draft row: negative uid, not yet on the server.
    fn provisional(uid: i64, message_id: &str) -> FetchedHeader {
        FetchedHeader {
            uid,
            uid_validity: 0,
            date: "2026-07-24T14:00:00Z".to_string(),
            message_id: message_id.to_string(),
            read: true,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn provisional_rows_stay_out_of_sync_bookkeeping() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "Drafts",
            &[
                threaded(5, "server@x", "", &[]),
                provisional(-99, "local@x"),
            ],
        )
        .await
        .unwrap();

        assert_eq!(max_uid(&pool, id, "Drafts").await.unwrap(), Some(5));
        assert_eq!(
            uid_set(&pool, id, "Drafts").await.unwrap(),
            std::collections::HashSet::from([5])
        );
        let uids: Vec<i64> = uid_flags(&pool, id, "Drafts", 0)
            .await
            .unwrap()
            .iter()
            .map(|(_, uid, _)| *uid)
            .collect();
        assert_eq!(uids, vec![5]);
        // threaded() stores validity 7; the provisional 0 must never win.
        assert_eq!(
            stored_uid_validity(&pool, id, "Drafts").await.unwrap(),
            Some(7)
        );
    }

    #[tokio::test]
    async fn delete_by_message_id_removes_every_copy_in_every_folder() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        let other = account(&pool, "Work").await;
        upsert_headers(
            &pool,
            id,
            "Drafts",
            &[
                threaded(5, "v1@x", "", &[]),
                provisional(-99, "v1@x"),
                threaded(6, "other@x", "", &[]),
            ],
        )
        .await
        .unwrap();
        // Gmail mirrors every draft into All Mail — deleting the Drafts
        // copy alone left this one behind, showing up in the conversation
        // as an ordinary message until the next full sync.
        upsert_headers(
            &pool,
            id,
            "[Gmail]/All Mail",
            &[threaded(9, "v1@x", "", &[])],
        )
        .await
        .unwrap();
        // Another account's message with the same id must survive.
        upsert_headers(&pool, other, "Drafts", &[threaded(1, "v1@x", "", &[])])
            .await
            .unwrap();

        delete_by_message_id(&pool, id, "v1@x").await.unwrap();

        let drafts = list(&pool, Some(id), "Drafts", None).await.unwrap();
        assert_eq!(drafts.len(), 1);
        assert_eq!(drafts[0].message_id, "other@x");
        assert!(list(&pool, Some(id), "[Gmail]/All Mail", None)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            list(&pool, Some(other), "Drafts", None)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn adopt_provisional_draft_moves_the_body_onto_the_server_row() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(&pool, id, "Drafts", &[provisional(-99, "d@x")])
            .await
            .unwrap();
        let local = find_by_message_id(&pool, id, "Drafts", "d@x")
            .await
            .unwrap()
            .unwrap();
        set_body(
            &pool,
            local,
            Some("hi"),
            Some("<p>hi</p>"),
            "hi",
            &[],
            &[],
            None,
            None,
        )
        .await
        .unwrap();
        // The folder sync mirrored the server's copy of the same draft.
        upsert_headers(&pool, id, "Drafts", &[threaded(7, "d@x", "", &[])])
            .await
            .unwrap();

        adopt_provisional_draft(&pool, id, "Drafts", "d@x")
            .await
            .unwrap();

        // One row left — the server one — and it kept the cached body.
        let rows = list(&pool, Some(id), "Drafts", None).await.unwrap();
        assert_eq!(rows.len(), 1);
        let body = get_body(&pool, rows[0].id).await.unwrap();
        assert_eq!(body.uid, 7);
        assert_eq!(body.body_text.as_deref(), Some("hi"));
        assert_eq!(body.body_html.as_deref(), Some("<p>hi</p>"));

        // Without a server copy (append still in flight), nothing changes.
        upsert_headers(&pool, id, "Drafts", &[provisional(-98, "solo@x")])
            .await
            .unwrap();
        adopt_provisional_draft(&pool, id, "Drafts", "solo@x")
            .await
            .unwrap();
        assert!(find_by_message_id(&pool, id, "Drafts", "solo@x")
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn find_by_message_id_scopes_to_account_and_mailbox() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(&pool, id, "Drafts", &[threaded(1, "d@x", "", &[])])
            .await
            .unwrap();
        upsert_headers(&pool, id, "INBOX", &[threaded(1, "a@x", "", &[])])
            .await
            .unwrap();

        let found = find_by_message_id(&pool, id, "Drafts", "d@x")
            .await
            .unwrap();
        assert!(found.is_some());

        // Wrong folder, unknown id, wrong account: all misses.
        assert!(find_by_message_id(&pool, id, "INBOX", "d@x")
            .await
            .unwrap()
            .is_none());
        assert!(find_by_message_id(&pool, id, "Drafts", "nope@x")
            .await
            .unwrap()
            .is_none());
        assert!(find_by_message_id(&pool, 999, "Drafts", "d@x")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn cached_draft_serves_a_bodied_attachment_free_draft() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        let mut draft = threaded(1, "d@x", "root@x", &["root@x"]);
        draft.from = "Me <me@example.com>".to_string();
        draft.to = "Alice <alice@example.com>".to_string();
        draft.subject = "Re: plans".to_string();
        upsert_headers(&pool, id, "Drafts", &[draft]).await.unwrap();
        let row_id = list(&pool, Some(id), "Drafts", None).await.unwrap()[0].id;

        // Body not cached yet — the cache cannot serve the draft whole.
        assert!(cached_draft(&pool, row_id).await.unwrap().is_none());

        set_body(
            &pool,
            row_id,
            Some("hi there"),
            Some("<p>hi there</p>"),
            "hi there",
            &[],
            &[],
            None,
            None,
        )
        .await
        .unwrap();

        let cached = cached_draft(&pool, row_id).await.unwrap().unwrap();
        assert_eq!(cached.to, "Alice <alice@example.com>");
        assert_eq!(cached.subject, "Re: plans");
        assert_eq!(cached.body, "hi there");
        assert_eq!(cached.body_html.as_deref(), Some("<p>hi there</p>"));
        assert_eq!(cached.from_addr, "Me <me@example.com>");
        assert_eq!(cached.message_id, "d@x");
        assert_eq!(cached.in_reply_to, "root@x");
        assert_eq!(cached.references, "root@x");
    }

    #[tokio::test]
    async fn cached_draft_refuses_drafts_with_attachments() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(&pool, id, "Drafts", &[threaded(1, "d@x", "", &[])])
            .await
            .unwrap();
        let row_id = list(&pool, Some(id), "Drafts", None).await.unwrap()[0].id;
        let file = AttachmentMeta {
            part_index: 1,
            filename: "cv.pdf".to_string(),
            content_type: "application/pdf".to_string(),
            size: 100,
        };
        set_body(
            &pool,
            row_id,
            Some("see cv"),
            None,
            "see cv",
            &[],
            &[file],
            None,
            None,
        )
        .await
        .unwrap();

        // Attachment bytes are never cached — the server path owns this one.
        assert!(cached_draft(&pool, row_id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn thread_of_includes_reply_drafts_flagged_as_such() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        seed_roles(&pool, id).await;
        upsert_headers(&pool, id, "INBOX", &[threaded(1, "a@x", "", &[])])
            .await
            .unwrap();
        // An unsent reply saved to the server's Drafts folder — it carries
        // In-Reply-To, so it threads like any reply.
        upsert_headers(&pool, id, "Drafts", &[threaded(2, "d@x", "a@x", &["a@x"])])
            .await
            .unwrap();
        let anchor = list(&pool, Some(id), "INBOX", None).await.unwrap()[0].id;

        let thread = thread_of(&pool, anchor).await.unwrap();

        let shown: Vec<(&str, bool)> = thread
            .iter()
            .map(|m| (m.message_id.as_str(), m.is_draft))
            .collect();
        assert_eq!(shown, vec![("a@x", false), ("d@x", true)]);
    }

    #[tokio::test]
    async fn thread_row_flags_a_conversation_with_a_draft() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        seed_roles(&pool, id).await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[threaded(1, "a@x", "", &[]), threaded(3, "solo@x", "", &[])],
        )
        .await
        .unwrap();
        upsert_headers(&pool, id, "Drafts", &[threaded(2, "d@x", "a@x", &["a@x"])])
            .await
            .unwrap();

        let rows = list_threaded(&pool, Some(id), "INBOX", None).await.unwrap();

        // Newest first: solo (no draft), then the thread with the reply draft.
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].message_id, "solo@x");
        assert!(!rows[0].thread_has_draft);
        assert_eq!(rows[1].message_id, "a@x");
        assert!(rows[1].thread_has_draft);
    }

    #[tokio::test]
    async fn thread_counts_leave_drafts_out() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        seed_roles(&pool, id).await;
        upsert_headers(&pool, id, "INBOX", &[threaded(1, "a@x", "", &[])])
            .await
            .unwrap();
        upsert_headers(&pool, id, "Drafts", &[threaded(2, "d@x", "a@x", &["a@x"])])
            .await
            .unwrap();

        let rows = list_threaded(&pool, Some(id), "INBOX", None).await.unwrap();

        // The draft rides along in the conversation view, but it is not a
        // message of the exchange yet — the list's count ignores it.
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].thread_count, 1);
    }

    #[tokio::test]
    async fn thread_rows_in_mailbox_covers_only_the_anchors_folder() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        seed_roles(&pool, id).await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[
                threaded(1, "a@x", "", &[]),
                threaded(2, "b@x", "a@x", &["a@x"]),
                threaded(3, "other@x", "", &[]),
            ],
        )
        .await
        .unwrap();
        upsert_headers(&pool, id, "Sent", &[threaded(1, "c@x", "a@x", &["a@x"])])
            .await
            .unwrap();
        let anchor = list(&pool, Some(id), "INBOX", None)
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.message_id == "b@x")
            .unwrap()
            .id;

        let rows = thread_rows_in_mailbox(&pool, anchor).await.unwrap();

        // Both inbox members, not the Sent sibling, not the unrelated mail.
        let uids: Vec<i64> = rows.iter().map(|(_, uid)| *uid).collect();
        assert_eq!(uids, vec![1, 2]);
    }

    #[tokio::test]
    async fn thread_rows_for_a_keyless_message_is_just_itself() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[threaded(1, "", "", &[]), threaded(2, "", "", &[])],
        )
        .await
        .unwrap();
        let anchor = list(&pool, Some(id), "INBOX", None).await.unwrap()[0].id;

        let rows = thread_rows_in_mailbox(&pool, anchor).await.unwrap();

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, anchor);
    }

    #[tokio::test]
    async fn thread_of_shows_a_server_side_copy_only_once() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        use crate::storage::mailboxes::DiscoveredMailbox;
        crate::storage::mailboxes::replace(
            &pool,
            id,
            &[
                DiscoveredMailbox {
                    name: "INBOX".to_string(),
                    role: Some("inbox".to_string()),
                },
                DiscoveredMailbox {
                    name: "[Gmail]/All Mail".to_string(),
                    role: Some("all".to_string()),
                },
            ],
        )
        .await
        .unwrap();
        // Gmail lists every message twice: once in its folder, once in
        // All Mail. Same Message-ID = same RFC message.
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[
                threaded(1, "a@x", "", &[]),
                threaded(2, "b@x", "a@x", &["a@x"]),
            ],
        )
        .await
        .unwrap();
        upsert_headers(
            &pool,
            id,
            "[Gmail]/All Mail",
            &[
                threaded(1, "a@x", "", &[]),
                threaded(2, "b@x", "a@x", &["a@x"]),
            ],
        )
        .await
        .unwrap();
        let anchor = list(&pool, Some(id), "INBOX", None).await.unwrap()[0].id;

        let thread = thread_of(&pool, anchor).await.unwrap();

        // Two messages, not four — and the INBOX copies are the ones shown.
        let shown: Vec<(&str, &str)> = thread
            .iter()
            .map(|m| (m.message_id.as_str(), m.mailbox.as_str()))
            .collect();
        assert_eq!(shown, vec![("a@x", "INBOX"), ("b@x", "INBOX")]);
    }

    #[tokio::test]
    async fn thread_row_surfaces_attachments_of_any_member() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        // The OLDER message carries the file; the newest (the row's
        // representative) does not — the paperclip must still show.
        let mut with_file = threaded(1, "a@x", "", &[]);
        with_file.has_attachments = true;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[with_file, threaded(2, "b@x", "a@x", &["a@x"])],
        )
        .await
        .unwrap();

        let rows = list_threaded(&pool, Some(id), "INBOX", None).await.unwrap();

        assert_eq!(rows.len(), 1);
        assert!(rows[0].has_attachments);
        // The conversation view reports per message, not per thread.
        let thread = thread_of(&pool, rows[0].id).await.unwrap();
        assert!(thread[0].has_attachments);
        assert!(!thread[1].has_attachments);
    }

    #[tokio::test]
    async fn thread_counts_ignore_server_side_copies() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        use crate::storage::mailboxes::DiscoveredMailbox;
        crate::storage::mailboxes::replace(
            &pool,
            id,
            &[
                DiscoveredMailbox {
                    name: "INBOX".to_string(),
                    role: Some("inbox".to_string()),
                },
                DiscoveredMailbox {
                    name: "[Gmail]/All Mail".to_string(),
                    role: Some("all".to_string()),
                },
            ],
        )
        .await
        .unwrap();
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[
                threaded(1, "a@x", "", &[]),
                threaded(2, "b@x", "a@x", &["a@x"]),
            ],
        )
        .await
        .unwrap();
        upsert_headers(
            &pool,
            id,
            "[Gmail]/All Mail",
            &[threaded(1, "a@x", "", &[])],
        )
        .await
        .unwrap();

        let rows = list_threaded(&pool, Some(id), "INBOX", None).await.unwrap();

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].thread_count, 2);
    }

    #[tokio::test]
    async fn thread_of_for_a_keyless_message_is_just_itself() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        seed_roles(&pool, id).await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[threaded(1, "", "", &[]), threaded(2, "", "", &[])],
        )
        .await
        .unwrap();
        let anchor = list(&pool, Some(id), "INBOX", None).await.unwrap()[0].id;

        let thread = thread_of(&pool, anchor).await.unwrap();

        assert_eq!(thread.len(), 1);
        assert_eq!(thread[0].id, anchor);
    }

    #[tokio::test]
    async fn thread_of_looks_up_members_by_account_and_thread_key() {
        // Measured on a real 99k-message DB: the OR-joined lookup walked
        // the whole account through idx_messages_thread's first column —
        // 72 ms on every message open — instead of one thread's range.
        let pool = test_pool().await;
        // why AssertSqlSafe: the query is a compile-time constant; format!
        // only prefixes it with EXPLAIN QUERY PLAN.
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {THREAD_OF_SQL}"
        )))
        .bind(1_i64)
        .fetch_all(&pool)
        .await
        .unwrap();
        let plan: Vec<String> = rows
            .iter()
            .map(|row| sqlx::Row::get::<String, _>(row, "detail"))
            .collect();

        assert!(
            plan.iter()
                .any(|step| step.contains("(account_id=? AND thread_key=?)")),
            "{plan:#?}"
        );
        assert!(
            !plan.iter().any(|step| step.ends_with("(account_id=?)")),
            "{plan:#?}"
        );
    }

    #[tokio::test]
    async fn messages_without_ids_get_no_thread_key() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[threaded(1, "", "", &[]), threaded(2, "", "", &[])],
        )
        .await
        .unwrap();

        assert_eq!(thread_keys(&pool, id).await, vec![None, None]);
    }

    #[tokio::test]
    async fn threads_do_not_cross_accounts() {
        let pool = test_pool().await;
        let first = account(&pool, "Personal").await;
        let second = account(&pool, "Work").await;
        // In account one, message a@x already hangs under thread root1@x.
        upsert_headers(
            &pool,
            first,
            "INBOX",
            &[threaded(1, "a@x", "root1@x", &["root1@x"])],
        )
        .await
        .unwrap();
        // Account two's reply references a@x — matching across accounts
        // would wrongly adopt root1@x instead of starting at a@x.
        upsert_headers(
            &pool,
            second,
            "INBOX",
            &[threaded(1, "b@x", "a@x", &["a@x"])],
        )
        .await
        .unwrap();

        assert_eq!(
            thread_keys(&pool, second).await,
            vec![Some("a@x".to_string())]
        );
    }

    #[tokio::test]
    async fn upsert_persists_recipients() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[header(1, "Hello", "2026-07-08T00:00:00Z", false)],
        )
        .await
        .unwrap();

        let (to, cc, reply_to): (String, String, String) =
            sqlx::query_as("SELECT to_addr, cc_addr, reply_to_addr FROM messages WHERE uid = 1")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(to, "Bob <bob@example.com>");
        assert_eq!(cc, "Cara <cara@example.com>");
        assert_eq!(reply_to, "Alice Reply <reply@example.com>");
    }

    #[tokio::test]
    async fn unified_inbox_lists_all_accounts_newest_first() {
        let pool = test_pool().await;
        let first = account(&pool, "Personal").await;
        let second = account(&pool, "Work").await;
        upsert_headers(
            &pool,
            first,
            "INBOX",
            &[header(1, "Old", "2026-07-01T00:00:00Z", true)],
        )
        .await
        .unwrap();
        upsert_headers(
            &pool,
            second,
            "INBOX",
            &[header(1, "New", "2026-07-08T00:00:00Z", false)],
        )
        .await
        .unwrap();

        let all = list(&pool, None, "INBOX", None).await.unwrap();

        let subjects: Vec<&str> = all.iter().map(|m| m.subject.as_str()).collect();
        assert_eq!(subjects, vec!["New", "Old"]);
        assert_eq!(all[0].mailbox, "INBOX");
        assert_eq!(all[0].from, "Alice <alice@example.com>");
        assert_eq!(all[0].to, "Bob <bob@example.com>");
        assert_eq!(all[0].cc, "Cara <cara@example.com>");
    }

    #[tokio::test]
    async fn account_filter_returns_only_that_accounts_messages() {
        let pool = test_pool().await;
        let first = account(&pool, "Personal").await;
        let second = account(&pool, "Work").await;
        upsert_headers(
            &pool,
            first,
            "INBOX",
            &[header(1, "Mine", "2026-07-01T00:00:00Z", true)],
        )
        .await
        .unwrap();
        upsert_headers(
            &pool,
            second,
            "INBOX",
            &[header(1, "Other", "2026-07-08T00:00:00Z", false)],
        )
        .await
        .unwrap();

        let mine = list(&pool, Some(first), "INBOX", None).await.unwrap();

        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].subject, "Mine");
        assert!(list(&pool, Some(999), "INBOX", None)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn upsert_updates_read_flag_without_duplicating() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[header(5, "Hello", "2026-07-08T00:00:00Z", false)],
        )
        .await
        .unwrap();

        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[header(5, "Hello", "2026-07-08T00:00:00Z", true)],
        )
        .await
        .unwrap();

        let all = list(&pool, Some(id), "INBOX", None).await.unwrap();
        assert_eq!(all.len(), 1);
        assert!(all[0].read);
    }

    #[tokio::test]
    async fn max_uid_and_validity_reflect_the_cache() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;

        assert_eq!(max_uid(&pool, id, "INBOX").await.unwrap(), None);
        assert_eq!(stored_uid_validity(&pool, id, "INBOX").await.unwrap(), None);

        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[
                header(3, "A", "2026-07-01T00:00:00Z", false),
                header(9, "B", "2026-07-02T00:00:00Z", false),
            ],
        )
        .await
        .unwrap();

        assert_eq!(max_uid(&pool, id, "INBOX").await.unwrap(), Some(9));
        assert_eq!(
            stored_uid_validity(&pool, id, "INBOX").await.unwrap(),
            Some(7)
        );
    }

    #[tokio::test]
    async fn list_honors_the_row_limit() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[
                header(1, "Oldest", "2026-07-01T00:00:00Z", false),
                header(2, "Middle", "2026-07-02T00:00:00Z", false),
                header(3, "Newest", "2026-07-03T00:00:00Z", false),
            ],
        )
        .await
        .unwrap();

        let limited = list(&pool, Some(id), "INBOX", Some(2)).await.unwrap();

        let subjects: Vec<String> = limited.into_iter().map(|m| m.subject).collect();
        assert_eq!(subjects, vec!["Newest", "Middle"]);
    }

    #[tokio::test]
    async fn list_threaded_honors_the_row_limit() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[threaded(1, "old@x", "", &[]), threaded(2, "new@x", "", &[])],
        )
        .await
        .unwrap();

        let limited = list_threaded(&pool, Some(id), "INBOX", Some(1))
            .await
            .unwrap();

        // The newest conversation wins the single row (threaded() dates
        // follow uid order).
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].message_id, "new@x");
    }

    #[tokio::test]
    async fn view_status_counts_the_flat_view() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[
                header(1, "A", "2026-07-01T00:00:00Z", true),
                header(2, "B", "2026-07-02T00:00:00Z", false),
                header(3, "C", "2026-07-03T00:00:00Z", false),
            ],
        )
        .await
        .unwrap();
        // Another folder must not leak into the view's counts.
        upsert_headers(
            &pool,
            id,
            "Archive",
            &[header(9, "Z", "2026-07-04T00:00:00Z", false)],
        )
        .await
        .unwrap();

        let status = view_status(&pool, Some(id), "INBOX", false).await.unwrap();

        assert_eq!(
            status,
            crate::models::ViewStatus {
                // Header totals stay scoped to the viewed folder…
                list_rows: 3,
                unread: 2,
                // …while sync progress spans the whole account, so the
                // strip shows in every view while any folder still syncs.
                cached: 4,
                // No mailboxes row yet — the server total is unknown.
                server_total: None,
            }
        );
    }

    #[tokio::test]
    async fn view_status_progress_spans_all_folders_of_the_account() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        crate::storage::mailboxes::replace(
            &pool,
            id,
            &[
                crate::storage::mailboxes::DiscoveredMailbox {
                    name: "INBOX".to_string(),
                    role: Some("inbox".to_string()),
                },
                crate::storage::mailboxes::DiscoveredMailbox {
                    name: "Archive".to_string(),
                    role: Some("archive".to_string()),
                },
            ],
        )
        .await
        .unwrap();
        crate::storage::mailboxes::set_server_exists(&pool, id, "INBOX", 2)
            .await
            .unwrap();
        crate::storage::mailboxes::set_server_exists(&pool, id, "Archive", 5000)
            .await
            .unwrap();
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[
                header(1, "A", "2026-07-01T00:00:00Z", true),
                header(2, "B", "2026-07-02T00:00:00Z", true),
            ],
        )
        .await
        .unwrap();
        upsert_headers(
            &pool,
            id,
            "Archive",
            &[header(1, "Old", "2026-07-03T00:00:00Z", true)],
        )
        .await
        .unwrap();

        // Viewing the fully-mirrored INBOX still reports the account-wide
        // backfill (Archive is far from done).
        let status = view_status(&pool, Some(id), "INBOX", false).await.unwrap();

        assert_eq!(status.list_rows, 2);
        assert_eq!(status.cached, 3);
        assert_eq!(status.server_total, Some(5002));
    }

    #[tokio::test]
    async fn view_status_reports_the_servers_total_once_synced() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        crate::storage::mailboxes::replace(
            &pool,
            id,
            &[crate::storage::mailboxes::DiscoveredMailbox {
                name: "INBOX".to_string(),
                role: Some("inbox".to_string()),
            }],
        )
        .await
        .unwrap();
        crate::storage::mailboxes::set_server_exists(&pool, id, "INBOX", 9999)
            .await
            .unwrap();
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[header(1, "A", "2026-07-01T00:00:00Z", true)],
        )
        .await
        .unwrap();

        let status = view_status(&pool, Some(id), "INBOX", false).await.unwrap();

        assert_eq!(status.cached, 1);
        assert_eq!(status.server_total, Some(9999));
    }

    #[tokio::test]
    async fn view_status_counts_each_conversation_once_when_threaded() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[
                threaded(1, "a@x", "", &[]),
                threaded(2, "b@x", "a@x", &["a@x"]),
                threaded(3, "solo@x", "", &[]),
            ],
        )
        .await
        .unwrap();

        let threaded_status = view_status(&pool, Some(id), "INBOX", true).await.unwrap();
        assert_eq!(threaded_status.list_rows, 2);
        assert_eq!(threaded_status.cached, 3);

        let flat_status = view_status(&pool, Some(id), "INBOX", false).await.unwrap();
        assert_eq!(flat_status.list_rows, 3);
    }

    #[tokio::test]
    async fn view_status_spans_all_accounts_in_the_unified_view() {
        let pool = test_pool().await;
        let first = account(&pool, "Personal").await;
        let second = account(&pool, "Work").await;
        for id in [first, second] {
            crate::storage::mailboxes::replace(
                &pool,
                id,
                &[crate::storage::mailboxes::DiscoveredMailbox {
                    name: "INBOX".to_string(),
                    role: Some("inbox".to_string()),
                }],
            )
            .await
            .unwrap();
            upsert_headers(
                &pool,
                id,
                "INBOX",
                &[header(1, "Hi", "2026-07-01T00:00:00Z", false)],
            )
            .await
            .unwrap();
        }
        crate::storage::mailboxes::set_server_exists(&pool, first, "INBOX", 10)
            .await
            .unwrap();
        crate::storage::mailboxes::set_server_exists(&pool, second, "INBOX", 5)
            .await
            .unwrap();

        let status = view_status(&pool, None, "INBOX", false).await.unwrap();

        assert_eq!(status.cached, 2);
        assert_eq!(status.unread, 2);
        assert_eq!(status.server_total, Some(15));
    }

    #[tokio::test]
    async fn uid_set_reflects_the_cache() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;

        assert!(uid_set(&pool, id, "INBOX").await.unwrap().is_empty());

        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[
                header(3, "A", "2026-07-01T00:00:00Z", false),
                header(9, "B", "2026-07-02T00:00:00Z", false),
            ],
        )
        .await
        .unwrap();

        assert_eq!(
            uid_set(&pool, id, "INBOX").await.unwrap(),
            std::collections::HashSet::from([3, 9])
        );
        // Other folders don't leak into the set.
        assert!(uid_set(&pool, id, "Archive").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn list_shows_only_the_requested_mailbox() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[header(1, "In inbox", "2026-07-01T00:00:00Z", false)],
        )
        .await
        .unwrap();
        upsert_headers(
            &pool,
            id,
            "Archive",
            &[header(1, "Archived", "2026-07-02T00:00:00Z", false)],
        )
        .await
        .unwrap();

        let inbox: Vec<String> = list(&pool, Some(id), "INBOX", None)
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.subject)
            .collect();
        assert_eq!(inbox, vec!["In inbox"]);

        let unified: Vec<String> = list(&pool, None, "Archive", None)
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.subject)
            .collect();
        assert_eq!(unified, vec!["Archived"]);
    }

    #[tokio::test]
    async fn set_body_with_nothing_parseable_still_counts_as_cached() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[header(1, "Weird", "2026-07-01T00:00:00Z", false)],
        )
        .await
        .unwrap();
        let row_id = list(&pool, Some(id), "INBOX", None).await.unwrap()[0].id;

        // e.g. an attachment-only message: the parser yields no text or html.
        set_body(&pool, row_id, None, None, "", &[], &[], None, None)
            .await
            .unwrap();

        // Without this, the prefetcher would re-download it on every sync.
        assert!(!has_missing_bodies(&pool, id).await.unwrap());
        assert_eq!(
            uids_missing_body(&pool, id, "INBOX", 10).await.unwrap(),
            Vec::<MissingBody>::new()
        );
    }

    #[tokio::test]
    async fn has_missing_bodies_spans_all_mailboxes() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        assert!(!has_missing_bodies(&pool, id).await.unwrap());

        upsert_headers(
            &pool,
            id,
            "Archive",
            &[header(1, "Old", "2026-07-01T00:00:00Z", false)],
        )
        .await
        .unwrap();
        assert!(has_missing_bodies(&pool, id).await.unwrap());

        let row_id = list(&pool, Some(id), "Archive", None).await.unwrap()[0].id;
        set_body(
            &pool,
            row_id,
            Some("text"),
            None,
            "text",
            &[],
            &[],
            None,
            None,
        )
        .await
        .unwrap();
        assert!(!has_missing_bodies(&pool, id).await.unwrap());
    }

    #[tokio::test]
    async fn missing_body_lists_newest_first_and_skips_cached() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[
                header(1, "Old", "2026-07-01T00:00:00Z", false),
                header(2, "Cached", "2026-07-02T00:00:00Z", false),
                header(3, "New", "2026-07-03T00:00:00Z", false),
            ],
        )
        .await
        .unwrap();
        let cached_id = list(&pool, Some(id), "INBOX", None)
            .await
            .unwrap()
            .iter()
            .find(|m| m.subject == "Cached")
            .unwrap()
            .id;
        set_body(
            &pool,
            cached_id,
            Some("text"),
            None,
            "text",
            &[],
            &[],
            None,
            None,
        )
        .await
        .unwrap();

        let missing = uids_missing_body(&pool, id, "INBOX", 10).await.unwrap();
        let uids: Vec<i64> = missing.iter().map(|m| m.uid).collect();
        assert_eq!(uids, vec![3, 1]);

        let limited = uids_missing_body(&pool, id, "INBOX", 1).await.unwrap();
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].uid, 3);
    }

    #[tokio::test]
    async fn prefetch_moves_past_bodies_it_has_decided_to_skip() {
        // The newest bodies were re-offered to the prefetcher on every pass
        // even after it had refused them for size, so a folder whose newest
        // 50 missing bodies were all large never got any further.
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[
                header(1, "Old", "2026-07-01T00:00:00Z", false),
                header(2, "Huge", "2026-07-02T00:00:00Z", false),
            ],
        )
        .await
        .unwrap();
        let huge = uids_missing_body(&pool, id, "INBOX", 1).await.unwrap()[0];
        assert_eq!(huge.uid, 2);

        skip_prefetch(&pool, huge.id).await.unwrap();

        let next = uids_missing_body(&pool, id, "INBOX", 1).await.unwrap();
        assert_eq!(next[0].uid, 1);
        let old_id = next[0].id;
        set_body(
            &pool,
            old_id,
            Some("text"),
            None,
            "text",
            &[],
            &[],
            None,
            None,
        )
        .await
        .unwrap();
        // Only the skipped one is left: nothing more to prefetch.
        assert!(!has_missing_bodies(&pool, id).await.unwrap());
    }

    async fn two_cached_html_bodies(pool: &SqlitePool) -> (i64, i64) {
        let id = account(pool, "Personal").await;
        upsert_headers(
            pool,
            id,
            "INBOX",
            &[
                header(1, "Old", "2026-07-01T00:00:00Z", true),
                header(2, "Fresh", "2026-07-02T00:00:00Z", true),
            ],
        )
        .await
        .unwrap();
        let rows = uids_missing_body(pool, id, "INBOX", 10).await.unwrap();
        let logo = InlineImage {
            content_id: "logo".to_string(),
            content_type: "image/png".to_string(),
            data: b"png".to_vec(),
        };
        for row in &rows {
            set_body(
                pool,
                row.id,
                Some("plain text"),
                Some("<p>html <img src=\"cid:logo\"></p>"),
                "plain text",
                std::slice::from_ref(&logo),
                &[],
                None,
                None,
            )
            .await
            .unwrap();
        }
        let row_of = |uid: i64| rows.iter().find(|r| r.uid == uid).unwrap().id;
        let (old, fresh) = (row_of(1), row_of(2));
        (old, fresh)
    }

    #[tokio::test]
    async fn html_not_touched_within_the_retention_is_dropped_text_kept() {
        let pool = test_pool().await;
        let (old, fresh) = two_cached_html_bodies(&pool).await;
        let now = 10_000_000;
        touch_html(&pool, old, now - 61 * 86_400).await.unwrap();
        touch_html(&pool, fresh, now - 59 * 86_400).await.unwrap();

        let dropped = drop_stale_html(&pool, now - 60 * 86_400).await.unwrap();

        assert_eq!(dropped, 1);
        let body = get_body(&pool, old).await.unwrap();
        assert_eq!(body.body_html, None);
        assert_eq!(body.body_text.as_deref(), Some("plain text"));
        assert!(body.html_dropped);
        // The cid images only ever served the HTML.
        assert!(images(&pool, old).await.unwrap().is_empty());
        let kept = get_body(&pool, fresh).await.unwrap();
        assert!(kept.body_html.is_some() && !kept.html_dropped);
        assert_eq!(images(&pool, fresh).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn storing_the_body_again_brings_the_html_back() {
        let pool = test_pool().await;
        let (old, _) = two_cached_html_bodies(&pool).await;
        touch_html(&pool, old, 0).await.unwrap();
        drop_stale_html(&pool, 1).await.unwrap();

        set_body(
            &pool,
            old,
            Some("t"),
            Some("<p>h</p>"),
            "t",
            &[],
            &[],
            None,
            None,
        )
        .await
        .unwrap();

        let body = get_body(&pool, old).await.unwrap();
        assert_eq!(body.body_html.as_deref(), Some("<p>h</p>"));
        assert!(!body.html_dropped);
        // A fresh download starts a fresh 60 days: nothing to drop yet.
        assert_eq!(drop_stale_html(&pool, 1).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn a_missing_body_whose_copy_has_one_is_flagged() {
        // Gmail files one message in INBOX, All Mail and every label; the
        // body of one copy is the body of all, so prefetching the others
        // downloaded and stored it again (a third of the cached rows were
        // such copies on a real account).
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[threaded(1, "m1@x", "", &[]), threaded(5, "", "", &[])],
        )
        .await
        .unwrap();
        upsert_headers(
            &pool,
            id,
            "All Mail",
            &[
                threaded(2, "m1@x", "", &[]),
                threaded(3, "m2@x", "", &[]),
                threaded(4, "", "", &[]),
            ],
        )
        .await
        .unwrap();
        for row in uids_missing_body(&pool, id, "INBOX", 10).await.unwrap() {
            set_body(
                &pool,
                row.id,
                Some("text"),
                None,
                "text",
                &[],
                &[],
                None,
                None,
            )
            .await
            .unwrap();
        }

        let missing = uids_missing_body(&pool, id, "All Mail", 10).await.unwrap();
        let flagged: Vec<(i64, bool)> = missing.iter().map(|m| (m.uid, m.copy_has_body)).collect();

        // uid 2 shares m1's Message-ID with the INBOX copy that has a body.
        // uid 4 has no Message-ID: it can never be matched, not even to
        // another id-less row (uid 5) that has a body.
        assert_eq!(flagged, vec![(4, false), (3, false), (2, true)]);
    }

    #[tokio::test]
    async fn a_whole_folder_can_leave_the_prefetch_queue() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "Spam",
            &[header(1, "Win", "2026-07-01T00:00:00Z", false)],
        )
        .await
        .unwrap();
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[header(2, "Hi", "2026-07-02T00:00:00Z", false)],
        )
        .await
        .unwrap();

        assert_eq!(
            skip_prefetch_in_mailbox(&pool, id, "Spam").await.unwrap(),
            1
        );

        assert!(uids_missing_body(&pool, id, "Spam", 10)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            uids_missing_body(&pool, id, "INBOX", 10)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn body_roundtrips_and_updates_the_snippet() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[header(1, "Hello", "2026-07-08T00:00:00Z", false)],
        )
        .await
        .unwrap();
        let message_id = list(&pool, Some(id), "INBOX", None).await.unwrap()[0].id;

        let before = get_body(&pool, message_id).await.unwrap();
        assert_eq!(before.body_text, None);
        assert_eq!(before.body_html, None);
        assert_eq!(before.mailbox, "INBOX");
        assert_eq!(before.uid, 1);

        set_body(
            &pool,
            message_id,
            Some("plain body"),
            Some("<p>html body</p>"),
            "plain body",
            &[],
            &[],
            None,
            None,
        )
        .await
        .unwrap();

        let after = get_body(&pool, message_id).await.unwrap();
        assert_eq!(after.body_text.as_deref(), Some("plain body"));
        assert_eq!(after.body_html.as_deref(), Some("<p>html body</p>"));
        // No auth verdicts came with this body — the cache says "unknown".
        assert_eq!(after.auth_results, None);
        let headers = list(&pool, Some(id), "INBOX", None).await.unwrap();
        assert_eq!(headers[0].snippet, "plain body");
    }

    #[tokio::test]
    async fn auth_verdicts_ride_the_body_cache_as_json() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[header(1, "Hello", "2026-07-08T00:00:00Z", false)],
        )
        .await
        .unwrap();
        let message_id = list(&pool, Some(id), "INBOX", None).await.unwrap()[0].id;

        let auth = AuthResults {
            spf: Some("pass".to_string()),
            dkim: None,
            dmarc: Some("fail".to_string()),
        };
        set_body(
            &pool,
            message_id,
            Some("t"),
            None,
            "t",
            &[],
            &[],
            Some(&auth),
            None,
        )
        .await
        .unwrap();

        let row = get_body(&pool, message_id).await.unwrap();
        let cached: AuthResults = serde_json::from_str(&row.auth_results.unwrap()).unwrap();
        assert_eq!(cached, auth);
    }

    #[tokio::test]
    async fn set_body_replaces_inline_images_and_delete_cascades() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[header(1, "Pics", "2026-07-08T00:00:00Z", false)],
        )
        .await
        .unwrap();
        let message_id = list(&pool, Some(id), "INBOX", None).await.unwrap()[0].id;

        let photo = InlineImage {
            content_id: "photo1".to_string(),
            content_type: "image/png".to_string(),
            data: b"\x89PNG".to_vec(),
        };
        set_body(
            &pool,
            message_id,
            None,
            Some("<img>"),
            "",
            &[photo],
            &[],
            None,
            None,
        )
        .await
        .unwrap();

        let stored = images(&pool, message_id).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].content_id, "photo1");
        assert_eq!(stored[0].content_type, "image/png");
        assert_eq!(stored[0].data, b"\x89PNG");

        // A re-fetched body replaces its images instead of stacking them.
        set_body(
            &pool,
            message_id,
            None,
            Some("<p>plain</p>"),
            "",
            &[],
            &[],
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(images(&pool, message_id).await.unwrap(), Vec::new());

        // And deleting the message must not strand image blobs.
        set_body(
            &pool,
            message_id,
            None,
            Some("<img>"),
            "",
            &[InlineImage {
                content_id: "photo2".to_string(),
                content_type: "image/jpeg".to_string(),
                data: b"JJ".to_vec(),
            }],
            &[],
            None,
            None,
        )
        .await
        .unwrap();
        delete_by_id(&pool, message_id).await.unwrap();
        let orphans: i64 = sqlx::query_scalar("SELECT count(*) FROM message_images")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(orphans, 0);
    }

    #[tokio::test]
    async fn set_body_keeps_the_calendar_part_until_a_refetch_finds_none() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[header(1, "Invite", "2026-07-08T00:00:00Z", false)],
        )
        .await
        .unwrap();
        let message_id = list(&pool, Some(id), "INBOX", None).await.unwrap()[0].id;
        assert_eq!(calendar(&pool, message_id).await.unwrap(), None);

        let store = |ics: Option<&'static str>| {
            let pool = pool.clone();
            async move {
                set_body(&pool, message_id, Some(""), None, "", &[], &[], None, ics)
                    .await
                    .unwrap();
            }
        };
        store(Some("BEGIN:VCALENDAR")).await;
        store(Some("BEGIN:VCALENDAR\nEND:VCALENDAR")).await;
        assert_eq!(
            calendar(&pool, message_id).await.unwrap().as_deref(),
            Some("BEGIN:VCALENDAR\nEND:VCALENDAR")
        );

        store(None).await;
        assert_eq!(calendar(&pool, message_id).await.unwrap(), None);

        // And it goes with its message.
        store(Some("BEGIN:VCALENDAR")).await;
        delete_by_id(&pool, message_id).await.unwrap();
        let orphans: i64 = sqlx::query_scalar("SELECT count(*) FROM message_calendars")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(orphans, 0);
    }

    #[tokio::test]
    async fn set_body_stores_attachment_metadata_and_marks_the_scan() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[header(1, "Files", "2026-07-08T00:00:00Z", false)],
        )
        .await
        .unwrap();
        let message_id = list(&pool, Some(id), "INBOX", None).await.unwrap()[0].id;

        // Cached before any body arrived: nothing scanned, nothing listed.
        assert!(
            !get_body(&pool, message_id)
                .await
                .unwrap()
                .attachments_scanned
        );
        assert_eq!(attachments(&pool, message_id).await.unwrap(), Vec::new());

        let pdf = AttachmentMeta {
            part_index: 2,
            filename: "report.pdf".to_string(),
            content_type: "application/pdf".to_string(),
            size: 1234,
        };
        set_body(
            &pool,
            message_id,
            Some("see file"),
            None,
            "see file",
            &[],
            &[pdf],
            None,
            None,
        )
        .await
        .unwrap();

        assert!(
            get_body(&pool, message_id)
                .await
                .unwrap()
                .attachments_scanned
        );
        let stored = attachments(&pool, message_id).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].message_id, message_id);
        assert_eq!(stored[0].part_index, 2);
        assert_eq!(stored[0].filename, "report.pdf");
        assert_eq!(stored[0].content_type, "application/pdf");
        assert_eq!(stored[0].size, 1234);

        // The row is addressable by id (what the save commands look up)…
        let by_id = attachment(&pool, stored[0].id).await.unwrap();
        assert_eq!(by_id.filename, "report.pdf");
        assert!(attachment(&pool, 9999).await.is_err());

        // …a re-fetched body replaces the list instead of stacking it…
        set_body(
            &pool,
            message_id,
            Some("see file"),
            None,
            "see file",
            &[],
            &[],
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(attachments(&pool, message_id).await.unwrap(), Vec::new());

        // …and a body with none still counts as scanned (no rescan loop).
        assert!(
            get_body(&pool, message_id)
                .await
                .unwrap()
                .attachments_scanned
        );
    }

    #[tokio::test]
    async fn attachment_names_cached_before_sanitizing_are_served_clean() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[header(1, "Files", "2026-07-08T00:00:00Z", false)],
        )
        .await
        .unwrap();
        let message_id = list(&pool, Some(id), "INBOX", None).await.unwrap()[0].id;
        // Rows written before parse-time sanitizing still hold the raw
        // sender-supplied name — the save dialog must never see it.
        sqlx::query(
            "INSERT INTO message_attachments
               (message_id, part_index, filename, content_type, size)
             VALUES (?, 0, '/Users/me/Library/LaunchAgents/x.plist', 'text/xml', 1)",
        )
        .bind(message_id)
        .execute(&pool)
        .await
        .unwrap();

        let listed = attachments(&pool, message_id).await.unwrap();
        assert_eq!(listed[0].filename, "_Users_me_Library_LaunchAgents_x.plist");
        let by_id = attachment(&pool, listed[0].id).await.unwrap();
        assert_eq!(by_id.filename, "_Users_me_Library_LaunchAgents_x.plist");
    }

    #[tokio::test]
    async fn deleting_a_message_cascades_its_attachments() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[header(1, "Files", "2026-07-08T00:00:00Z", false)],
        )
        .await
        .unwrap();
        let message_id = list(&pool, Some(id), "INBOX", None).await.unwrap()[0].id;
        let meta = AttachmentMeta {
            part_index: 0,
            filename: "a.zip".to_string(),
            content_type: "application/zip".to_string(),
            size: 10,
        };
        set_body(&pool, message_id, None, None, "", &[], &[meta], None, None)
            .await
            .unwrap();

        delete_by_id(&pool, message_id).await.unwrap();

        let orphans: i64 = sqlx::query_scalar("SELECT count(*) FROM message_attachments")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(orphans, 0);
    }

    #[tokio::test]
    async fn uid_flags_delete_and_set_read_roundtrip() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[
                header(1, "First", "2026-07-01T00:00:00Z", false),
                header(2, "Second", "2026-07-02T00:00:00Z", true),
            ],
        )
        .await
        .unwrap();

        let rows = uid_flags(&pool, id, "INBOX", 0).await.unwrap();
        let uids: Vec<i64> = rows.iter().map(|(_, uid, _)| *uid).collect();
        assert_eq!(uids, vec![1, 2]);

        let (first_id, _, first_read) = rows[0];
        assert!(!first_read);
        set_read(&pool, first_id, true).await.unwrap();
        assert!(uid_flags(&pool, id, "INBOX", 0).await.unwrap()[0].2);

        delete_by_id(&pool, first_id).await.unwrap();
        let remaining = uid_flags(&pool, id, "INBOX", 0).await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].1, 2);
    }

    #[tokio::test]
    async fn uid_flags_returns_only_the_window_from_min_uid() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[
                header(10, "Old", "2026-07-01T00:00:00Z", true),
                header(20, "Middle", "2026-07-02T00:00:00Z", true),
                header(30, "New", "2026-07-03T00:00:00Z", false),
            ],
        )
        .await
        .unwrap();

        let uids: Vec<i64> = uid_flags(&pool, id, "INBOX", 20)
            .await
            .unwrap()
            .iter()
            .map(|(_, uid, _)| *uid)
            .collect();
        assert_eq!(uids, vec![20, 30]);

        // The bound is inclusive at both ends of the range it describes.
        assert_eq!(uid_flags(&pool, id, "INBOX", 31).await.unwrap().len(), 0);
        assert_eq!(uid_flags(&pool, id, "INBOX", 0).await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn uid_flags_never_returns_provisional_draft_rows() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "Drafts",
            &[header(-1, "Unpushed draft", "2026-07-01T00:00:00Z", true)],
        )
        .await
        .unwrap();

        // A negative uid clears `uid >= min_uid` for any non-positive bound,
        // so the `uid > 0` guard is what keeps it out — reconciliation would
        // otherwise delete a draft that never reached the server.
        assert_eq!(uid_flags(&pool, id, "Drafts", 0).await.unwrap().len(), 0);
        assert_eq!(uid_flags(&pool, id, "Drafts", -5).await.unwrap().len(), 0);
    }

    #[tokio::test]
    async fn location_returns_server_coordinates() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "Archive",
            &[header(42, "Filed", "2026-07-01T00:00:00Z", false)],
        )
        .await
        .unwrap();
        let message_id = list(&pool, Some(id), "Archive", None).await.unwrap()[0].id;

        let loc = location(&pool, message_id).await.unwrap();
        assert_eq!(loc.account_id, id);
        assert_eq!(loc.mailbox, "Archive");
        assert_eq!(loc.uid, 42);

        assert!(location(&pool, 9999).await.is_err());
    }

    #[tokio::test]
    async fn header_returns_the_row_itself_wherever_it_is_filed() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        seed_roles(&pool, id).await;
        // why Trash: a reply can start from any folder, flat views included
        // — the lookup must not depend on what the conversation view shows.
        upsert_headers(
            &pool,
            id,
            "Trash",
            &[header(5, "Binned", "2026-07-01T00:00:00Z", true)],
        )
        .await
        .unwrap();
        let message_id = list(&pool, Some(id), "Trash", None).await.unwrap()[0].id;

        let found = super::header(&pool, message_id).await.unwrap();
        assert_eq!(found.id, message_id);
        assert_eq!(found.mailbox, "Trash");
        assert_eq!(found.subject, "Binned");
        assert_eq!(found.from, "Alice <alice@example.com>");
        assert_eq!(found.cc, "Cara <cara@example.com>");

        assert!(super::header(&pool, 9999).await.is_err());
    }

    #[tokio::test]
    async fn backfill_rewrites_only_url_snippets_and_is_idempotent() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[
                header(1, "Freelo", "2026-07-01T00:00:00Z", false),
                header(2, "Clean", "2026-07-02T00:00:00Z", false),
                header(3, "NoBody", "2026-07-03T00:00:00Z", false),
            ],
        )
        .await
        .unwrap();
        let rows = list(&pool, Some(id), "INBOX", None).await.unwrap();
        let stale = rows.iter().find(|m| m.subject == "Freelo").unwrap().id;
        let clean = rows.iter().find(|m| m.subject == "Clean").unwrap().id;

        // Simulate a body cached by the OLD build: snippet still holds the URL.
        let body = "<https://app.freelo.io/dashboard/?utm_source=x> Assigned you to a task";
        sqlx::query("UPDATE messages SET body_text = ?, snippet = ? WHERE id = ?")
            .bind(body)
            .bind(body) // old snippet == raw body prefix, URL and all
            .bind(stale)
            .execute(&pool)
            .await
            .unwrap();
        // A row whose snippet has no URL must be left untouched.
        set_body(
            &pool,
            clean,
            Some("Just prose here"),
            None,
            "Just prose here",
            &[],
            &[],
            None,
            None,
        )
        .await
        .unwrap();

        let fixed = backfill_url_snippets(&pool).await.unwrap();
        assert_eq!(fixed, 1);

        let after = list(&pool, Some(id), "INBOX", None).await.unwrap();
        let snip = |subject: &str| {
            after
                .iter()
                .find(|m| m.subject == subject)
                .unwrap()
                .snippet
                .clone()
        };
        assert_eq!(snip("Freelo"), "Assigned you to a task");
        assert_eq!(snip("Clean"), "Just prose here");
        // The body-less row was never a candidate (body_text IS NULL).
        assert_eq!(snip("NoBody"), "snippet of NoBody");

        // Second run finds nothing left to fix.
        assert_eq!(backfill_url_snippets(&pool).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn backfill_recomputes_snippets_carrying_entity_padding() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[
                header(1, "Bistro", "2026-07-01T00:00:00Z", false),
                header(2, "Clean", "2026-07-02T00:00:00Z", false),
            ],
        )
        .await
        .unwrap();
        let rows = list(&pool, Some(id), "INBOX", None).await.unwrap();
        let stale = rows.iter().find(|m| m.subject == "Bistro").unwrap().id;
        let clean = rows.iter().find(|m| m.subject == "Clean").unwrap().id;

        // Simulate a body cached by the OLD build: snippet kept the literal
        // "&zwnj;" padding the parser now strips.
        let body = "Bistro.sk\n&zwnj; &zwnj; &zwnj;\nVeľké finále je tu";
        sqlx::query("UPDATE messages SET body_text = ?, snippet = ? WHERE id = ?")
            .bind(body)
            .bind("Bistro.sk &zwnj; &zwnj; &zwnj; Veľké finále je tu")
            .bind(stale)
            .execute(&pool)
            .await
            .unwrap();
        // A row without padding must be left untouched.
        set_body(
            &pool,
            clean,
            Some("Just prose here"),
            None,
            "Just prose here",
            &[],
            &[],
            None,
            None,
        )
        .await
        .unwrap();

        let fixed = backfill_entity_snippets(&pool).await.unwrap();
        assert_eq!(fixed, 1);

        let after = list(&pool, Some(id), "INBOX", None).await.unwrap();
        let snip = |subject: &str| {
            after
                .iter()
                .find(|m| m.subject == subject)
                .unwrap()
                .snippet
                .clone()
        };
        assert_eq!(snip("Bistro"), "Bistro.sk Veľké finále je tu");
        assert_eq!(snip("Clean"), "Just prose here");

        // Second run finds nothing left to fix.
        assert_eq!(backfill_entity_snippets(&pool).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn clear_mailbox_removes_only_that_mailbox() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[header(1, "Inbox", "2026-07-01T00:00:00Z", false)],
        )
        .await
        .unwrap();
        upsert_headers(
            &pool,
            id,
            "Archive",
            &[header(1, "Archived", "2026-07-01T00:00:00Z", false)],
        )
        .await
        .unwrap();

        clear_mailbox(&pool, id, "INBOX").await.unwrap();

        assert!(list(&pool, Some(id), "INBOX", None)
            .await
            .unwrap()
            .is_empty());
        let remaining = list(&pool, Some(id), "Archive", None).await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].subject, "Archived");
    }

    #[tokio::test]
    async fn url_backfill_counts_only_rows_it_actually_changed() {
        let pool = test_pool().await;
        let id = account(&pool, "Personal").await;
        upsert_headers(
            &pool,
            id,
            "INBOX",
            &[
                header(1, "stale", "2026-07-01T00:00:00Z", false),
                header(2, "fine", "2026-07-02T00:00:00Z", false),
            ],
        )
        .await
        .unwrap();
        let rows = list(&pool, Some(id), "INBOX", None).await.unwrap();
        let (fine, stale) = (rows[0].id, rows[1].id);
        // An older build kept the raw URL in the snippet.
        let stale_body = "see https://example.com/x now";
        set_body(
            &pool,
            stale,
            Some(stale_body),
            None,
            stale_body,
            &[],
            &[],
            None,
            None,
        )
        .await
        .unwrap();
        // Matches the LIKE filter, but the snippet is already what the
        // current rules produce — it is only re-examined, never rewritten.
        let fine_body = "httpd restarted fine";
        set_body(
            &pool,
            fine,
            Some(fine_body),
            None,
            fine_body,
            &[],
            &[],
            None,
            None,
        )
        .await
        .unwrap();

        assert_eq!(backfill_url_snippets(&pool).await.unwrap(), 1);

        let rows = list(&pool, Some(id), "INBOX", None).await.unwrap();
        assert_eq!(rows[1].snippet, "see now");
        assert_eq!(rows[0].snippet, fine_body);
        // A second run finds the URL row corrected and the other unchanged.
        assert_eq!(backfill_url_snippets(&pool).await.unwrap(), 0);
    }
}
