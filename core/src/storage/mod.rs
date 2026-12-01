// NOTE: A `StorageError(String)` variant must be added to `AppError` in error.rs
// for this module to compile. Example:
//
//     #[error("Storage error: {0}")]
//     StorageError(String),

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::AppError;
use crate::models::Rating;

mod accounts;
pub use accounts::AccountRow;
mod consts;
pub mod content_queue;
mod drafts;
pub use drafts::CommentDraft;
mod fields;
pub use fields::WorkStat;
mod library;
pub mod library_query;
pub mod library_file;
mod schema_v26;
pub mod statistics;
mod subscriptions;
mod ao3_bookmarks_cache;
mod app_bookmarks_cache;
mod collections_cache;
mod fields_cache;
pub use fields_cache::FieldEntity;
mod series_cache;
mod state_cache;
mod tag_cache;
mod users;
pub use users::{UserProperty, UserRecord};
mod users_cache;
mod works;
mod works_cache;
mod works_search;

use ao3_bookmarks_cache::Ao3BookmarksCache;
use app_bookmarks_cache::AppBookmarksCache;
use collections_cache::CollectionsCache;
use fields_cache::FieldsCache;
use series_cache::SeriesCache;
use consts::*;
pub use subscriptions::FollowRow;
use state_cache::StateCache;
use tag_cache::TagCache;
use users_cache::UsersCache;
use works_cache::WorksCache;

/// Encrypted local storage backed by SQLCipher.
///
/// All Vec/enum fields are stored as JSON strings via serde_json.
/// ContentBlock trees are stored as JSON in the `chapters.content_json` column.
pub struct Storage {
    conn: Connection,
    /// Filesystem path of the database (None for in-memory test stores).
    /// Needed by the whole-file operations in library_file.rs (export a
    /// copy, swap the file underneath a live connection).
    path: Option<String>,
    /// The SQLCipher passphrase this connection was opened with, kept so
    /// the store can reopen itself after a file swap and key its own
    /// backups. Never leaves the process.
    passphrase: String,
    /// The tags table's in-memory mirror and single write authority — every
    /// post-open write to `tags` goes through its methods, which mutate map
    /// and database together (see tag_cache.rs for the invariant). A tag the
    /// library already knows (with its type) costs no SQL to re-encounter.
    tag_cache: TagCache,
    /// The works (+ work_tags/work_authors) mirror and single write
    /// authority — same contract as `tag_cache` (see works_cache.rs).
    /// Work reads and membership scans cost no SQL; tag names hydrate from
    /// `tag_cache` by id instead of a join.
    works_cache: WorksCache,
    /// The app_state (settings key→value) mirror and single write
    /// authority — same contract as the caches above (see state_cache.rs).
    /// Settings lookups cost no SQL.
    state_cache: StateCache,
    /// The app's own bookmark flags — same contract (see
    /// app_bookmarks_cache.rs).
    app_bookmarks: AppBookmarksCache,
    /// AO3 bookmark records, own and others' — same contract (see
    /// ao3_bookmarks_cache.rs).
    ao3_bookmarks: Ao3BookmarksCache,
    /// The source-specific field registry — same contract (see
    /// fields_cache.rs).
    fields_cache: FieldsCache,
    /// The collections (+ join tables) mirror — same contract
    /// (see collections_cache.rs). Tag names hydrate from `tag_cache`.
    collections_cache: CollectionsCache,
    /// The users + user_source_properties mirror — same contract (see users_cache.rs).
    users_cache: UsersCache,
    /// The series mirror — same contract (see series_cache.rs).
    series_cache: SeriesCache,
    /// `total_changes()` when the sync engine last accounted for the
    /// library's writes (see `changed_since_sync_mark`). Per connection:
    /// reset whenever the connection is (re)opened.
    sync_mark: u64,
}

/// A live write transaction from `Storage::begin_tx`. Commit consumes it;
/// dropping it uncommitted rolls the transaction back and resyncs the
/// in-memory caches so a discarded write can't leave them ahead of the
/// database.
pub struct TxGuard<'a> {
    tx: Option<rusqlite::Transaction<'a>>,
    storage: &'a Storage,
}

impl TxGuard<'_> {
    pub fn commit(mut self) -> Result<(), AppError> {
        let tx = self.tx.take().expect("TxGuard commit is take-once");
        tx.commit().map_err(|e| {
            // A failed commit rolled back server-side; put the caches back
            // on the table truth before surfacing the error.
            self.storage.resync_caches();
            map_sql(e)
        })
    }
}

impl Drop for TxGuard<'_> {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            drop(tx); // rusqlite's drop-without-commit is a rollback
            self.storage.resync_caches();
        }
    }
}

/// The owner key an AO3 bookmark record is filed under: the bookmarker's
/// username, lowercased (AO3 usernames are case-insensitive). "" is the
/// owner of records made while signed out.
pub fn owner_key_for(username: &str) -> String {
    username.trim().to_lowercase()
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn map_sql(e: rusqlite::Error) -> AppError {
    AppError::StorageError(e.to_string())
}

fn map_json(e: serde_json::Error) -> AppError {
    AppError::StorageError(e.to_string())
}

fn rating_to_str(r: &Rating) -> &'static str {
    match r {
        Rating::General => RATING_GENERAL,
        Rating::Teen => RATING_TEEN,
        Rating::Mature => RATING_MATURE,
        Rating::Explicit => RATING_EXPLICIT,
        Rating::NotRated => RATING_NOT_RATED,
    }
}

fn str_to_rating(s: &str) -> Rating {
    match s {
        RATING_GENERAL => Rating::General,
        RATING_TEEN => Rating::Teen,
        RATING_MATURE => Rating::Mature,
        RATING_EXPLICIT => Rating::Explicit,
        _ => Rating::NotRated,
    }
}

fn migration_failed(next: impl std::fmt::Display, e: impl std::fmt::Display) -> AppError {
    AppError::StorageError(format!("migration to v{next} failed: {e}"))
}

// ---------------------------------------------------------------------------
// Implementation
// ---------------------------------------------------------------------------

impl Storage {
    /// Open (or create) an encrypted database at the given filesystem path.
    pub fn open(path: &str, passphrase: &str) -> Result<Self, AppError> {
        let conn = Connection::open(path).map_err(map_sql)?;
        Self::configure(conn, Some(path.to_string()), passphrase)
    }

    /// Open an **in-memory** encrypted database — useful for tests.
    pub fn open_in_memory(passphrase: &str) -> Result<Self, AppError> {
        let conn = Connection::open_in_memory().map_err(map_sql)?;
        Self::configure(conn, None, passphrase)
    }

    fn configure(conn: Connection, path: Option<String>, passphrase: &str) -> Result<Self, AppError> {
        let conn = Self::prepare_connection(conn, passphrase)?;
        let mut storage = Self {
            conn,
            path,
            passphrase: passphrase.to_string(),
            tag_cache: TagCache::default(),
            works_cache: WorksCache::default(),
            state_cache: StateCache::default(),
            app_bookmarks: AppBookmarksCache::default(),
            ao3_bookmarks: Ao3BookmarksCache::default(),
            fields_cache: FieldsCache::default(),
            collections_cache: CollectionsCache::default(),
            users_cache: UsersCache::default(),
            series_cache: SeriesCache::default(),
            sync_mark: 0,
        };
        storage.migrate_and_load()?;
        // Migrations aren't library edits.
        storage.set_sync_mark();
        Ok(storage)
    }

