//! Lock discipline invariant: `client.blocking_read()` and
//! `storage.blocking_lock()` are safe ONLY on a thread that is not running
//! on `_runtime` — that's exactly the synchronous `#[uniffi::export]`
//! methods in this module, which UniFFI calls directly on the thread Swift
//! invoked them from. Every `blocking_*` call site in `core/src/api/` is one
//! of these plain `fn` exports; none are reachable from `run_on_runtime` or
//! any other code running on `_runtime`, so this holds today.
//!
//! Never mix `blocking_*` and async (`.lock().await` / `.read().await`)
//! acquisition of the same mutex within a single call path, and never call a
//! `blocking_*` method — directly or transitively — from inside a
//! `run_on_runtime` closure or any other future spawned on `_runtime`: both
//! panic or deadlock, since tokio's blocking acquisition methods assume they
//! are not themselves running inside the runtime they belong to.

use std::sync::Arc;
use tokio::sync::Mutex;

use crate::source::ao3::AO3Client;
use crate::error::AppError;
use crate::models::*;
use crate::storage::Storage;

mod account;
mod capabilities;
mod connection;
mod content_queue;
mod controls;
mod error;
mod follows;
mod helpers;
mod library;
mod library_query;
mod listing;
mod logs;
mod prefs;
mod records;
mod recovery;
mod social;
mod sources;
mod statistics;
mod cloud_sync;
mod upkeep;
mod users;
mod whats_new;
mod works;

pub use self::capabilities::{CapabilityError, PlatformCapabilities};
pub use self::error::*;
pub use self::controls::UWorkReaction;
pub use self::records::*;
pub(crate) use self::recovery::{with_recovery, with_recovery_as};
pub use self::recovery::RetrySafety;
pub use crate::events::OpKind;
use self::helpers::*;

type OperationTasks = std::collections::HashMap<u64, Vec<(u64, tokio::task::AbortHandle)>>;

/// Abort handles for in-flight tasks, keyed by the UI operation id that
/// requested them. One operation may spawn more than one task over its
/// life (a retry after reconnect), so each id holds a small list keyed
/// by the internal task id. Entries leave the map when their task
/// finishes; cancellation aborts and drops every task under the id.
#[derive(Default, Clone)]
pub(crate) struct OperationRegistry {
    inner: Arc<std::sync::Mutex<OperationTasks>>,
}

impl OperationRegistry {
    /// Track `handle` under `op_id`; returns the pair to hand back to
    /// `finished` once the task resolves.
    pub(crate) fn register(&self, op_id: u64, task_id: u64, handle: tokio::task::AbortHandle) -> (u64, u64) {
        let mut m = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        m.entry(op_id).or_default().push((task_id, handle));
        (op_id, task_id)
    }

    pub(crate) fn finished(&self, op_id: u64, task_id: u64) {
        let mut m = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tasks) = m.get_mut(&op_id) {
            tasks.retain(|(id, _)| *id != task_id);
            if tasks.is_empty() { m.remove(&op_id); }
        }
    }

    /// Abort every task registered under `op_id`. Returns how many were
    /// aborted (0 when the operation had already finished).
    pub(crate) fn cancel(&self, op_id: u64) -> usize {
        let mut m = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match m.remove(&op_id) {
            Some(tasks) => {
                let n = tasks.len();
                for (_, handle) in tasks { handle.abort(); }
                n
            }
            None => 0,
        }
    }

    #[cfg(test)]
    fn is_tracking(&self, op_id: u64) -> bool {
        self.inner.lock().unwrap().contains_key(&op_id)
    }
}

