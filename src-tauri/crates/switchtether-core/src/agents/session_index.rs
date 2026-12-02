//! The desktop's session index (every agent's history, from CC Switch's session scan) as the
//! session list reads it: one scan at a time, and an answer at once from the last scan while a
//! newer one runs.
//!
//! The scan reads every agent's transcripts and took seconds on a real machine; each phone screen
//! (Home, Sessions, notifications) asked for the list at about the same moment, and each request
//! ran its own scan. Live sessions do not come from here (they come from the agents' live
//! registries and are current on every request), so a list served from a scan a few seconds old
//! only shows a just-ended conversation in history a little later.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::backend::IndexedSession;

/// Younger than this, the last scan is the answer.
pub(crate) const FRESH: Duration = Duration::from_secs(15);
/// Older than [`FRESH`] but younger than this, the last scan is the answer while a new one runs
/// in the background; older still, the caller waits for a new scan.
pub(crate) const STALE_LIMIT: Duration = Duration::from_secs(10 * 60);

struct Snapshot {
    at: Instant,
    /// [`SessionIndex::generation`] when the scan started.
    generation: u64,
    items: Arc<Vec<IndexedSession>>,
}

#[derive(Default)]
pub(crate) struct SessionIndex {
    last: Mutex<Option<Snapshot>>,
    /// Bumped by [`Self::invalidate`]: a scan that started before does not count as fresh.
    generation: AtomicU64,
    /// One scan at a time; callers that need a fresh one wait for it and share its result.
    scanning: tokio::sync::Mutex<()>,
    background: AtomicBool,
}

impl SessionIndex {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// The next read scans again (a caller that knows a file just appeared).
    pub(crate) fn invalidate(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    /// The last scan, however old (never scans).
    pub(crate) fn peek(&self) -> Option<Arc<Vec<IndexedSession>>> {
        self.last.lock().as_ref().map(|s| s.items.clone())
    }

    /// The index: the last scan when it is fresh, or (stale) while a background scan replaces it;
    /// otherwise a new scan, shared with every caller that asks meanwhile.
    pub(crate) async fn get<F, Fut>(self: &Arc<Self>, scan: F) -> Arc<Vec<IndexedSession>>
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Vec<IndexedSession>> + Send + 'static,
    {
        let generation = self.generation.load(Ordering::SeqCst);
        let stale = {
            let last = self.last.lock();
            match last.as_ref() {
                Some(s) if s.generation == generation && s.at.elapsed() < FRESH => {
                    return s.items.clone();
                }
                Some(s) if s.generation == generation && s.at.elapsed() < STALE_LIMIT => {
                    Some(s.items.clone())
                }
                _ => None,
            }
        };
        if let Some(items) = stale {
            if !self.background.swap(true, Ordering::SeqCst) {
                let me = self.clone();
                tokio::spawn(async move {
                    me.scan(&scan, generation).await;
                    me.background.store(false, Ordering::SeqCst);
                });
            }
            return items;
        }
        self.scan(&scan, generation).await
    }

    /// Scans unless a scan that started at [`generation`] or later finished while waiting.
    async fn scan<F, Fut>(&self, scan: &F, generation: u64) -> Arc<Vec<IndexedSession>>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Vec<IndexedSession>>,
    {
        let _one = self.scanning.lock().await;
        if let Some(s) = self.last.lock().as_ref() {
            if s.generation >= generation && s.at.elapsed() < FRESH {
                return s.items.clone();
            }
        }
        let started = self.generation.load(Ordering::SeqCst);
        let items = Arc::new(scan().await);
        *self.last.lock() = Some(Snapshot {
            at: Instant::now(),
            generation: started,
            items: items.clone(),
        });
        items
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn row(id: &str) -> IndexedSession {
        IndexedSession {
            provider_id: "claude".into(),
            session_id: id.into(),
            title: None,
            summary: None,
            project_dir: None,
            created_at_ms: None,
            last_active_at_ms: None,
            source_path: None,
            resume_command: None,
        }
    }

    /// A scan that takes `ms` and answers with the number of scans so far as the only row id.
    fn counting(
        calls: Arc<AtomicUsize>,
        ms: u64,
    ) -> impl Fn() -> std::pin::Pin<Box<dyn Future<Output = Vec<IndexedSession>> + Send>>
           + Send
           + Sync
           + 'static {
        move || {
            let calls = calls.clone();
            Box::pin(async move {
                let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                tokio::time::sleep(Duration::from_millis(ms)).await;
                vec![row(&n.to_string())]
            })
        }
    }

    #[tokio::test]
    async fn concurrent_reads_share_one_scan() {
        let idx = SessionIndex::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let reads = (0..5).map(|_| {
            let idx = idx.clone();
            let scan = counting(calls.clone(), 50);
            tokio::spawn(async move { idx.get(scan).await })
        });
        for r in futures::future::join_all(reads).await {
            assert_eq!(r.unwrap()[0].session_id, "1");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // Fresh: no new scan.
        idx.get(counting(calls.clone(), 0)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stale_index_answers_at_once_while_a_new_scan_runs() {
        let idx = SessionIndex::new();
        let calls = Arc::new(AtomicUsize::new(0));
        idx.get(counting(calls.clone(), 0)).await;
        // Paused clock: tokio time moves, std Instant does not, so age the snapshot by hand.
        idx.last.lock().as_mut().unwrap().at -= FRESH + Duration::from_secs(1);
        let first = idx.get(counting(calls.clone(), 3_000)).await;
        assert_eq!(
            first[0].session_id, "1",
            "the last scan answers without waiting"
        );
        // A second read meanwhile does not start another background scan.
        idx.get(counting(calls.clone(), 3_000)).await;
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(idx.peek().unwrap()[0].session_id, "2");
    }

    #[tokio::test]
    async fn invalidate_forces_a_new_scan_even_when_fresh() {
        let idx = SessionIndex::new();
        let calls = Arc::new(AtomicUsize::new(0));
        idx.get(counting(calls.clone(), 0)).await;
        idx.invalidate();
        let after = idx.get(counting(calls.clone(), 0)).await;
        assert_eq!(after[0].session_id, "2");
        // Too old to serve stale: the caller waits for a new scan.
        idx.last.lock().as_mut().unwrap().at -= STALE_LIMIT;
        let old = idx.get(counting(calls.clone(), 0)).await;
        assert_eq!(old[0].session_id, "3");
    }
}
