//! DaemonState — aggregated per-mount handles for the dashboard IPC.
//!
//! Built once during `main.rs` mount setup and handed to the IPC server.
//! `snapshot()` walks every mount and produces a `DaemonStatus` suitable
//! for serialization over the socket.
use std::sync::Arc;
use std::future::Future;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::RwLock;

use stratosync_core::{
    ipc::{CacheStatus, DaemonStatus, HydrationStatus, MountStatus, PollerStatus, QueueStatus},
    state::StateDb,
    types::SyncStatus,
};

use crate::fuse::{HydrationTracker, HydrationWaiters};
use crate::sync::{Decisions, UploadQueue};

/// A single mount's live handles. Cheap to clone (all Arcs).
pub struct MountHandle {
    pub name:              String,
    pub remote:            String,
    pub mount_path:        String,
    pub quota_bytes:       u64,
    pub mount_id:          u32,
    pub db:                Arc<StateDb>,
    pub upload_queue:      Arc<UploadQueue>,
    pub poller_state:      Arc<RwLock<PollerStatus>>,
    pub hydration_waiters: HydrationWaiters,
    pub hydration_tracker: HydrationTracker,
    pub decisions:         Arc<Decisions>,
}

pub struct DaemonState {
    pub start_time: Instant,
    pub mounts:     Vec<MountHandle>,
}

impl DaemonState {
    pub fn new(mounts: Vec<MountHandle>) -> Self {
        Self { start_time: Instant::now(), mounts }
    }

    /// Collect a full status snapshot for every mount.
    pub async fn snapshot(&self) -> DaemonStatus {
        // Ask every upload queue at once: sequential requests let several
        // busy mounts add up past the dashboard's own fetch timeout.
        let queues = snapshot_all_queues(
            self.mounts.iter().map(|m| {
                let q = Arc::clone(&m.upload_queue);
                async move { q.snapshot().await }
            }).collect(),
            QUEUE_SNAPSHOT_TIMEOUT,
        ).await;
        let mut mounts = Vec::with_capacity(self.mounts.len());
        for (m, queue) in self.mounts.iter().zip(queues) {
            mounts.push(collect_mount_status(m, queue).await);
        }
        DaemonStatus {
            version:     env!("CARGO_PKG_VERSION").to_string(),
            pid:         std::process::id(),
            uptime_secs: self.start_time.elapsed().as_secs(),
            mounts,
        }
    }
}

/// How long `status` waits for the upload loop to answer a snapshot.
/// The loop runs conflict resolution inline, so it can be busy for as
/// long as a full download takes; status must not inherit that latency.
const QUEUE_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(1);

async fn queue_snapshot_or_busy(
    snapshot: impl Future<Output = QueueStatus>, limit: Duration,
) -> QueueStatus {
    match tokio::time::timeout(limit, snapshot).await {
        Ok(s) => s,
        Err(_) => {
            tracing::debug!(?limit, "upload queue snapshot timed out — reporting busy");
            QueueStatus { busy: true, ..Default::default() }
        }
    }
}

/// Snapshot several upload queues concurrently, each bounded by `limit`,
/// so the total wait is one `limit` regardless of how many are busy.
async fn snapshot_all_queues<F>(snapshots: Vec<F>, limit: Duration) -> Vec<QueueStatus>
where
    F: Future<Output = QueueStatus> + Send + 'static,
{
    let handles: Vec<_> = snapshots.into_iter()
        .map(|f| tokio::spawn(queue_snapshot_or_busy(f, limit)))
        .collect();
    let mut out = Vec::with_capacity(handles.len());
    for h in handles {
        out.push(h.await.unwrap_or_else(|e| {
            tracing::warn!("upload queue snapshot task failed: {e}");
            QueueStatus { busy: true, ..Default::default() }
        }));
    }
    out
}

async fn collect_mount_status(m: &MountHandle, mut queue: QueueStatus) -> MountStatus {
    let mut status_error = None;
    let mut known = |what: &str, r: anyhow::Result<u64>| r.unwrap_or_else(|e| {
        tracing::warn!(mount = %m.name, "status: {what}: {e:#}");
        status_error = Some(format!("{what}: {e:#}"));
        0
    });
    let cache = CacheStatus {
        used_bytes:   known("cache size", m.db.total_cache_bytes(m.mount_id).await),
        quota_bytes:  m.quota_bytes,
        pinned_count: known("pinned files", m.db.pinned_count(m.mount_id).await),
    };


    let poller = m.poller_state.read().await.clone();

    let hydration_active = known("downloads", m.db.count_by_status(m.mount_id, SyncStatus::Hydrating).await);
    let hydration_waiters: u64 = m.hydration_waiters.iter()
        .map(|r| r.value().len() as u64)
        .sum();
    let conflicts = known("conflicts", m.db.count_conflicts(m.mount_id).await);
    let health = m.db.get_mount_health(m.mount_id).await.unwrap_or_else(|e| {
        known("transfer health", Err(e));
        Default::default()
    });
    let hydration = HydrationStatus {
        active:               hydration_active,
        waiters:              hydration_waiters,
        consecutive_failures: health.consecutive_hydration_failures,
        last_error:           health.last_hydration_error,
        last_failure_unix:    health.last_hydration_failure_unix,
        in_flight:            m.hydration_tracker.snapshot(),
    };
    // Inject upload health into the queue snapshot — the upload queue
    // doesn't see the DB row itself, so we splice it in here right next
    // to the hydration twin so the same get_mount_health call serves
    // both directions.
    queue.consecutive_failures = health.consecutive_upload_failures;
    queue.last_error           = health.last_upload_error;
    queue.last_failure_unix    = health.last_upload_failure_unix;

    MountStatus {
        name:       m.name.clone(),
        remote:     m.remote.clone(),
        mount_path: m.mount_path.clone(),
        cache, queue, poller, hydration, conflicts, status_error,
    }
}

/// Convenience: current unix-epoch seconds.
#[allow(dead_code)]
pub fn now_unix() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// The queue snapshot travels through the upload loop's trigger
    /// channel, and that loop runs conflict resolution inline. While it
    /// is busy the snapshot never answers — and the whole `status` IPC
    /// (dashboard, tray) used to hang with it. A busy queue must
    /// produce a bounded, explicitly flagged reply instead.
    #[tokio::test]
    async fn queue_snapshot_times_out_as_busy() {
        let s = queue_snapshot_or_busy(std::future::pending(), Duration::from_millis(50)).await;
        assert!(s.busy, "unanswered snapshot must be reported as busy, not hang");
    }

    #[tokio::test]
    async fn queue_snapshot_passes_through_when_answered() {
        let ready = async { QueueStatus { pending: 7, ..Default::default() } };
        let s = queue_snapshot_or_busy(ready, Duration::from_secs(1)).await;
        assert!(!s.busy);
        assert_eq!(s.pending, 7);
    }
    /// Three busy mounts used to cost 3 × the per-queue limit, reaching
    /// the dashboard's own 3 s fetch timeout — so it reported "did not
    /// respond" instead of "busy". All snapshots share one deadline.
    #[tokio::test]
    async fn busy_snapshots_across_mounts_share_one_deadline() {
        let started = std::time::Instant::now();
        let futs: Vec<_> = (0..3).map(|_| std::future::pending::<QueueStatus>()).collect();
        let got = snapshot_all_queues(futs, Duration::from_millis(200)).await;
        assert_eq!(got.len(), 3);
        assert!(got.iter().all(|q| q.busy));
        assert!(started.elapsed() < Duration::from_millis(500),
            "took {:?}; snapshots must run concurrently", started.elapsed());
    }
}