#[derive(uniffi::Object)]
pub struct AO3App {
    client: Arc<tokio::sync::RwLock<AO3Client>>,
    storage: Arc<Mutex<Storage>>,
    state_dir: String,
    timeout_secs: Arc<std::sync::atomic::AtomicU64>,
    /// Every in-flight operation, keyed by a process-unique id. A single
    /// Option slot here made overlapping operations uncancelable (only the
    /// latest was tracked) and `is_request_active` inaccurate.
    active_tasks: Arc<std::sync::Mutex<std::collections::HashMap<u64, tokio::task::AbortHandle>>>,
    next_task_id: Arc<std::sync::atomic::AtomicU64>,
    /// In-flight tasks keyed by the caller's operation id, so one UI
    /// surface can cancel exactly its own fetch (`cancel_operation`)
    /// without aborting every other in-flight task the way
    /// `cancel_request` does.
    ops: OperationRegistry,
    /// Lock-free mirrors of connection facts the UI polls constantly.
    /// `blocking_read()` on the client RwLock can stall the main thread:
    /// tokio's RwLock is write-preferring, so a queued writer
    /// (connect/rotate/disconnect) blocks new readers until in-flight
    /// fetches release their read guards — up to a full Tor round-trip.
    tor_connected: Arc<std::sync::atomic::AtomicBool>,
    socks_port: Arc<std::sync::atomic::AtomicU32>,
    /// Per-route timeout overrides, loaded from storage at open and shared
    /// into every client (current and future) — see
    /// `client::routes::ROUTES` for the catalog.
    route_timeouts: Arc<std::sync::Mutex<std::collections::HashMap<String, u64>>>,
    _runtime: Arc<tokio::runtime::Runtime>,
    /// One age-based works census per check cycle: keeps a fresh install (or
    /// a long-idle app) from crawling every subscription's full listing in a
    /// single cycle. Evidence-based censuses (count mismatches) ignore this.
    census_cycle_used: Arc<std::sync::atomic::AtomicBool>,
    /// Executed library works searches, handle-keyed: the ordered id list a
    /// search produced, held so pages hydrate by slicing instead of
    /// re-querying. Session state — never persisted, fresh per instance.
    library_searches: std::sync::Mutex<works::LibrarySearchCache>,
    /// Every source the app can read from (multi-source plan Area 4):
    /// AO3 and the other adapters behind the contract. Shared across
    /// lock/unlock like the client it wraps.
    sources: Arc<crate::source::SourceRegistry>,
    /// The content queue's worker for this instance's database. Aborted
    /// when the instance drops, so a lock releases the storage (and its
    /// key material) without waiting out a download in flight.
    content_worker: tokio::task::AbortHandle,
    /// The worker that rebuilds the library facts after the library
    /// changes (api/library_query.rs). Aborted with the instance.
    facts_worker: tokio::task::AbortHandle,
}

impl Drop for AO3App {
    fn drop(&mut self) {
        self.content_worker.abort();
        self.facts_worker.abort();
    }
}