    /// Key the connection and prove the key. SQLCipher only checks it on
    /// the first page read, so that read happens here and names the
    /// outcome: a rejected key surfaces as WrongPassphrase and nothing
    /// else does (a schema newer than this build, or a damaged file, is a
    /// different error and the unlock UI must not count it as a bad
    /// password).
    fn apply_key(conn: &Connection, passphrase: &str) -> Result<(), AppError> {
        if passphrase.is_empty() {
            return Ok(());
        }
        conn.pragma_update(None, "key", passphrase).map_err(map_sql)?;
        if let Err(e) = conn.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(())) {
            return Err(match e {
                rusqlite::Error::SqliteFailure(f, _)
                    if f.code == rusqlite::ErrorCode::NotADatabase => AppError::WrongPassphrase,
                other => map_sql(other),
            });
        }
        Ok(())
    }

    /// Whether `passphrase` opens the library file at `path`: the key
    /// check alone, on a throwaway connection — no migrations, caches or
    /// runtime. Err(WrongPassphrase) is a rejected key.
    pub fn check_passphrase(path: &str, passphrase: &str) -> Result<(), AppError> {
        let conn = Connection::open(path).map_err(map_sql)?;
        Self::apply_key(&conn, passphrase)
    }

    /// Key, pragmas, tracing, and SQL functions for a raw connection —
    /// everything a `Storage` connection needs before the schema is
    /// touched. Shared by open and by the post-swap reopen.
    fn prepare_connection(conn: Connection, passphrase: &str) -> Result<Connection, AppError> {
        Self::apply_key(&conn, passphrase)?;
        conn.pragma_update(None, "journal_mode", "WAL").map_err(map_sql)?;
        // WAL at synchronous=FULL flushes the WAL to disk on every commit.
        // NORMAL defers that to the checkpoint: a committed transaction
        // still survives an app crash (it is in the WAL file), and only an
        // OS crash or power loss can lose the last transactions — never
        // corrupt the file. Progress persists on a debounced scroll tick,
        // so FULL cost a disk flush per tick for no gain against the
        // failure mode that actually happens (the app dying).
        conn.pragma_update(None, "synchronous", "NORMAL").map_err(map_sql)?;
        conn.pragma_update(None, "temp_store", "MEMORY").map_err(map_sql)?;
        // SQLite leaves foreign key enforcement off by default; the join
        // tables (work_tags, collection_tags, collection_works) rely on
        // ON DELETE CASCADE to clean up when a work, collection, or tag
        // row is deleted.
        conn.pragma_update(None, "foreign_keys", "ON").map_err(map_sql)?;

        // Profile every statement this connection runs into the debug log
        // (tag "sql": statement text + duration) — migrations included.
        // See log_sql for when the expanded (values substituted) vs
        // placeholder form is logged. Recursion-safe: log rows go to the
        // logging module's own separate `.log` database connection, which
        // has no hook.
        conn.trace_v2(
            rusqlite::trace::TraceEventCodes::SQLITE_TRACE_PROFILE,
            Some(|event| {
                if let rusqlite::trace::TraceEvent::Profile(stmt, duration) = event {
                    crate::log_sql(&stmt.sql(), || stmt.expanded_sql(), duration);
                }
            }),
        );

        // SQL-visible Unicode lowercasing (SQLite's own lower() is
        // ASCII-only). The compiled library search leans on it so its
        // case-insensitive matching is byte-identical to the Rust-side
        // `contains_ci`/`sort_filtered` semantics it replaces.
        conn.create_scalar_function(
            "ao3_lower",
            1,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8
                | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
            |ctx| Ok(ctx.get::<String>(0)?.to_lowercase()),
        )
        .map_err(map_sql)?;
        // A text value read as an amount ("41k", "1,200"), NULL when it
        // is not one; lets a stat a source reports as text be searched
        // as the number it is.
        conn.create_scalar_function(
            "ao3_quantity",
            1,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8
                | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
            |ctx| Ok(ctx.get::<Option<String>>(0)?.as_deref().and_then(library_query::quantity)),
        )
        .map_err(map_sql)?;
        Ok(conn)
    }

    /// Bring the schema current and prime the in-memory caches (tags
    /// first — work and collection hydration resolve tag ids against it)
    /// before anything reads or harvests. Migrations are the one code
    /// path allowed to write these tables without the caches — they run
    /// before these loads.
    fn migrate_and_load(&self) -> Result<(), AppError> {
        self.migrate()?;
        self.tag_cache.load(&self.conn)?;
        self.works_cache.load(&self.conn)?;
        self.state_cache.load(&self.conn)?;
        self.series_cache.load(&self.conn)?;
        self.app_bookmarks.load(&self.conn)?;
        self.ao3_bookmarks.load(&self.conn)?;
        self.collections_cache.load(&self.conn)?;
        self.users_cache.load(&self.conn)?;
        self.fields_cache.load(&self.conn)?;
        // One-time: seed the tags table from works cached before it existed.
        let _ = self.backfill_tags();
        Ok(())
    }

    /// Current schema version (PRAGMA user_version). v1 is the pre-versioning
    /// baseline; every later version is one MIGRATIONS-ladder step. Bump this
    /// when adding a step to `migrate`.
    pub(crate) const SCHEMA_VERSION: u32 = 37;

    pub(crate) fn schema_version(&self) -> Result<u32, AppError> {
        self.conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(map_sql)
    }

    /// Bring the database to SCHEMA_VERSION. Each step runs in its own
    /// transaction with the `user_version` stamp, so a crash mid-migration
    /// rolls back cleanly and the next open resumes. Unlike the legacy
    /// `.ok()` era, a failed step aborts the open loudly — the app surfaces
    /// it instead of running against a half-migrated schema.
    fn migrate(&self) -> Result<(), AppError> {
        let mut version = self.schema_version()?;
        if version > Self::SCHEMA_VERSION {
            return Err(AppError::StorageError(format!(
                "database schema v{version} is newer than this app supports (v{}) — update the app",
                Self::SCHEMA_VERSION
            )));
        }
        if version == 0 {
            // v1 baseline: the entire pre-versioning schema, kept verbatim.
            // Idempotent by construction (CREATE IF NOT EXISTS + swallowed
            // duplicate-column ALTERs) — exactly what every install has run
            // on every open until now, so all legacy DBs land here
            // identically. Fresh DBs build the same baseline then walk the
            // ladder like everyone else: one code path, no fresh/upgraded
            // schema drift possible.
            let tx = self.conn.unchecked_transaction().map_err(map_sql)?;
            self.baseline_schema()?;
            tx.pragma_update(None, PRAGMA_USER_VERSION, 1).map_err(map_sql)?;
            tx.commit().map_err(map_sql)?;
            version = 1;
        }
        while version < Self::SCHEMA_VERSION {
            let next = version + 1;
            if next == 26 {
                self.run_v26()?;
                version = next;
                continue;
            }
            if next == 31 {
                self.run_v31()?;
                version = next;
                continue;
            }
            let tx = self.conn.unchecked_transaction().map_err(map_sql)?;
            let step = match next {
                2 => self.migrate_v2(),
                3 => self.migrate_v3(),
                4 => self.migrate_v4(),
                5 => self.migrate_v5(),
                6 => self.migrate_v6(),
                7 => self.migrate_v7(),
                8 => self.migrate_v8(),
                9 => self.migrate_v9(),
                10 => self.migrate_v10(),
                11 => self.migrate_v11(),
                12 => self.migrate_v12(),
                13 => self.migrate_v13(),
                14 => self.migrate_v14(),
                15 => self.migrate_v15(),
                16 => self.drop_abandoned_sync_bookkeeping(),
                17 => self.drop_abandoned_sync_bookkeeping(),
                // v18: databases stamped 16/17 under the unreleased row-sync
                // schema still carried its columns (the drop landed after
                // they were stamped); run the drop once more so every
                // library at 18 has one shape.
                18 => self.drop_abandoned_sync_bookkeeping(),
                19 => self.add_request_log_transport(),
                20 => self.add_works_finished(),
                21 => self.migrate_v21_follows(),
                22 => self.migrate_v22_comment_drafts(),
                23 => self.migrate_v23_chapter_comment_stamps(),
                24 => self.migrate_v24_follow_status(),
                25 => self.migrate_v25_image_url_keys(),
                26 => unreachable!("v26 runs through run_v26"),
                27 => self.migrate_v27_work_indexes(),
                28 => self.migrate_v28_chapter_char_len(),
                29 => self.migrate_v29_comment_rating(),
                30 => self.migrate_v30_user_extra(),
                32 => self.migrate_v32_merge_guest_rows(),
                33 => self.migrate_v33_work_reactions(),
                34 => self.migrate_v34_scribblehub_status_values(),
                35 => self.migrate_v35_work_status(),
                36 => self.migrate_v36_content_queue(),
                37 => self.migrate_v37_content_queue_span(),
                _ => Err(AppError::StorageError(format!("no migration defined for v{next}"))),
            };
            step.map_err(|e| migration_failed(next, e))?;
            tx.pragma_update(None, PRAGMA_USER_VERSION, next).map_err(map_sql)?;
            tx.commit()
                .map_err(|e| migration_failed(next, e))?;
            version = next;
        }
        Ok(())
    }

    /// v26 is a whole-schema rebuild (see schema_v26.rs): it needs the
    /// foreign-key pragma off, which SQLite only allows outside a
    /// transaction, and the library file snapshotted first so the user can
    /// go back (undo is restoring the snapshot — Phase 1 of the
    /// multi-source plan). The snapshot lands under Backups/ like every
    /// other replacement backup.
    fn run_v26(&self) -> Result<(), AppError> {
        self.snapshot_before_migration(26)?;
        self.conn.pragma_update(None, "foreign_keys", "OFF").map_err(map_sql)?;
        let result = (|| -> Result<(), AppError> {
            let tx = self.conn.unchecked_transaction().map_err(map_sql)?;
            self.migrate_v26().map_err(|e| migration_failed(26, e))?;
            tx.pragma_update(None, PRAGMA_USER_VERSION, 26).map_err(map_sql)?;
            tx.commit().map_err(|e| migration_failed(26, e))
        })();
        let fk = self.conn.pragma_update(None, "foreign_keys", "ON").map_err(map_sql);
        result.and(fk)
    }

    /// v31 rebuilds the users tables (design/users-model-plan.md): like
    /// v26 it needs the foreign-key pragma off — `comments.author_id`
    /// cascades on delete, and dropping the old table would otherwise
    /// delete every comment — and a snapshot of the library first.
    fn run_v31(&self) -> Result<(), AppError> {
        self.snapshot_before_migration(31)?;
        self.conn.pragma_update(None, "foreign_keys", "OFF").map_err(map_sql)?;
        let result = (|| -> Result<(), AppError> {
            let tx = self.conn.unchecked_transaction().map_err(map_sql)?;
            self.migrate_v31_users().map_err(|e| migration_failed(31, e))?;
            tx.pragma_update(None, PRAGMA_USER_VERSION, 31).map_err(map_sql)?;
            tx.commit().map_err(|e| migration_failed(31, e))
        })();
        let fk = self.conn.pragma_update(None, "foreign_keys", "ON").map_err(map_sql);
        result.and(fk)
    }

    /// v19 — `request_log.transport`: the Tor stream that carried the
    /// request (circuit id, exit/guard fingerprints, connect time, TLS
    /// first-byte offsets), so the request log viewer shows which exit a
    /// failure happened on. NULL off Tor. Fresh databases already get the
    /// column from the baseline CREATE, hence the existence guard.
    fn add_request_log_transport(&self) -> Result<(), AppError> {
        // A pre-versioning library that never ran a request-logging build
        // has no table at all; give it the current shape outright.
        let exists: bool = self.conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'request_log'",
                [], |r| r.get::<_, i64>(0),
            )
            .map_err(map_sql)? > 0;
        if !exists {
            self.conn.execute_batch(
                "CREATE TABLE request_log (
                    id          INTEGER PRIMARY KEY AUTOINCREMENT,
                    started_ms  INTEGER NOT NULL,
                    method      TEXT NOT NULL,
                    url         TEXT NOT NULL,
                    status      INTEGER NOT NULL,
                    duration_ms INTEGER NOT NULL,
                    req_bytes   INTEGER NOT NULL,
                    resp_bytes  INTEGER NOT NULL,
                    error       TEXT,
                    payload     TEXT,
                    transport   TEXT
                );",
            ).map_err(map_sql)?;
        } else if !self.column_exists("request_log", "transport")? {
            self.conn
                .execute("ALTER TABLE request_log ADD COLUMN transport TEXT", [])
                .map_err(map_sql)?;
        }
        Ok(())
    }

    /// v20 — `works.finished`: the user's manual "done reading" flag
    /// (0 by default, never derived from progress). Kept out of save_work
    /// like the other library-state columns.
    fn add_works_finished(&self) -> Result<(), AppError> {
        if !self.column_exists("works", "finished")? {
            self.conn
                .execute("ALTER TABLE works ADD COLUMN finished INTEGER NOT NULL DEFAULT 0", [])
                .map_err(map_sql)?;
        }
        Ok(())
    }

    /// v21 — follows drive What's New (2026-10):
    /// * `follows` replaces `followed_items` AND `subscription_snapshots`:
    ///   one row per followed target, carrying that target's check state
    ///   (1:1, so it lives on the row). `target_id` is NOCASE — AO3
    ///   usernames are case-insensitive, and the original spelling is kept
    ///   for URLs. Author follows stored as "Pseud (user)" bylines key on
    ///   the account username.
    /// * Every pre-v21 subscription becomes a follow (one-time: until now
    ///   every subscription was checked; this keeps that true).
    /// * `crawl_stamps`: the Refresh Works stamp, which describes a target's
    ///   cached works list rather than a follow (drill-ins crawl unfollowed
    ///   targets too).
    /// * `subscriptions` is rebuilt account-scoped. Pre-v21 rows can't be
    ///   attributed to an account, so they're dropped; the next load
    ///   refetches for whoever is signed in.
    /// * The check queue is cleared — its items name the old keys. An
    ///   interrupted census resumes from `census_state` on the next check.
    fn migrate_v21_follows(&self) -> Result<(), AppError> {
        // Every step tolerates a library that already has part of the v21
        // shape (tests rewind user_version over a current schema; a v1
        // baseline may predate some of the old tables).
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS follows (
                kind            TEXT NOT NULL,
                target_id       TEXT NOT NULL COLLATE NOCASE,
                name            TEXT NOT NULL,
                added_at        TEXT NOT NULL DEFAULT (datetime('now')),
                date_updated    TEXT,
                last_checked_at TEXT,
                total_works     INTEGER,
                last_census_at  TEXT,
                census_state    TEXT,
                PRIMARY KEY (kind, target_id)
             );
             CREATE TABLE IF NOT EXISTS crawl_stamps (
                kind       TEXT NOT NULL,
                target_id  TEXT NOT NULL COLLATE NOCASE,
                crawled_at TEXT NOT NULL,
                PRIMARY KEY (kind, target_id)
             );"
        ).map_err(map_sql)?;

        // Device follows first (they keep their add order), then every
        // subscription not already followed.
        if self.table_exists("followed_items")? {
            let followed: Vec<(String, String)> = {
                let mut stmt = self.conn
                    .prepare("SELECT kind, name FROM followed_items ORDER BY rowid")
                    .map_err(map_sql)?;
                let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(map_sql)?;
                rows.collect::<Result<_, _>>().map_err(map_sql)?
            };
            for (kind, name) in followed {
                let name = name.trim();
                let target = if kind == SUB_TYPE_AUTHOR {
                    crate::models::split_author_byline(name).0
                } else {
                    name.to_string()
                };
                if target.is_empty() {
                    continue;
                }
                self.conn.execute(
                    "INSERT OR IGNORE INTO follows (kind, target_id, name) VALUES (?1, ?2, ?3)",
                    rusqlite::params![kind, target, name],
                ).map_err(map_sql)?;
            }
            self.conn.execute_batch("DROP TABLE followed_items;").map_err(map_sql)?;
        }
        if self.table_exists("subscriptions")? && !self.column_exists("subscriptions", "account")? {
            self.conn.execute_batch(
                "INSERT OR IGNORE INTO follows (kind, target_id, name)
                     SELECT sub_type, sub_id, name FROM subscriptions;
                 DROP TABLE subscriptions;"
            ).map_err(map_sql)?;
        }
        if self.table_exists("subscription_snapshots")? {
            let has_last_checked = self.column_exists("subscription_snapshots", "last_checked_at")?;
            let has_crawled = self.column_exists("subscription_snapshots", "works_crawled_at")?;
            let last_checked = if has_last_checked { "s.last_checked_at" } else { "NULL" };
            // Check state onto the follow rows. On a case collision the most
            // recently checked snapshot wins.
            self.conn.execute_batch(&format!(
                "UPDATE follows SET
                     (date_updated, last_checked_at, total_works, last_census_at, census_state) =
                     (SELECT NULLIF(s.date_updated, ''), {last_checked}, s.total_works,
                             s.last_census_at, s.census_state
                      FROM subscription_snapshots s
                      WHERE s.sub_type = follows.kind
                        AND s.sub_id = follows.target_id COLLATE NOCASE
                      ORDER BY {last_checked} IS NULL, {last_checked} DESC
                      LIMIT 1)
                 WHERE EXISTS (SELECT 1 FROM subscription_snapshots s
                               WHERE s.sub_type = follows.kind
                                 AND s.sub_id = follows.target_id COLLATE NOCASE);"
            )).map_err(map_sql)?;
            if has_crawled {
                self.conn.execute_batch(
                    "INSERT OR REPLACE INTO crawl_stamps (kind, target_id, crawled_at)
                         SELECT sub_type, sub_id, works_crawled_at FROM subscription_snapshots
                         WHERE works_crawled_at IS NOT NULL AND works_crawled_at != ''
                         ORDER BY works_crawled_at;"
                ).map_err(map_sql)?;
            }
            self.conn.execute_batch("DROP TABLE subscription_snapshots;").map_err(map_sql)?;
        }
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS subscriptions (
                 account  TEXT NOT NULL COLLATE NOCASE,
                 sub_type TEXT NOT NULL,
                 sub_id   TEXT NOT NULL COLLATE NOCASE,
                 name     TEXT NOT NULL,
                 ao3_id   TEXT,
                 PRIMARY KEY (account, sub_type, sub_id)
             );
             UPDATE app_state SET value = '[]' WHERE key = 'subscription_check_queue';"
        ).map_err(map_sql)?;
        Ok(())
    }

    /// v22 — comments discussion panel (2026-10):
    /// * `comments` keeps the "on Chapter N" label, AO3's notice for a
    ///   bodiless comment (deleted/hidden), and the size of a cut-off
    ///   thread continuation, so cached reads render like live ones.
    /// * `comment_drafts`: one unposted draft per composer — an account's
    ///   whole-work or chapter comment box — with the reply target it was
    ///   aimed at (0 = top-level). Rows exist only while text does.
    fn migrate_v22_comment_drafts(&self) -> Result<(), AppError> {
        for (column, decl) in [
            ("chapter_label", "TEXT NOT NULL DEFAULT ''"),
            ("notice", "TEXT NOT NULL DEFAULT ''"),
            ("more_replies", "INTEGER NOT NULL DEFAULT 0"),
        ] {
            if !self.column_exists("comments", column)? {
                self.conn
                    .execute(&format!("ALTER TABLE comments ADD COLUMN {column} {decl}"), [])
                    .map_err(map_sql)?;
            }
        }
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS comment_drafts (
                account_id        TEXT    NOT NULL COLLATE NOCASE,
                work_id           INTEGER NOT NULL,
                chapter_id        INTEGER NOT NULL DEFAULT 0,
                parent_comment_id INTEGER NOT NULL DEFAULT 0,
                body              TEXT    NOT NULL,
                updated_at        TEXT    NOT NULL,
                PRIMARY KEY (account_id, work_id, chapter_id)
            );",
        ).map_err(map_sql)
    }

    /// v23 — comment-fetch stamps live on chapters (2026-10):
    /// * `chapters.comments_fetched_at`: epoch seconds of the last complete
    ///   fetch of that chapter's comments — by its own list, or by the
    ///   whole-work list, which is every chapter's comments. A stamped
    ///   chapter isn't fetched again unless the user asks.
    /// * A row whose `content_json` is `'[]'` is a stub: the chapter's text
    ///   was never fetched (or was purged) but the row keeps its id, title
    ///   and stamp. Readers fetch the text on open.
    /// * `comments.work_id` filled in for rows cached by a chapter fetch
    ///   (they were stored with 0), so the whole-work view sees them.
    fn migrate_v23_chapter_comment_stamps(&self) -> Result<(), AppError> {
        if !self.table_exists("chapters")? {
            return Ok(()); // minimal legacy fixtures only — the baseline makes it
        }
        if !self.column_exists("chapters", "comments_fetched_at")? {
            self.conn
                .execute("ALTER TABLE chapters ADD COLUMN comments_fetched_at INTEGER", [])
                .map_err(map_sql)?;
        }
        self.conn.execute(
            "UPDATE comments SET work_id = (
                 SELECT ch.work_id FROM chapters ch WHERE ch.chapter_id = comments.chapter_id LIMIT 1)
             WHERE work_id = 0 AND chapter_id > 0
               AND EXISTS (SELECT 1 FROM chapters ch WHERE ch.chapter_id = comments.chapter_id)",
            [],
        ).map_err(map_sql)?;
        Ok(())
    }

    /// v24 — `follows.status`: the What's New check's not-found counter.
    /// 0 = the last fetch succeeded; n > 0 = that many consecutive 404s;
    /// -1 = excluded from checks after reaching the user's limit. The
    /// follow itself stays.
    fn migrate_v24_follow_status(&self) -> Result<(), AppError> {
        if !self.column_exists("follows", "status")? {
            self.conn
                .execute("ALTER TABLE follows ADD COLUMN status INTEGER NOT NULL DEFAULT 0", [])
                .map_err(map_sql)?;
        }
        Ok(())
    }

    /// v25 — `image_cache` is keyed by image URL alone (`img:<absolute
    /// url>`) so any screen showing an image already fetched for another
    /// reuses it. Chapter images move off their `chimg:` prefix (a
    /// site-relative src resolves against AO3, matching `image_url_key`);
    /// a URL already present under the new key wins.
    fn migrate_v25_image_url_keys(&self) -> Result<(), AppError> {
        if !self.table_exists("image_cache")? {
            return Ok(());
        }
        self.conn
            .execute(
                "UPDATE OR IGNORE image_cache SET key = CASE
                     WHEN substr(key, 7, 1) = '/' THEN 'img:' || ?1 || substr(key, 7)
                     ELSE 'img:' || substr(key, 7)
                 END
                 WHERE key LIKE 'chimg:%'",
                [crate::source::ao3::BASE_URL],
            )
            .map_err(map_sql)?;
        self.conn
            .execute("DELETE FROM image_cache WHERE key LIKE 'chimg:%'", [])
            .map_err(map_sql)?;
        Ok(())
    }

    /// v27 — indexes on the work_id side of the join tables that had it
    /// second in their primary key (work_authors, reading_list_items) or
    /// unindexed (history): every save_work rewrote work_authors with a
    /// full scan, reading-list membership lookups scanned, and a work
    /// delete's cascades scanned all three.
    /// v28 — `chapters.char_len`: the chapter text's character count,
    /// written by save_chapter. Reading progress is a character offset,
    /// and reporting it as a fraction needed the whole chapter decoded —
    /// per in-progress work, at every launch. NULL on rows from before
    /// this version; `chapter_char_len` fills those in on first read.
    fn migrate_v28_chapter_char_len(&self) -> Result<(), AppError> {
        let has: u32 = self.conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('chapters') WHERE name = 'char_len'",
            [], |r| r.get(0),
        ).map_err(map_sql)?;
        if has == 0 {
            self.conn
                .execute("ALTER TABLE chapters ADD COLUMN char_len INTEGER", [])
                .map_err(map_sql)?;
        }
        Ok(())
    }

    /// v29 — `comments.rating`: the stars a review carries on a rated
    /// source (multi-source Area 12). NULL for plain comments.
    /// v31 (design/users-model-plan.md): `ao3_users` becomes `users`
    /// (identity only: source, source id, name, timestamps) plus
    /// `user_source_properties` (everything else, under the source's own
    /// property names, filed in the `fields` registry with entity "user");
    /// `work_authors` and `series_authors` link works and series to user
    /// rows by id. Row ids are preserved, so comments.author_id and the
    /// author follows keep pointing at the same people.
    fn migrate_v31_users(&self) -> Result<(), AppError> {
        let c = &self.conn;
        // Each step guards on the schema's shape, so a library partly in
        // the v31 shape (a resumed migration, or a test that rewinds the
        // version over a current schema) rebuilds only what is missing.
        // fields: add the entity dimension (rebuild — the unique key changes).
        if !self.column_exists("fields", "entity")? {
        c.execute_batch(
            "CREATE TABLE fields_v31 (
                id            INTEGER PRIMARY KEY AUTOINCREMENT,
                source        TEXT NOT NULL,
                entity        TEXT NOT NULL DEFAULT 'work' CHECK (entity IN ('work', 'user')),
                key           TEXT NOT NULL,
                label         TEXT NOT NULL,
                value_type    TEXT NOT NULL CHECK (value_type IN ('num', 'text')),
                display_order INTEGER NOT NULL DEFAULT 0,
                UNIQUE (source, entity, key)
             );
             INSERT INTO fields_v31 (id, source, entity, key, label, value_type, display_order)
                 SELECT id, source, 'work', key, label, value_type, display_order FROM fields;
             DROP TABLE fields;
             ALTER TABLE fields_v31 RENAME TO fields;",
        ).map_err(|e| AppError::StorageError(format!("v31 fields rebuild: {e}")))?;
        }

        // Two test-only shapes can carry both tables: a re-run over a
        // current schema recreates an empty `ao3_users` on the way back up
        // (the stray is dropped), and a legacy fixture laid over a current
        // schema leaves an empty v31 `users` beside a populated `ao3_users`
        // (the legacy table is the authority and the v31 tables are
        // rebuilt). A real library only ever has one of them.
        let legacy = self.table_exists("ao3_users")?;
        let modern = self.column_exists("users", "source_id")?;
        let legacy_rows: i64 = if legacy {
            c.query_row("SELECT COUNT(*) FROM ao3_users", [], |r| r.get(0)).map_err(map_sql)?
        } else { 0 };
        if legacy && modern && legacy_rows == 0 {
            c.execute_batch("DROP TABLE ao3_users;")
                .map_err(|e| AppError::StorageError(format!("v31 stray ao3_users: {e}")))?;
        } else if legacy {
        if modern {
            c.execute_batch(
                "DROP TRIGGER IF EXISTS follows_cascade_user;
                 DROP TABLE IF EXISTS user_source_properties;
                 DROP TABLE users;",
            ).map_err(|e| AppError::StorageError(format!("v31 stale users tables: {e}")))?;
        }
        // users: identity rows, same ids as ao3_users. The rename first
        // carries every reference (comments FK, follow triggers) over to
        // the new name; the rebuild then narrows the columns.
        c.execute_batch(
            "ALTER TABLE ao3_users RENAME TO users;
             CREATE TABLE users_v31 (
                id         INTEGER PRIMARY KEY AUTOINCREMENT,
                source     TEXT NOT NULL,
                source_id  TEXT NOT NULL COLLATE NOCASE,
                username   TEXT NOT NULL,
                created_at TEXT NOT NULL DEFAULT (datetime('now')),
                updated_at TEXT NOT NULL DEFAULT (datetime('now')),
                UNIQUE (source, source_id)
             );
             INSERT INTO users_v31 (id, source, source_id, username, created_at, updated_at)
                 SELECT id, source, external_id, username, updated_at, updated_at FROM users;
             CREATE TABLE user_source_properties (
                id             INTEGER PRIMARY KEY AUTOINCREMENT,
                user_id        INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                field_id       INTEGER NOT NULL REFERENCES fields(id) ON DELETE CASCADE,
                property_name  TEXT NOT NULL,
                property_value TEXT NOT NULL,
                created_at     TEXT NOT NULL DEFAULT (datetime('now')),
                updated_at     TEXT NOT NULL DEFAULT (datetime('now')),
                UNIQUE (user_id, field_id)
             );
             CREATE INDEX idx_user_props_user ON user_source_properties (user_id);",
        ).map_err(|e| AppError::StorageError(format!("v31 users copy: {e}")))?;

        // Old columns → properties under each source's own names. The
        // registry rows come first so every property has its field.
        let props: [(&str, &str, &str, &str); 18] = [
            // (old column expression, ao3 name, label, type)
            ("url", "profile_url", "Profile", "text"),
            ("avatar_url", "avatar_url", "Icon", "text"),
            ("numeric_id", "numeric_id", "User id", "text"),
            ("joined", "joined", "Joined", "text"),
            ("location", "location", "Location", "text"),
            ("birthday", "birthday", "Birthday", "text"),
            ("CASE WHEN pseuds_json = '[]' THEN '' ELSE pseuds_json END", "pseuds", "Pseuds", "text"),
            ("CASE WHEN bio_json = '[]' THEN '' ELSE bio_json END", "bio", "Bio", "text"),
            ("CASE WHEN works_count = 0 THEN '' ELSE CAST(works_count AS TEXT) END", "works", "Works", "num"),
            ("CASE WHEN series_count = 0 THEN '' ELSE CAST(series_count AS TEXT) END", "series", "Series", "num"),
            ("CASE WHEN bookmarks_count = 0 THEN '' ELSE CAST(bookmarks_count AS TEXT) END", "bookmarks", "Bookmarks", "num"),
            ("CASE WHEN collections_count = 0 THEN '' ELSE CAST(collections_count AS TEXT) END", "collections", "Collections", "num"),
            ("CASE WHEN gifts_count = 0 THEN '' ELSE CAST(gifts_count AS TEXT) END", "gifts", "Gifts", "num"),
            ("CASE WHEN is_blocked = 0 THEN '' ELSE '1' END", "blocked", "Blocked", "text"),
            ("block_ao3_id", "block_record_id", "block_record_id", "text"),
            ("CASE WHEN is_muted = 0 THEN '' ELSE '1' END", "muted", "Muted", "text"),
            ("mute_ao3_id", "mute_record_id", "mute_record_id", "text"),
            ("profile_fetched_at", "profile_fetched_at", "profile_fetched_at", "text"),
        ];
        // A profile count of zero was "unknown" before v30 for a never-
        // fetched row and a real zero after a fetch; only fetched rows keep
        // their zeros as values.
        for (expr, name, label, value_type) in props {
            let fetched_only = matches!(name, "works" | "series" | "bookmarks" | "collections" | "gifts");
            let expr = if fetched_only {
                expr.replace("THEN '' ELSE", "AND profile_fetched_at = '' THEN '' ELSE")
            } else { expr.to_string() };
            c.execute(
                "INSERT OR IGNORE INTO fields (source, entity, key, label, value_type, display_order)
                 VALUES ('ao3', 'user', ?1, ?2, ?3, 0)",
                params![name, label, value_type],
            ).map_err(map_sql)?;
            c.execute(
                &format!(
                    "INSERT INTO user_source_properties (user_id, field_id, property_name, property_value, created_at, updated_at)
                     SELECT u.id, f.id, ?1, {expr}, u.updated_at, u.updated_at
                     FROM users u JOIN fields f ON f.source = u.source AND f.entity = 'user' AND f.key = ?1
                     WHERE u.source = 'ao3' AND ({expr}) <> ''"
                ),
                params![name],
            ).map_err(map_sql)?;
        }
        // Second-source rows (ScribbleHub authors recorded by the
        // uncommitted 9a build) carry the same columns; their names differ.
        for (expr, name, label, value_type) in [
            ("url", "profile_url", "Profile", "text"),
            ("avatar_url", "avatar", "Avatar", "text"),
            ("joined", "joined", "Joined", "text"),
            ("location", "location", "Location", "text"),
            ("CASE WHEN bio_json = '[]' THEN '' ELSE bio_json END", "about", "About", "text"),
            ("CASE WHEN works_count = 0 THEN '' ELSE CAST(works_count AS TEXT) END", "series", "Series", "num"),
            ("profile_fetched_at", "profile_fetched_at", "profile_fetched_at", "text"),
        ] {
            c.execute(
                "INSERT OR IGNORE INTO fields (source, entity, key, label, value_type, display_order)
                 SELECT DISTINCT source, 'user', ?1, ?2, ?3, 0 FROM users WHERE source <> 'ao3'",
                params![name, label, value_type],
            ).map_err(map_sql)?;
            c.execute(
                &format!(
                    "INSERT INTO user_source_properties (user_id, field_id, property_name, property_value, created_at, updated_at)
                     SELECT u.id, f.id, ?1, {expr}, u.updated_at, u.updated_at
                     FROM users u JOIN fields f ON f.source = u.source AND f.entity = 'user' AND f.key = ?1
                     WHERE u.source <> 'ao3' AND ({expr}) <> ''"
                ),
                params![name],
            ).map_err(map_sql)?;
        }

        // Swap in the narrow identity table. The triggers that name the
        // table go first (a trigger naming a missing table fails the
        // schema re-parse the rename performs) and come back after.
        c.execute_batch(
            "DROP TRIGGER IF EXISTS follows_target_exists_ins;
             DROP TRIGGER IF EXISTS crawl_stamps_target_exists_ins;
             DROP TRIGGER IF EXISTS follows_cascade_user;
             DROP TABLE users;
             ALTER TABLE users_v31 RENAME TO users;
             CREATE INDEX idx_users_username ON users (username COLLATE NOCASE);
             CREATE TRIGGER follows_target_exists_ins BEFORE INSERT ON follows BEGIN
                SELECT RAISE(ABORT, 'follow target missing') WHERE NOT EXISTS (
                    SELECT 1 FROM works  WHERE NEW.kind = 'work'   AND id = NEW.target_id
                    UNION ALL
                    SELECT 1 FROM series WHERE NEW.kind = 'series' AND id = NEW.target_id
                    UNION ALL
                    SELECT 1 FROM users  WHERE NEW.kind = 'author' AND id = NEW.target_id
                    UNION ALL
                    SELECT 1 FROM tags   WHERE NEW.kind = 'fandom' AND id = NEW.target_id);
             END;
             CREATE TRIGGER crawl_stamps_target_exists_ins BEFORE INSERT ON crawl_stamps BEGIN
                SELECT RAISE(ABORT, 'crawl stamp target missing') WHERE NOT EXISTS (
                    SELECT 1 FROM series WHERE NEW.kind = 'series' AND id = NEW.target_id
                    UNION ALL
                    SELECT 1 FROM users  WHERE NEW.kind = 'author' AND id = NEW.target_id);
             END;
             CREATE TRIGGER follows_cascade_user AFTER DELETE ON users BEGIN
                DELETE FROM follows WHERE kind = 'author' AND target_id = OLD.id;
                DELETE FROM crawl_stamps WHERE kind = 'author' AND target_id = OLD.id;
             END;",
        ).map_err(|e| AppError::StorageError(format!("v31 identity swap: {e}")))?;
        }


        if !self.column_exists("work_authors", "user_id")? {
        // Authorship links by user row. AO3 bylines resolve to account rows
        // (created when the name was never recorded); another source's
        // links are rebuilt on the next fetch of the work.
        c.execute_batch(
            "DROP TABLE IF EXISTS work_authors_v31;
             DROP TABLE IF EXISTS series_authors;
             CREATE TABLE work_authors_v31 (
                id         INTEGER PRIMARY KEY AUTOINCREMENT,
                work_id    INTEGER NOT NULL REFERENCES works(id) ON DELETE CASCADE,
                user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                position   INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL DEFAULT (datetime('now')),
                updated_at TEXT NOT NULL DEFAULT (datetime('now')),
                UNIQUE (work_id, user_id)
             );
             CREATE TABLE series_authors (
                id         INTEGER PRIMARY KEY AUTOINCREMENT,
                series_id  INTEGER NOT NULL REFERENCES series(id) ON DELETE CASCADE,
                user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                position   INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL DEFAULT (datetime('now')),
                updated_at TEXT NOT NULL DEFAULT (datetime('now')),
                UNIQUE (series_id, user_id)
             );",
        ).map_err(|e| AppError::StorageError(format!("v31 author link tables: {e}")))?;
        self.v31_link_ao3_authors("works", "work_authors_v31", "work_id")?;
        self.v31_link_ao3_authors("series", "series_authors", "series_id")?;
        c.execute_batch(
            "DROP TABLE work_authors;
             ALTER TABLE work_authors_v31 RENAME TO work_authors;
             CREATE INDEX idx_work_authors_work ON work_authors (work_id);
             CREATE INDEX idx_work_authors_user ON work_authors (user_id);
             CREATE INDEX idx_series_authors_series ON series_authors (series_id);
             CREATE INDEX idx_series_authors_user ON series_authors (user_id);",
        ).map_err(|e| AppError::StorageError(format!("v31 author link indexes: {e}")))?;
        }

        Ok(())
    }

    /// v31 helper: for every AO3 row of `owner_table`, link each byline in
    /// `authors_json` to its AO3 account row (created when unknown).
    fn v31_link_ao3_authors(&self, owner_table: &str, link_table: &str, owner_col: &str) -> Result<(), AppError> {
        let rows: Vec<(i64, String)> = {
            let mut stmt = self.conn.prepare(&format!(
                "SELECT id, authors_json FROM {owner_table} WHERE source = 'ao3'")).map_err(map_sql)?;
            let it = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(map_sql)?;
            it.filter_map(Result::ok).collect()
        };
        let now = crate::timefmt::now_utc_datetime();
        let mut find = self.conn.prepare(
            "SELECT id FROM users WHERE source = 'ao3' AND source_id = ?1").map_err(map_sql)?;
        let mut create = self.conn.prepare(
            "INSERT INTO users (source, source_id, username, created_at, updated_at) VALUES ('ao3', ?1, ?1, ?2, ?2)")
            .map_err(map_sql)?;
        let mut link = self.conn.prepare(&format!(
            "INSERT OR IGNORE INTO {link_table} ({owner_col}, user_id, position, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)")).map_err(map_sql)?;
        for (owner, authors_json) in rows {
            let authors: Vec<String> = serde_json::from_str(&authors_json).unwrap_or_default();
            for (i, byline) in authors.iter().enumerate() {
                let (account, _) = crate::models::split_author_byline(byline);
                if account.is_empty() { continue }
                let id: i64 = match find.query_row(params![account], |r| r.get(0)) {
                    Ok(id) => id,
                    Err(rusqlite::Error::QueryReturnedNoRows) => {
                        create.execute(params![account, now]).map_err(map_sql)?;
                        self.conn.last_insert_rowid()
                    }
                    Err(e) => return Err(map_sql(e)),
                };
                link.execute(params![owner, id, i as i64, now]).map_err(map_sql)?;
            }
        }
        Ok(())
    }

    /// v32: second-source commenters were minted as `guest:<source>:<id>`
    /// rows even when the page gave their profile id, so a person seen as
    /// a commenter and as an author had two rows. Fold each such row into
    /// the real `(source, id)` row — comments, authorship, follows and
    /// crawl stamps follow it — or, when no real row exists, rekey it.
    /// Pure guests (no profile id) are untouched.
    /// v33: the reader's own star rating per work (design/source-controls-
    /// plan.md). Kudos stay in `kudos_given`; this holds a value a source
    /// lets the reader set and clear.
    /// v34: ScribbleHub's `status` stat back into its range. The site has
    /// three story statuses — Ongoing, Completed, Hiatus (its own finder's
    /// choices, and the word that leads the series page's status line).
    /// Before the parser kept only that word, a running or paused story
    /// was stored with the whole line ("Ongoing - Updated Nov 9, 2026").
    /// Each value becomes the status it starts with, in the site's
    /// spelling; a value that starts with none of the three is not a
    /// status and its row is dropped (the next refresh writes the real
    /// one). One-time data fix; no table changes shape.
    fn migrate_v34_scribblehub_status_values(&self) -> Result<(), AppError> {
        if !self.table_exists("work_stats")? || !self.table_exists("fields")? {
            return Ok(());
        }
        const STATUS_ROWS: &str =
            "field_id IN (SELECT id FROM fields WHERE source = 'scribblehub' AND key = 'status')";
        self.conn.execute_batch(&format!(
            "UPDATE work_stats SET text_value = CASE
                 WHEN lower(ltrim(text_value)) LIKE 'ongoing%'   THEN 'Ongoing'
                 WHEN lower(ltrim(text_value)) LIKE 'completed%' THEN 'Completed'
                 WHEN lower(ltrim(text_value)) LIKE 'hiatus%'    THEN 'Hiatus'
                 ELSE text_value END
             WHERE {STATUS_ROWS} AND text_value IS NOT NULL;
             DELETE FROM work_stats
             WHERE {STATUS_ROWS}
               AND (text_value IS NULL OR text_value NOT IN ('Ongoing', 'Completed', 'Hiatus'));"
        )).map_err(map_sql)
    }

    /// v35: `works.status` — the work's status in its source's own terms,
    /// set by the adapter from here on. Existing rows are filled the way
    /// the adapters would: AO3 from its completeness, ScribbleHub from
    /// the `status` stat its series page stored (or "Completed" where
    /// only a listing's finished mark is known). Other sources state none.
    fn migrate_v35_work_status(&self) -> Result<(), AppError> {
        if !self.table_exists("works")? || self.column_exists("works", "status")? {
            return Ok(());
        }
        self.conn.execute_batch(
            "ALTER TABLE works ADD COLUMN status TEXT NOT NULL DEFAULT '';
             UPDATE works SET status = CASE WHEN complete <> 0 THEN 'Complete' ELSE 'Ongoing' END
             WHERE source = 'ao3' AND stub = 0;"
        ).map_err(map_sql)?;
        if self.table_exists("work_stats")? && self.table_exists("fields")? {
            self.conn.execute_batch(
                "UPDATE works SET status = COALESCE(
                     (SELECT ws.text_value FROM work_stats ws JOIN fields f ON f.id = ws.field_id
                      WHERE ws.work_id = works.id AND f.source = 'scribblehub' AND f.key = 'status'),
                     CASE WHEN complete <> 0 THEN 'Completed' ELSE '' END)
                 WHERE source = 'scribblehub' AND stub = 0;"
            ).map_err(map_sql)?;
        }
        Ok(())
    }

    /// v36: `content_queue` — works whose full text is still to be
    /// fetched by the background worker (see `content_queue.rs`). Starts
    /// empty: only works added or changed from here on are queued.
    fn migrate_v36_content_queue(&self) -> Result<(), AppError> {
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS content_queue (
                 id         INTEGER PRIMARY KEY AUTOINCREMENT,
                 work_id    INTEGER NOT NULL UNIQUE,
                 queued_at  TEXT NOT NULL DEFAULT (datetime('now')),
                 attempts   INTEGER NOT NULL DEFAULT 0,
                 retry_at   INTEGER NOT NULL DEFAULT 0,
                 last_error TEXT NOT NULL DEFAULT ''
             );"
        ).map_err(map_sql)
    }

    /// v37: a queued work names the chapters asked for — 0/0 = the whole
    /// work, which is what every row queued before this asked for.
    fn migrate_v37_content_queue_span(&self) -> Result<(), AppError> {
        for column in ["first_chapter", "last_chapter"] {
            if !self.column_exists("content_queue", column)? {
                self.conn.execute_batch(&format!(
                    "ALTER TABLE content_queue ADD COLUMN {column} INTEGER NOT NULL DEFAULT 0;"
                )).map_err(map_sql)?;
            }
        }
        Ok(())
    }

    fn migrate_v33_work_reactions(&self) -> Result<(), AppError> {
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS work_reactions (
                work_id INTEGER PRIMARY KEY REFERENCES works(id) ON DELETE CASCADE,
                value   INTEGER NOT NULL
            );",
        ).map_err(map_sql)
    }

    fn migrate_v32_merge_guest_rows(&self) -> Result<(), AppError> {
        if !self.table_exists("users")? || !self.column_exists("users", "source_id")? {
            return Ok(());
        }
        let now = crate::timefmt::now_utc_datetime();
        let rows: Vec<(i64, String, String)> = {
            let mut stmt = self.conn.prepare(
                "SELECT id, source, substr(source_id, length('guest:' || source || ':') + 1)
                 FROM users
                 WHERE source <> 'ao3'
                   AND source_id LIKE 'guest:' || source || ':%'
                   AND substr(source_id, length('guest:' || source || ':') + 1) GLOB '[0-9]*'
                   AND substr(source_id, length('guest:' || source || ':') + 1) NOT GLOB '*[^0-9]*'",
            ).map_err(map_sql)?;
            let it = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).map_err(map_sql)?;
            it.collect::<Result<_, _>>().map_err(map_sql)?
        };
        for (guest, source, real_id) in rows {
            let real: Option<i64> = self.conn.query_row(
                "SELECT id FROM users WHERE source = ?1 AND source_id = ?2 AND id <> ?3",
                params![source, real_id, guest], |r| r.get(0),
            ).optional().map_err(map_sql)?;
            match real {
                None => {
                    self.conn.execute(
                        "UPDATE users SET source_id = ?1, updated_at = ?2 WHERE id = ?3 /* v32 rekey */",
                        params![real_id, now, guest],
                    ).map_err(map_sql)?;
                }
                Some(real) => {
                    self.conn.execute("UPDATE comments SET author_id = ?1 WHERE author_id = ?2",
                                      params![real, guest]).map_err(map_sql)?;
                    self.conn.execute_batch(&format!(
                        "INSERT OR IGNORE INTO work_authors (work_id, user_id, position, created_at, updated_at)
                             SELECT work_id, {real}, position, created_at, updated_at FROM work_authors WHERE user_id = {guest};
                         DELETE FROM work_authors WHERE user_id = {guest};
                         INSERT OR IGNORE INTO series_authors (series_id, user_id, position, created_at, updated_at)
                             SELECT series_id, {real}, position, created_at, updated_at FROM series_authors WHERE user_id = {guest};
                         DELETE FROM series_authors WHERE user_id = {guest};
                         DELETE FROM follows WHERE kind = 'author' AND target_id = {guest}
                             AND EXISTS (SELECT 1 FROM follows WHERE kind = 'author' AND target_id = {real});
                         UPDATE follows SET target_id = {real} WHERE kind = 'author' AND target_id = {guest};
                         DELETE FROM crawl_stamps WHERE kind = 'author' AND target_id = {guest}
                             AND EXISTS (SELECT 1 FROM crawl_stamps WHERE kind = 'author' AND target_id = {real});
                         UPDATE crawl_stamps SET target_id = {real} WHERE kind = 'author' AND target_id = {guest};
                         DELETE FROM user_source_properties WHERE user_id = {guest} /* v32 fold */;
                         DELETE FROM users WHERE id = {guest} /* v32 fold */;"
                    )).map_err(map_sql)?;
                }
            }
        }
        Ok(())
    }

    /// v30: an interim column the 9a build added to ao3_users; kept so a
    /// library that ran that build walks the same ladder. v31 replaces the
    /// table.
    fn migrate_v30_user_extra(&self) -> Result<(), AppError> {
        let has: u32 = self.conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('ao3_users') WHERE name = 'extra_json'",
            [], |r| r.get(0),
        ).map_err(map_sql)?;
        if has == 0 {
            self.conn
                .execute("ALTER TABLE ao3_users ADD COLUMN extra_json TEXT NOT NULL DEFAULT '[]'", [])
                .map_err(map_sql)?;
        }
        Ok(())
    }

    fn migrate_v29_comment_rating(&self) -> Result<(), AppError> {
        let has: u32 = self.conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('comments') WHERE name = 'rating'",
            [], |r| r.get(0),
        ).map_err(map_sql)?;
        if has == 0 {
            self.conn
                .execute("ALTER TABLE comments ADD COLUMN rating INTEGER", [])
                .map_err(map_sql)?;
        }
        Ok(())
    }

    fn migrate_v27_work_indexes(&self) -> Result<(), AppError> {
        self.conn
            .execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_work_authors_work ON work_authors (work_id);
                 CREATE INDEX IF NOT EXISTS idx_history_work ON history (work_id);
                 CREATE INDEX IF NOT EXISTS idx_reading_list_items_work ON reading_list_items (work_id);",
            )
            .map_err(map_sql)
    }

    fn table_exists(&self, table: &str) -> Result<bool, AppError> {
        let n: u32 = self.conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [table], |r| r.get(0),
        ).map_err(map_sql)?;
        Ok(n > 0)
    }

    /// v2 — storage hygiene (2026-08):
    /// * `works.fetched_at`: when this summary last arrived from AO3.
    ///   Surfaced to the user only — never a refresh trigger (cache-forever
    ///   is the design; What's-New subscriptions are the update channel).
    /// * `work_authors`: normalized author→work index replacing the
    ///   json_each full-table scan in get_works_by_author.
    /// * One timestamp encoding: legacy epoch-seconds strings become the
    ///   DB-wide UTC "YYYY-MM-DD HH:MM:SS" text everywhere else uses.
    /// * Drops the orphaned `subscription_snapshots_old` table.
    fn migrate_v2(&self) -> Result<(), AppError> {
        self.conn
            .execute_batch(
                "ALTER TABLE works ADD COLUMN fetched_at TEXT NOT NULL DEFAULT '';
                 CREATE TABLE work_authors (
                     work_id INTEGER NOT NULL,
                     author  TEXT NOT NULL,
                     PRIMARY KEY (author, work_id)
                 );
                 DROP TABLE IF EXISTS subscription_snapshots_old;
                 UPDATE works SET detail_viewed_at =
                        datetime(CAST(detail_viewed_at AS INTEGER), 'unixepoch')
                    WHERE detail_viewed_at != ''
                      AND detail_viewed_at NOT GLOB '*[^0-9]*';
                 UPDATE subscription_snapshots SET last_census_at =
                        datetime(CAST(last_census_at AS INTEGER), 'unixepoch')
                    WHERE last_census_at IS NOT NULL AND last_census_at != ''
                      AND last_census_at NOT GLOB '*[^0-9]*';
                 UPDATE subscription_snapshots SET works_crawled_at =
                        datetime(CAST(works_crawled_at AS INTEGER), 'unixepoch')
                    WHERE works_crawled_at IS NOT NULL AND works_crawled_at != ''
                      AND works_crawled_at NOT GLOB '*[^0-9]*';
                 UPDATE app_state SET value = datetime(CAST(value AS INTEGER), 'unixepoch')
                    WHERE key = 'last_subscription_check' AND value != ''
                      AND value NOT GLOB '*[^0-9]*';",
            )
            .map_err(map_sql)?;
        self.backfill_work_authors()
    }

    /// v3 — saved-search names become unique, case-insensitively, so
    /// `save_search` can upsert (`ON CONFLICT(name COLLATE NOCASE)`).
    /// Older duplicates are dropped (newest wins), along with the
    /// short-lived case-sensitive index some dev databases carry.
    fn migrate_v3(&self) -> Result<(), AppError> {
        self.conn
            .execute_batch(
                "DELETE FROM saved_searches WHERE id NOT IN (
                     SELECT MAX(id) FROM saved_searches GROUP BY name COLLATE NOCASE
                 );
                 DROP INDEX IF EXISTS idx_saved_searches_name;
                 CREATE UNIQUE INDEX IF NOT EXISTS idx_saved_searches_name_nocase
                     ON saved_searches(name COLLATE NOCASE);",
            )
            .map_err(map_sql)
    }

    /// v4 — per-subscription check freshness. `last_checked_at` records when
    /// each subscription's own check last completed; the global queue-drain
    /// stamp only describes a round, which misrepresents rows when a round
    /// is interrupted and resumed later. NULL = never checked, so every
    /// subscription is due immediately after migrating.
    fn migrate_v4(&self) -> Result<(), AppError> {
        self.conn
            .execute("ALTER TABLE subscription_snapshots ADD COLUMN last_checked_at TEXT", [])
            .map_err(map_sql)?;
        Ok(())
    }

    /// v5 — per-route request timeouts. One row per overridden route key
    /// (see client::routes::ROUTES); routes without a row use the global
    /// timeout.
    fn migrate_v5(&self) -> Result<(), AppError> {
        self.conn
            .execute(
                "CREATE TABLE route_timeouts (
                     route_key    TEXT PRIMARY KEY,
                     timeout_secs INTEGER NOT NULL
                 )",
                [],
            )
            .map_err(map_sql)?;
        Ok(())
    }

    /// v6 — collection cache. Collections were the one browsable thing the
    /// app never cached; every /collections index page now lands here
    /// (upsert by slug), which is also what the library-scoped collection
    /// search reads. Cache-forever like everything else — rows refresh
    /// whenever a browse fetches their page again.
    fn migrate_v6(&self) -> Result<(), AppError> {
        self.conn
            .execute_batch(
                "CREATE TABLE collections (
                     name             TEXT PRIMARY KEY,
                     title            TEXT NOT NULL,
                     summary          TEXT NOT NULL DEFAULT '',
                     is_open          INTEGER NOT NULL DEFAULT 0,
                     is_moderated     INTEGER NOT NULL DEFAULT 0,
                     is_anonymous     INTEGER NOT NULL DEFAULT 0,
                     work_count       INTEGER NOT NULL DEFAULT 0,
                     bookmarked_count INTEGER NOT NULL DEFAULT 0,
                     maintainers_json TEXT NOT NULL DEFAULT '[]',
                     collection_type  TEXT NOT NULL DEFAULT '',
                     fetched_at       TEXT NOT NULL DEFAULT ''
                 );
                 CREATE INDEX idx_collections_title ON collections(title COLLATE NOCASE);",
            )
            .map_err(map_sql)?;
        Ok(())
    }

    /// v7 — reading position moves onto `works` (2026-08):
    /// * `works.last_chapter_read`: 1-based chapter the reader last had open
    ///   (0 = never opened). Replaces the `reading_progress` table — one
    ///   position per work is all the reader ever tracked.
    /// * `works.last_chapter_read_pos`: character offset (into the chapter's
    ///   plain text) of the first line visible when the reader left. The old
    ///   table stored a scroll *fraction*, which lands somewhere else the
    ///   moment fonts, size, or pane width change — offsets can't be
    ///   converted, so positions reset to chapter top on upgrade (the
    ///   chapter itself is kept).
    fn migrate_v7(&self) -> Result<(), AppError> {
        self.conn
            .execute_batch(
                "ALTER TABLE works ADD COLUMN last_chapter_read INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE works ADD COLUMN last_chapter_read_pos INTEGER NOT NULL DEFAULT 0;",
            )
            .map_err(map_sql)?;
        // A database that skipped the v1 baseline may not have the old
        // table at all — backfill only where there's something to copy.
        let has_old_table: bool = self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master
                                WHERE type = 'table' AND name = 'reading_progress')",
                [],
                |r| r.get(0),
            )
            .map_err(map_sql)?;
        if has_old_table {
            self.conn
                .execute_batch(
                    "UPDATE works SET last_chapter_read = COALESCE(
                         (SELECT rp.chapter FROM reading_progress rp WHERE rp.work_id = works.id), 0);
                     DROP TABLE reading_progress;",
                )
                .map_err(map_sql)?;
        }
        Ok(())
    }

    /// v8 — tags become first-class rows (2026-08). The autocomplete cache
    /// `known_tags` was already the tag table in all but name: it becomes
    /// `tags`, gaining an id and keeping its uses/canonical/last_seen
    /// ranking columns. Tag identity is the name alone — AO3 tag names are
    /// globally unique across every tag type (hence the "- Freeform"
    /// suffixes) — so duplicate (name, type) rows merge: the most-used
    /// row's type wins, uses sum, canonical and last_seen keep their max.
    /// "" for tag_type means "type not yet learned" (e.g. a tag first seen
    /// on a collection profile, which doesn't state types).
    ///
    /// The works table's four tag JSON list columns become `work_tags` join
    /// rows (`tag_type` records which blurb list, `position` AO3's display
    /// order); `collection_tags` and `collection_works` cache what a
    /// collection's /profile and works listing showed. All three join
    /// tables declare ON DELETE CASCADE foreign keys on both sides, so
    /// deleting a work, collection, or tag row deletes its join rows
    /// automatically. `collections.profile_fetched_at` records that the
    /// /profile page was cached (cache-forever guard, like everything else).
    fn migrate_v8(&self) -> Result<(), AppError> {
        self.conn
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS known_tags (
                     name      TEXT NOT NULL,
                     tag_type  TEXT NOT NULL,
                     uses      INTEGER NOT NULL DEFAULT 1,
                     canonical INTEGER NOT NULL DEFAULT 0,
                     last_seen TEXT NOT NULL DEFAULT (datetime('now')),
                     PRIMARY KEY (name, tag_type)
                 ); -- a database that skipped the v1 baseline may lack it
                 CREATE TABLE tags (
                     id        INTEGER PRIMARY KEY AUTOINCREMENT,
                     name      TEXT NOT NULL UNIQUE,
                     tag_type  TEXT NOT NULL DEFAULT '',
                     uses      INTEGER NOT NULL DEFAULT 1,
                     canonical INTEGER NOT NULL DEFAULT 0,
                     last_seen TEXT NOT NULL DEFAULT (datetime('now'))
                 );
                 INSERT INTO tags (name, tag_type, uses, canonical, last_seen)
                     SELECT kt.name,
                            (SELECT k2.tag_type FROM known_tags k2 WHERE k2.name = kt.name
                              ORDER BY k2.uses DESC, k2.canonical DESC, k2.last_seen DESC
                              LIMIT 1),
                            SUM(kt.uses), MAX(kt.canonical), MAX(kt.last_seen)
                     FROM known_tags kt GROUP BY kt.name;
                 DROP TABLE known_tags;
                 CREATE INDEX idx_tags_lookup ON tags(tag_type, name COLLATE NOCASE);
                 CREATE TABLE work_tags (
                     work_id  INTEGER NOT NULL REFERENCES works(id) ON DELETE CASCADE,
                     tag_id   INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
                     tag_type TEXT NOT NULL DEFAULT '',
                     position INTEGER NOT NULL DEFAULT 0,
                     PRIMARY KEY (work_id, tag_id)
                 );
                 CREATE INDEX idx_work_tags_tag ON work_tags(tag_id);
                 CREATE TABLE collection_tags (
                     collection_name TEXT NOT NULL REFERENCES collections(name) ON DELETE CASCADE,
                     tag_id          INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
                     position        INTEGER NOT NULL DEFAULT 0,
                     PRIMARY KEY (collection_name, tag_id)
                 );
                 CREATE INDEX idx_collection_tags_tag ON collection_tags(tag_id);
                 CREATE TABLE collection_works (
                     collection_name TEXT NOT NULL REFERENCES collections(name) ON DELETE CASCADE,
                     work_id         INTEGER NOT NULL REFERENCES works(id) ON DELETE CASCADE,
                     PRIMARY KEY (collection_name, work_id)
                 );
                 CREATE INDEX idx_collection_works_work ON collection_works(work_id);
                 ALTER TABLE collections ADD COLUMN profile_fetched_at TEXT NOT NULL DEFAULT '';",
            )
            .map_err(map_sql)?;
        self.backfill_work_tags_v8()?;
        self.conn
            .execute_batch(
                "ALTER TABLE works DROP COLUMN fandoms_json;
                 ALTER TABLE works DROP COLUMN relationships_json;
                 ALTER TABLE works DROP COLUMN characters_json;
                 ALTER TABLE works DROP COLUMN tags_json;",
            )
            .map_err(map_sql)
    }

    /// v9 — collection bookmark caching (2026-08). `collection_bookmarks`
    /// mirrors `collection_works`: which cached works a collection's
    /// /bookmarks listing showed, in listing order. Also added a
    /// `bookmarks.bookmarker` column, which v10 dropped the same day —
    /// account identity already carries the AO3 username.
    fn migrate_v9(&self) -> Result<(), AppError> {
        self.conn
            .execute_batch(
                "ALTER TABLE bookmarks ADD COLUMN bookmarker TEXT NOT NULL DEFAULT '';
                 CREATE TABLE collection_bookmarks (
                     collection_name TEXT NOT NULL REFERENCES collections(name) ON DELETE CASCADE,
                     work_id         INTEGER NOT NULL REFERENCES works(id) ON DELETE CASCADE,
                     PRIMARY KEY (collection_name, work_id)
                 );
                 CREATE INDEX idx_collection_bookmarks_work ON collection_bookmarks(work_id);",
            )
            .map_err(map_sql)
    }

    /// v10 — account ids are AO3 usernames (2026-08). Every account is an
    /// AO3 account, so the id IS the username, lowercased — no `account-`
    /// prefix, no parallel `ao3:{username}` namespace for bookmarks seen
    /// in fetched listings, no `bookmarker` column duplicating what the
    /// row's account id already says. The one non-account context,
    /// bookmarks made while signed out, moves from "" to the explicit
    /// LOGGED_OUT_ACCOUNT_ID sentinel ("[none]" — brackets can't appear
    /// in an AO3 username, so it can never collide with a real account).
    /// "Mine" remains rows whose account_id matches the active account.
    fn migrate_v10(&self) -> Result<(), AppError> {
        self.conn
            .execute_batch(
                "ALTER TABLE bookmarks DROP COLUMN bookmarker;
                 UPDATE accounts SET id = substr(id, 9) WHERE id LIKE 'account-%';
                 UPDATE OR IGNORE bookmarks SET account_id = substr(account_id, 9)
                    WHERE account_id LIKE 'account-%';
                 DELETE FROM bookmarks WHERE account_id LIKE 'account-%';
                 UPDATE OR IGNORE bookmarks SET account_id = substr(account_id, 5)
                    WHERE account_id LIKE 'ao3:%';
                 DELETE FROM bookmarks WHERE account_id LIKE 'ao3:%';
                 UPDATE bookmarks SET account_id = '[none]' WHERE account_id = '';",
            )
            .map_err(map_sql)
    }

    /// v11 — SQL-backed library works search (2026-08): typed filter columns
    /// so the works-search form compiles to one SQL pass instead of
    /// hydrating every row and filtering in Rust.
    /// * `warnings_mask` / `categories_mask`: bitmasks over the fixed AO3
    ///   vocabularies (bit assignments in storage::works_search), backfilled
    ///   from the JSON columns — which stay, for display hydration.
    /// * `fandom_count`: write-time count of fandom tags (crossover = > 1).
    /// * works(date_updated DESC): index for the default sort.
    fn migrate_v11(&self) -> Result<(), AppError> {
        self.conn
            .execute_batch(
                "ALTER TABLE works ADD COLUMN warnings_mask INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE works ADD COLUMN categories_mask INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE works ADD COLUMN fandom_count INTEGER NOT NULL DEFAULT 0;
                 CREATE INDEX idx_works_date_updated ON works(date_updated DESC);
                 UPDATE works SET fandom_count =
                     (SELECT COUNT(*) FROM work_tags wt
                       WHERE wt.work_id = works.id AND wt.tag_type = 'fandom');",
            )
            .map_err(map_sql)?;
        self.backfill_search_masks_v11()
    }

    /// v12 — one ao3_users row per AO3 account (2026-08):
    /// A pseud is a detail of an account, not a user of its own. Rows
    /// that were keyed by a pseud (comment authors used the profile URL's
    /// last path segment, bylines "Pseud (account)" as username) fold into
    /// the account's row: the pseud joins its pseuds_json, their comments
    /// re-point to the account, and the posting pseud moves onto the
    /// comment row (`comments.author_pseud`) so the byline still renders.
    /// Guest commenters (`guest:` ids) are untouched.
    fn migrate_v12(&self) -> Result<(), AppError> {
        // Comments reference ao3_users(id); the fold re-points children
        // before deleting their old parent, so check the FK at commit.
        self.conn
            .execute_batch(
                "PRAGMA defer_foreign_keys = ON;
                 ALTER TABLE comments ADD COLUMN author_pseud TEXT NOT NULL DEFAULT '';",
            )
            .map_err(map_sql)?;

        #[derive(Clone)]
        struct Row {
            id: String, username: String, profile_url: String, avatar_url: String,
            updated_at: String, numeric_id: String, joined: String, location: String,
            birthday: String, pseuds_json: String, bio_json: String,
            works_count: i64, series_count: i64, bookmarks_count: i64,
            collections_count: i64, gifts_count: i64,
            is_blocked: i64, block_ao3_id: String, is_muted: i64, mute_ao3_id: String,
            profile_fetched_at: String,
        }
        let rows: Vec<Row> = {
            let mut stmt = self.conn
                .prepare(
                    "SELECT id, username, profile_url, avatar_url, updated_at,
                            numeric_id, joined, location, birthday, pseuds_json, bio_json,
                            works_count, series_count, bookmarks_count, collections_count,
                            gifts_count, is_blocked, block_ao3_id, is_muted, mute_ao3_id,
                            profile_fetched_at
                     FROM ao3_users WHERE id NOT LIKE 'guest:%'",
                )
                .map_err(map_sql)?;
            let mapped = stmt
                .query_map([], |r| {
                    Ok(Row {
                        id: r.get(0)?, username: r.get(1)?, profile_url: r.get(2)?,
                        avatar_url: r.get(3)?, updated_at: r.get(4)?, numeric_id: r.get(5)?,
                        joined: r.get(6)?, location: r.get(7)?, birthday: r.get(8)?,
                        pseuds_json: r.get(9)?, bio_json: r.get(10)?, works_count: r.get(11)?,
                        series_count: r.get(12)?, bookmarks_count: r.get(13)?,
                        collections_count: r.get(14)?, gifts_count: r.get(15)?,
                        is_blocked: r.get(16)?, block_ao3_id: r.get(17)?,
                        is_muted: r.get(18)?, mute_ao3_id: r.get(19)?,
                        profile_fetched_at: r.get(20)?,
                    })
                })
                .map_err(map_sql)?;
            mapped.collect::<Result<Vec<_>, _>>().map_err(map_sql)?
        };

        // Group by account (NOCASE). The byline split is frozen here (same
        // rule as models::split_author_byline at v12): "Pseud (account)".
        fn split(byline: &str) -> (String, Option<String>) {
            let t = byline.trim();
            if let Some(open) = t.rfind('(') {
                if t.ends_with(')') {
                    let user = t[open + 1..t.len() - 1].trim();
                    let pseud = t[..open].trim();
                    if !user.is_empty() {
                        return (user.to_string(),
                                Some(pseud.to_string()).filter(|p| !p.is_empty()));
                    }
                }
            }
            (t.to_string(), None)
        }
        let mut groups: std::collections::BTreeMap<String, Vec<(Row, String, Option<String>)>> =
            std::collections::BTreeMap::new();
        for row in rows {
            let name = if row.username.trim().is_empty() { row.id.clone() } else { row.username.clone() };
            let (account, pseud) = split(&name);
            // A row keyed by something other than the account (the old
            // URL-segment id) was keyed by the pseud.
            let pseud = pseud.or_else(|| {
                (!row.id.eq_ignore_ascii_case(&account)).then(|| row.id.clone())
            });
            groups.entry(account.to_ascii_lowercase()).or_default().push((row, account, pseud));
        }

        let upsert = "INSERT INTO ao3_users (id, username, profile_url, avatar_url, updated_at, numeric_id, joined, location, birthday, pseuds_json, bio_json, works_count, series_count, bookmarks_count, collections_count, gifts_count, is_blocked, block_ao3_id, is_muted, mute_ao3_id, profile_fetched_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)
             ON CONFLICT(id) DO UPDATE SET
                username = excluded.username, profile_url = excluded.profile_url,
                avatar_url = excluded.avatar_url, updated_at = excluded.updated_at,
                numeric_id = excluded.numeric_id, joined = excluded.joined,
                location = excluded.location, birthday = excluded.birthday,
                pseuds_json = excluded.pseuds_json, bio_json = excluded.bio_json,
                works_count = excluded.works_count, series_count = excluded.series_count,
                bookmarks_count = excluded.bookmarks_count,
                collections_count = excluded.collections_count,
                gifts_count = excluded.gifts_count,
                is_blocked = excluded.is_blocked, block_ao3_id = excluded.block_ao3_id,
                is_muted = excluded.is_muted, mute_ao3_id = excluded.mute_ao3_id,
                profile_fetched_at = excluded.profile_fetched_at";

        for (_, mut members) in groups {
            // Freshest profile first, then most recently updated: that row
            // seeds the merged account; the others fill gaps.
            members.sort_by(|a, b| {
                (!b.0.profile_fetched_at.is_empty()).cmp(&!a.0.profile_fetched_at.is_empty())
                    .then_with(|| b.0.profile_fetched_at.cmp(&a.0.profile_fetched_at))
                    .then_with(|| b.0.updated_at.cmp(&a.0.updated_at))
            });
            let account = members[0].1.clone();
            // Keep an existing account-keyed id's exact spelling (comments
            // already point at it); otherwise the account name is the id.
            let target_id = members.iter()
                .find(|(r, _, _)| r.id.eq_ignore_ascii_case(&account))
                .map(|(r, _, _)| r.id.clone())
                .unwrap_or_else(|| account.clone());
            let needs_write = members.len() > 1
                || members[0].0.id != target_id
                || members[0].0.username != account
                || members[0].2.is_some();
            if !needs_write {
                continue;
            }
            let mut merged = members[0].0.clone();
            merged.id = target_id.clone();
            merged.username = account.clone();
            if merged.profile_url.is_empty() || merged.profile_url.contains("/pseuds/") {
                merged.profile_url = format!("{}/users/{account}", crate::source::ao3::BASE_URL);
            }
            let mut pseuds: Vec<String> = Vec::new();
            let mut add = |p: &str| {
                let p = p.trim();
                if !p.is_empty() && !pseuds.iter().any(|q| q.eq_ignore_ascii_case(p)) {
                    pseuds.push(p.to_string());
                }
            };
            for (row, _, pseud) in &members {
                for p in serde_json::from_str::<Vec<String>>(&row.pseuds_json).unwrap_or_default() {
                    add(&p);
                }
                if let Some(p) = pseud { add(p); }
            }
            for (row, _, _) in members.iter().skip(1) {
                if merged.avatar_url.is_empty() { merged.avatar_url = row.avatar_url.clone(); }
                if merged.numeric_id.is_empty() { merged.numeric_id = row.numeric_id.clone(); }
                if merged.is_blocked == 0 && row.is_blocked != 0 {
                    merged.is_blocked = 1;
                    merged.block_ao3_id = row.block_ao3_id.clone();
                }
                if merged.is_muted == 0 && row.is_muted != 0 {
                    merged.is_muted = 1;
                    merged.mute_ao3_id = row.mute_ao3_id.clone();
                }
                if merged.updated_at < row.updated_at { merged.updated_at = row.updated_at.clone(); }
            }
            merged.pseuds_json = serde_json::to_string(&pseuds).unwrap_or_else(|_| "[]".into());

            self.conn
                .execute(upsert, rusqlite::params![
                    merged.id, merged.username, merged.profile_url, merged.avatar_url,
                    merged.updated_at, merged.numeric_id, merged.joined, merged.location,
                    merged.birthday, merged.pseuds_json, merged.bio_json, merged.works_count,
                    merged.series_count, merged.bookmarks_count, merged.collections_count,
                    merged.gifts_count, merged.is_blocked, merged.block_ao3_id,
                    merged.is_muted, merged.mute_ao3_id, merged.profile_fetched_at,
                ])
                .map_err(map_sql)?;
            for (row, _, pseud) in &members {
                if row.id == target_id {
                    continue;
                }
                self.conn
                    .execute(
                        "UPDATE comments SET author_id = ?1, author_pseud = ?2 WHERE author_id = ?3",
                        rusqlite::params![target_id, pseud.clone().unwrap_or_default(), row.id],
                    )
                    .map_err(map_sql)?;
                self.conn
                    .execute("DELETE FROM ao3_users WHERE id = ?1 AND id <> ?2 /* v12 fold */",
                             rusqlite::params![row.id, target_id])
                    .map_err(map_sql)?;
            }
        }
        Ok(())
    }

    /// v13 — per-entry "seen" stamp on What's New (2026-08):
    /// `subscription_new_works.seen_at` ('' = not yet selected since this
    /// entry was added). Drives the row's "New" badge and the What's New
    /// count; a re-flagged work resets it so a fresh update reads as new
    /// again even if the work was viewed before.
    /// v15: bookmarks are real AO3 bookmarks (2026-08-30). A surrogate
    /// `id` primary key; `bookmark_type` + `target_id` name a work or a
    /// series (new `series` table, keyed by the AO3 series id like works);
    /// `UNIQUE(account_id, bookmark_type, target_id)`; target existence and
    /// delete cascades enforced by triggers (one column can't carry two
    /// REFERENCES). `collection_bookmarks` links collections to bookmark
    /// rows instead of works — its rows are dropped (one cached collection;
    /// Refresh re-fetches) rather than re-pointed. `subscription_works`
    /// goes: author/series membership derives from works (v14) and a
    /// user's bookmarks are bookmark rows keyed by that user.
    fn migrate_v15(&self) -> Result<(), AppError> {
        self.conn
            .execute_batch(
                "DROP TABLE IF EXISTS subscription_works;
                 CREATE TABLE IF NOT EXISTS series (
                    id           INTEGER PRIMARY KEY,
                    name         TEXT NOT NULL DEFAULT '',
                    authors_json TEXT NOT NULL DEFAULT '[]',
                    summary      TEXT NOT NULL DEFAULT '',
                    word_count   INTEGER NOT NULL DEFAULT 0,
                    work_count   INTEGER NOT NULL DEFAULT 0,
                    complete     INTEGER NOT NULL DEFAULT 0,
                    date_updated TEXT NOT NULL DEFAULT '',
                    fetched_at   TEXT NOT NULL DEFAULT ''
                 );
                 CREATE TABLE bookmarks_v15 (
                    id               INTEGER PRIMARY KEY AUTOINCREMENT,
                    account_id       TEXT    NOT NULL DEFAULT '[none]',
                    bookmark_type    TEXT    NOT NULL CHECK (bookmark_type IN ('work', 'series')),
                    target_id        INTEGER NOT NULL,
                    note             TEXT    NOT NULL DEFAULT '',
                    tag_string       TEXT    NOT NULL DEFAULT '',
                    collection_names TEXT    NOT NULL DEFAULT '',
                    private          INTEGER NOT NULL DEFAULT 1,
                    rec              INTEGER NOT NULL DEFAULT 0,
                    sync_to_ao3      INTEGER NOT NULL DEFAULT 0,
                    ao3_bookmark_id  INTEGER,
                    created_at       TEXT    NOT NULL DEFAULT (datetime('now')),
                    UNIQUE (account_id, bookmark_type, target_id)
                 );
                 INSERT INTO bookmarks_v15
                    (account_id, bookmark_type, target_id, note, tag_string, collection_names,
                     private, rec, sync_to_ao3, ao3_bookmark_id, created_at)
                 SELECT b.account_id, 'work', b.work_id, COALESCE(b.note, ''), b.tag_string,
                        b.collection_names, b.private, b.rec, b.sync_to_ao3, b.ao3_bookmark_id,
                        b.created_at
                 FROM bookmarks b
                 WHERE EXISTS (SELECT 1 FROM works w WHERE w.id = b.work_id)
                 ORDER BY b.created_at, b.rowid;
                 DROP TABLE collection_bookmarks;
                 DROP TABLE bookmarks;
                 ALTER TABLE bookmarks_v15 RENAME TO bookmarks;
                 CREATE INDEX idx_bookmarks_target  ON bookmarks (bookmark_type, target_id);
                 CREATE INDEX idx_bookmarks_account ON bookmarks (account_id, created_at DESC);
                 CREATE UNIQUE INDEX idx_bookmarks_ao3 ON bookmarks (ao3_bookmark_id)
                    WHERE ao3_bookmark_id IS NOT NULL;
                 CREATE TABLE collection_bookmarks (
                    collection_name TEXT    NOT NULL REFERENCES collections(name) ON DELETE CASCADE,
                    bookmark_id     INTEGER NOT NULL REFERENCES bookmarks(id)     ON DELETE CASCADE,
                    PRIMARY KEY (collection_name, bookmark_id)
                 );
                 CREATE INDEX idx_collection_bookmarks_bookmark ON collection_bookmarks (bookmark_id);
                 CREATE TRIGGER bookmarks_target_exists_ins BEFORE INSERT ON bookmarks BEGIN
                    SELECT RAISE(ABORT, 'bookmark target missing') WHERE NOT EXISTS (
                        SELECT 1 FROM works  WHERE NEW.bookmark_type = 'work'   AND id = NEW.target_id
                        UNION ALL
                        SELECT 1 FROM series WHERE NEW.bookmark_type = 'series' AND id = NEW.target_id);
                 END;
                 CREATE TRIGGER bookmarks_target_exists_upd
                    BEFORE UPDATE OF bookmark_type, target_id ON bookmarks BEGIN
                    SELECT RAISE(ABORT, 'bookmark target missing') WHERE NOT EXISTS (
                        SELECT 1 FROM works  WHERE NEW.bookmark_type = 'work'   AND id = NEW.target_id
                        UNION ALL
                        SELECT 1 FROM series WHERE NEW.bookmark_type = 'series' AND id = NEW.target_id);
                 END;
                 CREATE TRIGGER bookmarks_cascade_work AFTER DELETE ON works BEGIN
                    DELETE FROM bookmarks WHERE bookmark_type = 'work' AND target_id = OLD.id;
                 END;
                 CREATE TRIGGER bookmarks_cascade_series AFTER DELETE ON series BEGIN
                    DELETE FROM bookmarks WHERE bookmark_type = 'series' AND target_id = OLD.id;
                 END;",
            )
            .map_err(map_sql)
    }

    /// v14: author and series membership is derived from the works table
    /// (bylines / series_json) — drop the explicit rows (v15 drops the
    /// table).
    fn migrate_v14(&self) -> Result<(), AppError> {
        self.conn
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS subscription_works (
                    sub_type TEXT NOT NULL,
                    sub_id   TEXT NOT NULL,
                    work_id  INTEGER NOT NULL,
                    PRIMARY KEY (sub_type, sub_id, work_id)
                 );
                 DELETE FROM subscription_works WHERE sub_type IN ('author', 'series');",
            )
            .map_err(map_sql)
    }

    fn migrate_v13(&self) -> Result<(), AppError> {
        // The table normally comes from the post-migration ensure-tables
        // DDL; a database that never reached that step (fresh from v1)
        // needs it created here before the column can be added.
        self.conn
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS subscription_new_works (
                    work_id     INTEGER PRIMARY KEY,
                    added_at    TEXT NOT NULL DEFAULT (datetime('now'))
                 );
                 ALTER TABLE subscription_new_works ADD COLUMN seen_at TEXT NOT NULL DEFAULT '';",
            )
            .map_err(map_sql)?;
        Ok(())
    }

    /// A write transaction for multi-row batches. Statements executed on
    /// `self` while the guard lives join the transaction; dropping it
    /// without `commit()` rolls everything back — and resyncs the in-memory
    /// caches, since the rollback may have discarded state they recorded.
    pub fn begin_tx(&self) -> Result<TxGuard<'_>, AppError> {
        Ok(TxGuard {
            tx: Some(self.conn.unchecked_transaction().map_err(map_sql)?),
            storage: self,
        })
    }

    /// Reload the in-memory caches from the database — the recovery for any
    /// rollback that may have discarded rows they already recorded.
    fn resync_caches(&self) {
        let _ = self.tag_cache.load(&self.conn);
        let _ = self.works_cache.load(&self.conn);
        let _ = self.state_cache.load(&self.conn);
        let _ = self.series_cache.load(&self.conn);
        let _ = self.app_bookmarks.load(&self.conn);
        let _ = self.ao3_bookmarks.load(&self.conn);
        let _ = self.collections_cache.load(&self.conn);
        let _ = self.users_cache.load(&self.conn);
        let _ = self.fields_cache.load(&self.conn);
    }

    /// Run `f` atomically inside a named savepoint. Unlike BEGIN, savepoints
    /// nest — so a method wrapped this way still composes inside a caller's
    /// begin_tx() batch (or another savepoint).
    pub(super) fn with_savepoint<T>(
        &self,
        sp: Savepoint,
        f: impl FnOnce() -> Result<T, AppError>,
    ) -> Result<T, AppError> {
        let name = sp.name();
        self.conn
            .execute_batch(&format!("{SQL_SAVEPOINT} {name}"))
            .map_err(map_sql)?;
        match f() {
            Ok(v) => {
                self.conn.execute_batch(&format!("{SQL_RELEASE} {name}")).map_err(map_sql)?;
                Ok(v)
            }
            Err(e) => {
                let _ = self
                    .conn
                    .execute_batch(&format!("{SQL_ROLLBACK_TO} {name}; {SQL_RELEASE} {name}"));
                // The rollback may have discarded rows the in-memory caches
                // already recorded (a dead tag id would break later join
                // inserts); resync them with the table truth.
                self.resync_caches();
                Err(e)
            }
        }
    }

    pub fn change_passphrase(&mut self, new_passphrase: &str) -> Result<(), AppError> {
        if new_passphrase.is_empty() {
            self.conn.pragma_update(None, PRAGMA_REKEY, "").map_err(map_sql)?;
        } else {
            self.conn.pragma_update(None, PRAGMA_REKEY, new_passphrase).map_err(map_sql)?;
        }
        self.passphrase = new_passphrase.to_string();
        Ok(())
    }

    /// v16/v17 — remove the per-row cross-device sync bookkeeping an
    /// unreleased build added (a `sync_meta`/`sync_log` pair, change
    /// triggers on every synced table, and stable ids on reading lists).
    /// Sync is now whole-file (see library_file.rs and api/cloud_sync.rs),
    /// so none of it is read anywhere. Idempotent: v16 is the step for
    /// databases that never saw the old bookkeeping, v17 re-runs it for
    /// the dev databases that had already stamped v16 with it.
    fn drop_abandoned_sync_bookkeeping(&self) -> Result<(), AppError> {
        let triggers: Vec<String> = {
            let mut stmt = self
                .conn
                .prepare("SELECT name FROM sqlite_master WHERE type = 'trigger' AND name LIKE 'sync\\_%' ESCAPE '\\'")
                .map_err(map_sql)?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(map_sql)?;
            rows.collect::<Result<_, _>>().map_err(map_sql)?
        };
        let mut sql = String::new();
        for t in triggers {
            sql.push_str(&format!("DROP TRIGGER IF EXISTS \"{t}\";\n"));
        }
        sql.push_str("DROP TABLE IF EXISTS sync_log; DROP TABLE IF EXISTS sync_meta;\n");
        for (table, column) in [("reading_lists", "sync_id"), ("reading_list_items", "list_sync_id")] {
            if self.column_exists(table, column)? {
                sql.push_str(&format!("ALTER TABLE {table} DROP COLUMN {column};\n"));
            }
        }
        self.conn.execute_batch(&sql).map_err(map_sql)
    }

    fn column_exists(&self, table: &str, column: &str) -> Result<bool, AppError> {
        let mut stmt = self
            .conn
            .prepare(&format!("PRAGMA table_info({table})"))
            .map_err(map_sql)?;
        let names = stmt
            .query_map([], |r| r.get::<_, String>(1))
            .map_err(map_sql)?;
        for n in names {
            if n.map_err(map_sql)? == column {
                return Ok(true);
            }
        }
        Ok(false)
    }

    // -------------------------------------------------------------------
    // Internal helpers
    // -------------------------------------------------------------------

    fn baseline_schema(&self) -> Result<(), AppError> {
        self.conn
            .execute_batch(
                "
                CREATE TABLE IF NOT EXISTS works (
                    id              INTEGER PRIMARY KEY,
                    title           TEXT NOT NULL,
                    authors_json    TEXT NOT NULL,
                    fandoms_json    TEXT NOT NULL,
                    rating          TEXT NOT NULL,
                    warnings_json   TEXT NOT NULL,
                    categories_json TEXT NOT NULL,
                    relationships_json TEXT NOT NULL,
                    characters_json TEXT NOT NULL,
                    tags_json       TEXT NOT NULL,
                    summary         TEXT NOT NULL,
                    word_count      INTEGER NOT NULL,
                    chapter_count   INTEGER NOT NULL,
                    total_chapters  INTEGER,
                    kudos           INTEGER NOT NULL,
                    hits            INTEGER NOT NULL,
                    bookmarks       INTEGER NOT NULL,
                    comments        INTEGER NOT NULL,
                    date_published  TEXT NOT NULL DEFAULT '',
                    date_updated    TEXT NOT NULL,
                    language        TEXT NOT NULL,
                    complete        INTEGER NOT NULL,
                    series_json     TEXT NOT NULL DEFAULT '[]',
                    detail_viewed_at TEXT NOT NULL DEFAULT '',
                    last_read_dt    TEXT NOT NULL DEFAULT ''
                );

                CREATE TABLE IF NOT EXISTS chapters (
                    work_id      INTEGER NOT NULL,
                    number       INTEGER NOT NULL,
                    chapter_id   INTEGER,
                    title        TEXT,
                    content_json TEXT NOT NULL,
                    notes_before TEXT,
                    notes_after  TEXT,
                    PRIMARY KEY (work_id, number)
                );

                CREATE TABLE IF NOT EXISTS reading_progress (
                    work_id    INTEGER PRIMARY KEY,
                    chapter    INTEGER NOT NULL,
                    position   REAL NOT NULL,
                    updated_at TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS bookmarks (
                    account_id TEXT NOT NULL DEFAULT '',
                    work_id    INTEGER NOT NULL,
                    note       TEXT DEFAULT '',
                    sync_to_ao3 INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT NOT NULL DEFAULT (datetime('now')),
                    PRIMARY KEY (account_id, work_id)
                );

                CREATE TABLE IF NOT EXISTS history (
                    work_id     INTEGER NOT NULL,
                    accessed_at TEXT NOT NULL DEFAULT (datetime('now'))
                );

                CREATE INDEX IF NOT EXISTS idx_history_accessed
                    ON history (accessed_at DESC);

                CREATE TABLE IF NOT EXISTS downloads (
                    work_id     INTEGER PRIMARY KEY,
                    created_at  TEXT NOT NULL DEFAULT (datetime('now'))
                );

                CREATE TABLE IF NOT EXISTS saved_searches (
                    id          INTEGER PRIMARY KEY AUTOINCREMENT,
                    name        TEXT NOT NULL,
                    params_json TEXT NOT NULL,
                    created_at  TEXT NOT NULL DEFAULT (datetime('now'))
                );

                CREATE TABLE IF NOT EXISTS app_state (
                    key   TEXT PRIMARY KEY,
                    value TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS accounts (
                    id          TEXT PRIMARY KEY,
                    username    TEXT NOT NULL,
                    password    TEXT NOT NULL DEFAULT '',
                    cookies     TEXT NOT NULL DEFAULT '',
                    is_active   INTEGER NOT NULL DEFAULT 0,
                    created_at  TEXT NOT NULL DEFAULT (datetime('now'))
                );
                CREATE INDEX IF NOT EXISTS idx_accounts_username ON accounts(username);

                CREATE TABLE IF NOT EXISTS reading_lists (
                    id          INTEGER PRIMARY KEY AUTOINCREMENT,
                    name        TEXT NOT NULL,
                    created_at  TEXT NOT NULL DEFAULT (datetime('now'))
                );

                CREATE TABLE IF NOT EXISTS reading_list_items (
                    list_id     INTEGER NOT NULL,
                    work_id     INTEGER NOT NULL,
                    added_at    TEXT NOT NULL DEFAULT (datetime('now')),
                    sort_order  INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (list_id, work_id),
                    FOREIGN KEY (list_id) REFERENCES reading_lists(id) ON DELETE CASCADE
                );

                CREATE TABLE IF NOT EXISTS subscriptions (
                    sub_type TEXT NOT NULL,
                    sub_id   TEXT NOT NULL,
                    name     TEXT NOT NULL,
                    PRIMARY KEY (sub_type, sub_id)
                );

                CREATE TABLE IF NOT EXISTS subscription_snapshots (
                    sub_type     TEXT NOT NULL,
                    sub_id       TEXT NOT NULL,
                    date_updated TEXT NOT NULL,
                    PRIMARY KEY (sub_type, sub_id)
                );

                CREATE TABLE IF NOT EXISTS notifications (
                    id          INTEGER PRIMARY KEY AUTOINCREMENT,
                    notif_type  TEXT NOT NULL,
                    work_id     INTEGER NOT NULL,
                    author      TEXT NOT NULL,
                    title       TEXT NOT NULL,
                    message     TEXT NOT NULL,
                    created_at  TEXT NOT NULL DEFAULT (datetime('now')),
                    read        INTEGER NOT NULL DEFAULT 0
                );

                CREATE TABLE IF NOT EXISTS session_cache (
                    cache_key   TEXT PRIMARY KEY,
                    data_json   TEXT NOT NULL,
                    session_id  TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS debug_log (
                    id          INTEGER PRIMARY KEY AUTOINCREMENT,
                    timestamp   TEXT NOT NULL DEFAULT (datetime('now')),
                    level       TEXT NOT NULL,
                    tag         TEXT NOT NULL,
                    message     TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS request_log (
                    id          INTEGER PRIMARY KEY AUTOINCREMENT,
                    started_ms  INTEGER NOT NULL,
                    method      TEXT NOT NULL,
                    url         TEXT NOT NULL,
                    status      INTEGER NOT NULL,
                    duration_ms INTEGER NOT NULL,
                    req_bytes   INTEGER NOT NULL,
                    resp_bytes  INTEGER NOT NULL,
                    error       TEXT,
                    payload     TEXT,
                    transport   TEXT
                );

                CREATE TABLE IF NOT EXISTS custom_themes (
                    id          TEXT PRIMARY KEY,
                    name        TEXT NOT NULL,
                    theme_json  TEXT NOT NULL,
                    created_at  TEXT NOT NULL DEFAULT (datetime('now')),
                    updated_at  TEXT NOT NULL DEFAULT (datetime('now'))
                );

                CREATE TABLE IF NOT EXISTS subscription_new_works (
                    work_id     INTEGER PRIMARY KEY,
                    added_at    TEXT NOT NULL DEFAULT (datetime('now'))
                );

                CREATE TABLE IF NOT EXISTS inbox_messages (
                    comment_id   INTEGER PRIMARY KEY,
                    author       TEXT NOT NULL,
                    author_url   TEXT NOT NULL DEFAULT '',
                    avatar_url   TEXT NOT NULL DEFAULT '',
                    work_reference TEXT NOT NULL,
                    work_url     TEXT NOT NULL DEFAULT '',
                    posted_at    TEXT NOT NULL,
                    is_unread    INTEGER NOT NULL DEFAULT 1,
                    content_json TEXT NOT NULL DEFAULT '[]',
                    fetched_at   TEXT NOT NULL DEFAULT (datetime('now'))
                );
                CREATE INDEX IF NOT EXISTS idx_inbox_fetched ON inbox_messages(fetched_at DESC);
                ",
            )
            .map_err(map_sql)?;

        self.conn
            .execute_batch(
                "
                CREATE TABLE IF NOT EXISTS ao3_users (
                    id          TEXT PRIMARY KEY,
                    username    TEXT NOT NULL,
                    profile_url TEXT NOT NULL DEFAULT '',
                    avatar_url  TEXT NOT NULL DEFAULT '',
                    updated_at  TEXT NOT NULL DEFAULT (datetime('now'))
                );
                CREATE INDEX IF NOT EXISTS idx_ao3_users_username ON ao3_users(username);

                CREATE TABLE IF NOT EXISTS comments (
                    id              INTEGER PRIMARY KEY,
                    work_id         INTEGER NOT NULL DEFAULT 0,
                    chapter_id      INTEGER NOT NULL DEFAULT 0,
                    parent_id       INTEGER NOT NULL DEFAULT 0,
                    author_id       TEXT NOT NULL,
                    posted_at       TEXT NOT NULL DEFAULT '',
                    content_json    TEXT NOT NULL DEFAULT '[]',
                    cached_at       TEXT NOT NULL DEFAULT (datetime('now')),
                    FOREIGN KEY (author_id) REFERENCES ao3_users(id)
                );
                CREATE INDEX IF NOT EXISTS idx_comments_work ON comments(work_id);
                CREATE INDEX IF NOT EXISTS idx_comments_chapter ON comments(chapter_id);
                CREATE INDEX IF NOT EXISTS idx_comments_parent ON comments(parent_id);
                CREATE TABLE IF NOT EXISTS kudos_given (
                    work_id INTEGER PRIMARY KEY
                );
                CREATE TABLE IF NOT EXISTS work_reactions (
                    work_id INTEGER PRIMARY KEY REFERENCES works(id) ON DELETE CASCADE,
                    value   INTEGER NOT NULL
                );
                CREATE TABLE IF NOT EXISTS image_cache (
                    key        TEXT PRIMARY KEY,
                    data       BLOB NOT NULL,
                    fetched_at TEXT NOT NULL DEFAULT (datetime('now'))
                );
                CREATE TABLE IF NOT EXISTS known_tags (
                    name      TEXT NOT NULL,
                    tag_type  TEXT NOT NULL,
                    uses      INTEGER NOT NULL DEFAULT 1,
                    canonical INTEGER NOT NULL DEFAULT 0,
                    last_seen TEXT NOT NULL DEFAULT (datetime('now')),
                    PRIMARY KEY (name, tag_type)
                );
                CREATE INDEX IF NOT EXISTS idx_known_tags_lookup
                    ON known_tags(tag_type, name COLLATE NOCASE);
                ",
            )
            .map_err(map_sql)?;

        // Migration: add ao3_bookmark_id column (idempotent — .ok() for existing dbs)
        self.conn
            .execute(
                "ALTER TABLE bookmarks ADD COLUMN ao3_bookmark_id INTEGER",
                [],
            )
            .ok();

        // One-time: purge avatars cached by the unscoped icon selector (they
        // captured the signed-in user's chrome icon, not the profile owner's).
        // Inline SQL, not get_state/set_state — this runs before the state
        // cache loads, and migration steps stay version-frozen anyway.
        let reset_done: bool = self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM app_state WHERE key = 'avatar_cache_reset_1')",
                [], |r| r.get(0),
            )
            .unwrap_or(false);
        if !reset_done {
            let _ = self.conn.execute("DELETE FROM image_cache WHERE key LIKE 'avatar:%'", []);
            let _ = self.conn.execute(
                "INSERT OR REPLACE INTO app_state (key, value) VALUES ('avatar_cache_reset_1', '1')",
                [],
            );
        }

        // Migration: AO3 bookmarks are rich objects — notes, own tags,
        // collections, private/rec flags (private defaults on, per the
        // app's privacy-first stance).
        self.conn.execute("ALTER TABLE bookmarks ADD COLUMN tag_string TEXT NOT NULL DEFAULT ''", []).ok();
        self.conn.execute("ALTER TABLE bookmarks ADD COLUMN collection_names TEXT NOT NULL DEFAULT ''", []).ok();
        self.conn.execute("ALTER TABLE bookmarks ADD COLUMN private INTEGER NOT NULL DEFAULT 1", []).ok();
        self.conn.execute("ALTER TABLE bookmarks ADD COLUMN rec INTEGER NOT NULL DEFAULT 0", []).ok();

        // Migration: add account_id column to bookmarks (idempotent)
        self.conn.execute("ALTER TABLE bookmarks ADD COLUMN account_id TEXT NOT NULL DEFAULT ''", []).ok();

        // Migration: add date_published column to works (idempotent)
        self.conn.execute("ALTER TABLE works ADD COLUMN date_published TEXT NOT NULL DEFAULT ''", []).ok();

        // Migration: AO3's own subscription record id (from unsubscribe form
        // actions) — lets unsubscribe POST directly without a page fetch.
        self.conn.execute("ALTER TABLE subscriptions ADD COLUMN ao3_id TEXT", []).ok();

        // Migration: rename old per-work subscription_snapshots to _old.
        // The new table (created above) stores one row per subscription.
        // For existing DBs the old table has the 3-column PK; renaming it
        // clears the way for the new schema.  Fresh DBs create the new
        // table directly and this rename is a harmless no-op.
        self.conn.execute(
            "ALTER TABLE subscription_snapshots RENAME TO subscription_snapshots_old",
            [],
        ).ok();
        // Re-create the new-schema table if the rename just consumed it.
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS subscriptions (
                sub_type TEXT NOT NULL,
                sub_id   TEXT NOT NULL,
                name     TEXT NOT NULL,
                PRIMARY KEY (sub_type, sub_id)
            );
            CREATE TABLE IF NOT EXISTS subscription_snapshots (
                sub_type     TEXT NOT NULL,
                sub_id       TEXT NOT NULL,
                date_updated TEXT NOT NULL,
                PRIMARY KEY (sub_type, sub_id)
            );
            CREATE TABLE IF NOT EXISTS subscription_works (
                sub_type TEXT NOT NULL,
                sub_id   TEXT NOT NULL,
                work_id  INTEGER NOT NULL,
                PRIMARY KEY (sub_type, sub_id, work_id)
            );
            CREATE TABLE IF NOT EXISTS followed_items (
                kind TEXT NOT NULL,
                name TEXT NOT NULL,
                PRIMARY KEY (kind, name)
            );"
        ).ok();

        // Migration: census metadata on subscription snapshots. total_works
        // is the listing's claimed count from the last check (NULL =
        // unknown); last_census_at is a unix-seconds string (NULL = never);
        // census_state is in-progress census JSON (NULL = none running).
        self.conn.execute("ALTER TABLE subscription_snapshots ADD COLUMN total_works INTEGER", []).ok();
        self.conn.execute("ALTER TABLE subscription_snapshots ADD COLUMN last_census_at TEXT", []).ok();
        self.conn.execute("ALTER TABLE subscription_snapshots ADD COLUMN census_state TEXT", []).ok();
        // Migration: when a full works crawl (Refresh Works) last completed
        // for this author/series — unix-seconds string, NULL = never. Drives
        // the drill-in staleness line ("refreshed 3d ago").
        self.conn.execute("ALTER TABLE subscription_snapshots ADD COLUMN works_crawled_at TEXT", []).ok();

        // Migration: works that a census confirmed are no longer listed on
        // AO3 (deleted, restricted, or moved to Anonymous). The cached copy
        // is retained everywhere; this only records the fact.
        self.conn.execute("ALTER TABLE works ADD COLUMN gone_from_ao3 INTEGER NOT NULL DEFAULT 0", []).ok();

        // Migration: series memberships parsed from the work page ('[]'
        // until the work is next fully fetched). Kept out of save_work —
        // listing blurbs don't carry series and would wipe it (same
        // rationale as gone_from_ao3 above); set_work_series writes it.
        self.conn.execute("ALTER TABLE works ADD COLUMN series_json TEXT NOT NULL DEFAULT '[]'", []).ok();

        // Migration: unix-seconds timestamp of the first time the user
        // opened this work's detail view in-app ('' = never). Kept out of
        // save_work like the columns above; feeds the What's New badge
        // (only never-viewed works count).
        self.conn.execute("ALTER TABLE works ADD COLUMN detail_viewed_at TEXT NOT NULL DEFAULT ''", []).ok();

        // Migration: UTC datetime of the last time the user opened a chapter
        // of this work ('' = never). Drives the Currently Reading sort.
        // Kept out of save_work like the columns above.
        self.conn.execute("ALTER TABLE works ADD COLUMN last_read_dt TEXT NOT NULL DEFAULT ''", []).ok();
        // Backfill: works read before last_read_dt existed inherit their
        // most recent progress write, so Currently Reading orders sensibly
        // on the first launch after the upgrade. Idempotent — only ever
        // touches rows still at ''.
        self.conn.execute(
            "UPDATE works SET last_read_dt = COALESCE(
                 (SELECT rp.updated_at FROM reading_progress rp WHERE rp.work_id = works.id), '')
             WHERE last_read_dt = ''", []).ok();

        // Migration: full user profiles + block/mute state on ao3_users.
        // pseuds and bio are JSON (bio is a serialized ContentBlock tree,
        // same encoding comments use). The *_ao3_id columns hold AO3's
        // record ids so undo can POST directly without a confirm-page fetch.
        for ddl in [
            "ALTER TABLE ao3_users ADD COLUMN numeric_id TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE ao3_users ADD COLUMN joined TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE ao3_users ADD COLUMN location TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE ao3_users ADD COLUMN birthday TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE ao3_users ADD COLUMN pseuds_json TEXT NOT NULL DEFAULT '[]'",
            "ALTER TABLE ao3_users ADD COLUMN bio_json TEXT NOT NULL DEFAULT '[]'",
            "ALTER TABLE ao3_users ADD COLUMN works_count INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE ao3_users ADD COLUMN series_count INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE ao3_users ADD COLUMN bookmarks_count INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE ao3_users ADD COLUMN collections_count INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE ao3_users ADD COLUMN gifts_count INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE ao3_users ADD COLUMN is_blocked INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE ao3_users ADD COLUMN block_ao3_id TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE ao3_users ADD COLUMN is_muted INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE ao3_users ADD COLUMN mute_ao3_id TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE ao3_users ADD COLUMN profile_fetched_at TEXT NOT NULL DEFAULT ''",
        ] {
            self.conn.execute(ddl, []).ok();
        }

        Ok(())
    }
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests;