impl AO3App {
    /// Shared block/mute toggle: flips the state AO3-side (kind is
    /// "blocked" or "muted") and mirrors the result onto the user's row.
    async fn toggle_user_moderation(&self, target: String, me: String, kind: &'static str)
        -> Result<bool, AO3Error> {
        self.run_on_runtime(move |client, storage| async move {
            let (target, _) = split_author_byline(&target);
            let (current, record_id) = {
                let s = storage.lock().await;
                let (flag, record) = if kind == "blocked" {
                    (crate::user_fields::UserField::Blocked, crate::user_fields::AO3_BLOCK_RECORD)
                } else {
                    (crate::user_fields::UserField::Muted, crate::user_fields::AO3_MUTE_RECORD)
                };
                s.get_ao3_user_record(&target)
                    .map(|u| (u.field(flag).is_some(), u.property(record).map(str::to_string)))
                    .unwrap_or((false, None))
            };
            let want = !current;

            let (target_for_fetch, me_for_fetch) = (target.clone(), me.clone());
            let (state, new_record) = with_recovery(client, storage.clone(), OpKind::Fetch { label: "moderation".to_string() }, RetrySafety::Idempotent,
                move |client| {
                    let (target, me) = (target_for_fetch.clone(), me_for_fetch.clone());
                    let record_id = record_id.clone();
                    async move {
                        client.read().await.set_user_moderation(&me, &target, kind, want, record_id.as_deref())
                            .await.map_err(AO3Error::from)
                    }
                }).await?;

            let s = storage.lock().await;
            if kind == "blocked" {
                log_db("set_user_block_state", s.set_user_block_state(&target, state, new_record.as_deref()));
            } else {
                log_db("set_user_mute_state", s.set_user_mute_state(&target, state, new_record.as_deref()));
            }
            Ok(state)
        }).await
    }

    /// Shared harness for every one-page listing fetch (browse, search, tag,
    /// author, series): runs `fetch` through the recovery engine (`key`
    /// doubles as its `OpKind::Fetch` label — the same key these screens
    /// already read their loading state by), caches every returned work
    /// (save_work also harvests tags for autocomplete). `fetch` returns
    /// (works, has_next_page, total_pages, total_works) and may run more
    /// than once — see `with_recovery`. `op_id`: a caller-obtained
    /// `new_operation_id` ties the fetch to the requesting view per the
    /// request-tracking standard; None = untracked (internal id).
    ///
    /// `follow_target` names the author or series a listing belongs to.
    /// When that target is followed and has a What's New baseline, the
    /// page goes through the check's own rules before it is cached
    /// (`diff_and_flag_works`): any listing fetch — Refresh Works, paging
    /// a drill-in — finds new and updated works the same way the What's
    /// New check does.
    async fn run_listing_fetch<F, Fut>(&self, key: &str, op_id: Option<u64>, follow_target: Option<FollowTarget>, fetch: F) -> Result<UPagedWorks, AO3Error>
    where
        F: Fn(Arc<tokio::sync::RwLock<AO3Client>>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<(Vec<WorkSummary>, bool, u32, Option<u32>), AO3Error>> + Send + 'static,
    {
        let kind = OpKind::Fetch { label: key.to_string() };
        // Registered under the caller's op id so `cancel_operation` can
        // abort the page in flight (a crawl's Cancel button).
        self.run_on_runtime_for(op_id, move |client, storage| async move {
            let (works, has_next, total, found) = recovery::with_recovery_as(
                client, storage.clone(),
                op_id.unwrap_or_else(crate::events::next_op_id),
                kind, RetrySafety::Idempotent, fetch).await?;
            let s = storage.lock().await;
            let flagged = match follow_target {
                Some(target) if s.is_followed(target).unwrap_or(false)
                    && s.get_follow_baseline(target).ok().flatten().is_some() =>
                    diff_and_flag_works(&s, &works, target.kind(), &s.follow_bridge_id(target), false).0,
                _ => Vec::new(),
            };
            let tx = s.begin_tx().map_err(AO3Error::from)?;
            let ids = save_listed_works(&s, &works);
            if !flagged.is_empty() {
                log_db("add_new_work_ids", s.add_new_work_ids(&flagged_row_ids(&s, &flagged)));
            }
            log_db("commit listing save", tx.commit());
            // Saved summaries carry their row ids; a summary that failed
            // to save is dropped rather than returned without an id.
            let works: Vec<UWorkSummary> = works.into_iter()
                .filter_map(|w| s.resolve_work(&w.source, &w.external_id)
                    .map(|id| s.get_work(id).ok().flatten().unwrap_or(WorkSummary { id, ..w })))
                .map(UWorkSummary::from)
                .collect();
            debug_assert!(works.len() <= ids.len() + works.len());
            Ok(UPagedWorks {
                works,
                has_next_page: has_next,
                total_pages: total,
                total_works: found,
            })
        }).await
    }

    /// Run a closure on our tokio runtime with timeout and cancellation.
    /// The closure receives the client and storage references.
    async fn run_on_runtime<T, F, Fut>(&self, f: F) -> Result<T, AO3Error>
    where
        T: Send + 'static,
        F: FnOnce(Arc<tokio::sync::RwLock<AO3Client>>, Arc<Mutex<Storage>>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<T, AO3Error>> + Send + 'static,
    {
        self.run_on_runtime_for(None, f).await
    }

    /// `run_on_runtime` for a UI-tracked operation: with `op_id` present the
    /// task is also registered under that id so `cancel_operation(op_id)`
    /// aborts it — and only it.
    async fn run_on_runtime_for<T, F, Fut>(&self, op_id: Option<u64>, f: F) -> Result<T, AO3Error>
    where
        T: Send + 'static,
        F: FnOnce(Arc<tokio::sync::RwLock<AO3Client>>, Arc<Mutex<Storage>>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<T, AO3Error>> + Send + 'static,
    {
        let _timeout_secs = self.timeout_secs.load(std::sync::atomic::Ordering::Relaxed);
        let client = self.client.clone();
        let storage = self.storage.clone();

        let handle = self._runtime.spawn(async move {
            f(client, storage).await
        });

        // Store abort handle for cancellation
        let abort = handle.abort_handle();
        let task_id = self.next_task_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        { self.active_tasks.lock().unwrap().insert(task_id, abort.clone()); }
        let op_entry = op_id.map(|id| self.ops.register(id, task_id, handle.abort_handle()));

        // If the awaiting side goes away first (Swift cancelled the async
        // call, so this future is dropped mid-await), the task must go
        // with it: a JoinHandle drop alone detaches the task, which then
        // runs to completion unseen with its id still registered.
        struct AbortOnDrop<'a> {
            app: &'a AO3App,
            task_id: u64,
            abort: tokio::task::AbortHandle,
            op_entry: Option<(u64, u64)>,
            finished: bool,
        }
        impl Drop for AbortOnDrop<'_> {
            fn drop(&mut self) {
                if self.finished { return; }
                self.abort.abort();
                self.app.active_tasks.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.task_id);
                if let Some((id, task)) = self.op_entry {
                    self.app.ops.finished(id, task);
                    crate::events::emit(crate::events::CoreEvent::OperationFinished {
                        id, outcome: crate::events::OpOutcome::Cancelled,
                    });
                    crate::events::untrack_operation(id);
                }
            }
        }
        let mut guard = AbortOnDrop { app: self, task_id, abort, op_entry, finished: false };

        // Await the JoinHandle — this works from any async context
        let result = handle.await;
        guard.finished = true;

        { self.active_tasks.lock().unwrap().remove(&task_id); }
        if let Some((id, task)) = op_entry { self.ops.finished(id, task); }

        // Persist any requests this operation made (durable audit log).
        self.flush_request_log();

        let outcome = match result {
            Ok(r) => r,
            Err(e) if e.is_cancelled() => {
                // An abort drops the recovery loop wherever it was, so it
                // never reached its own terminal emit — close the operation
                // out here or the UI keeps showing it in flight.
                if let Some(id) = op_id {
                    crate::events::emit(crate::events::CoreEvent::OperationFinished {
                        id, outcome: crate::events::OpOutcome::Cancelled,
                    });
                    crate::events::untrack_operation(id);
                }
                Err(AO3Error::Cancelled)
            }
            Err(e) => Err(AO3Error::Network { message: e.to_string() }),
        };

        // AO3 rejected the session — the cached token is dead. Purge it so
        // the UI can prompt for a manual sign-in. Purge failures are logged
        // and swallowed; they must not mask the SessionExpired error.
        if matches!(outcome, Err(AO3Error::SessionExpired)) {
            self.purge_expired_session().await;
        }

        outcome
    }

    /// Clear the dead auth cookies from the live jar and the active account
    /// row. Never sends a network request — expiry is only ever detected
    /// from a normal request's rejection.
    async fn purge_expired_session(&self) {
        self.client.read().await.clear_auth_cookies();
        let s = self.storage.lock().await;
        if let Ok(Some(account)) = s.get_active_account() {
            log_db("clear_account_cookies", s.clear_account_cookies(account.id));
        }
        log_info!("auth", "Session expired — cleared cached token; user must sign in again");
    }

    fn flush_request_log(&self) {
        flush_request_log_to(&self.storage);
    }
}

/// Persist the requests made since the last flush (durable audit log).
/// When the storage is busy the records go back on the buffer for the
/// next flush.
pub(super) fn flush_request_log_to(storage: &Arc<Mutex<Storage>>) {
    let records = crate::client::drain_request_records();
    if records.is_empty() { return; }
    let tuples: Vec<_> = records.into_iter().map(|r| (
        r.started_at_ms, r.method, r.url, r.status, r.duration_ms,
        r.request_bytes, r.response_bytes, r.error, r.payload, r.transport,
        r.source,
    )).collect();
    if let Ok(storage) = storage.try_lock() {
        let cap = upkeep::request_log_row_cap(&storage);
        log_db("insert_request_logs", storage.insert_request_logs(&tuples, cap));
    } else {
        for t in tuples.into_iter().rev() {
            crate::client::push_request_record(crate::client::RequestRecord {
                source: t.10, started_at_ms: t.0, method: t.1, url: t.2, status: t.3,
                duration_ms: t.4, request_bytes: t.5, response_bytes: t.6,
                error: t.7, payload: t.8, transport: t.9,
            });
        }
    }
}

#[cfg(test)]
mod operation_registry_tests {
    use super::OperationRegistry;
    use std::time::Duration;

    /// Two tracked operations in flight; cancelling one aborts only that
    /// one — the other runs to completion and the registry forgets both.
    #[tokio::test]
    async fn cancel_operation_aborts_only_its_own_task() {
        let ops = OperationRegistry::default();

        let slow = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            "slow"
        });
        let quick = tokio::spawn(async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            "quick"
        });
        let slow_entry = ops.register(1, 100, slow.abort_handle());
        let quick_entry = ops.register(2, 101, quick.abort_handle());
        assert!(ops.is_tracking(1) && ops.is_tracking(2));

        assert_eq!(ops.cancel(1), 1);
        assert!(!ops.is_tracking(1), "cancelled op leaves the registry");
        assert!(ops.is_tracking(2), "the other op is untouched");

        let slow_result = slow.await;
        assert!(slow_result.as_ref().err().is_some_and(|e| e.is_cancelled()),
                "cancelled op's task is aborted");
        ops.finished(slow_entry.0, slow_entry.1);

        assert_eq!(quick.await.unwrap(), "quick", "other op completes normally");
        ops.finished(quick_entry.0, quick_entry.1);
        assert!(!ops.is_tracking(2));

        assert_eq!(ops.cancel(2), 0, "cancelling a finished op is a no-op");
    }

    /// An operation whose task was replaced (retry) keeps both handles
    /// until each finishes; cancel covers all of them.
    #[tokio::test]
    async fn cancel_covers_every_task_under_the_operation() {
        let ops = OperationRegistry::default();
        let a = tokio::spawn(async { tokio::time::sleep(Duration::from_secs(30)).await; });
        let b = tokio::spawn(async { tokio::time::sleep(Duration::from_secs(30)).await; });
        ops.register(7, 1, a.abort_handle());
        ops.register(7, 2, b.abort_handle());
        assert_eq!(ops.cancel(7), 2);
        assert!(a.await.unwrap_err().is_cancelled());
        assert!(b.await.unwrap_err().is_cancelled());
    }
}
