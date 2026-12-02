//! Keeping what local hits use alive on a remote whose objects expire
//! (`cache.remote_refresh_age_secs`).
//!
//! A writer uploads only what it compiles, so an entry every machine already
//! holds is never uploaded again, and a lifecycle rule that deletes objects a
//! set time after their upload takes it from the remote for good. A local hit
//! of an entry the writer would upload therefore sends a hint
//! (`Request::RefreshRemote`) once the store has not seen the entry on the
//! remote for the refresh age. The daemon queues hints in memory, checks a
//! few at once at a capped rate, and for each looks at the pack's upload
//! time: a missing entry is uploaded as after a compile, a fresh one has its
//! time noted, and an older one is renewed in place (the same bytes, a new
//! upload time). Hints are not persisted: one lost with the daemon comes back
//! with the entry's next hit.

use super::*;

/// Hints waiting for the refresh worker; one past this is dropped and comes
/// back with the entry's next hit.
pub(crate) const REFRESH_QUEUE_CAPACITY: usize = 20_000;

/// Refresh hints and the worker's counters.
#[derive(Default)]
pub(crate) struct RefreshQueue {
    waiting: Mutex<Waiting>,
    wake: tokio::sync::Notify,
    in_flight: AtomicU64,
    checked: AtomicU64,
    renewed: AtomicU64,
    uploaded: AtomicU64,
    dropped: AtomicU64,
    /// The remote refused a renewal outright (no transport fault: a key
    /// without the permission, say). Entries are then only uploaded when
    /// missing, so a refusal is not asked again for every entry.
    renew_refused: AtomicBool,
}

#[derive(Default)]
struct Waiting {
    order: VecDeque<RefreshRemoteRequest>,
    /// The keys waiting and the ones being checked.
    keys: HashSet<String>,
}

impl RefreshQueue {
    /// Queue a hint. A key already waiting or being checked is not queued
    /// again; a full queue drops the hint.
    pub(crate) fn push(&self, request: RefreshRemoteRequest) {
        let Ok(mut waiting) = self.waiting.lock() else {
            return;
        };
        if waiting.keys.contains(&request.key) {
            return;
        }
        if waiting.order.len() >= REFRESH_QUEUE_CAPACITY {
            drop(waiting);
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        waiting.keys.insert(request.key.clone());
        waiting.order.push_back(request);
        drop(waiting);
        self.wake.notify_one();
    }

    async fn next(&self) -> RefreshRemoteRequest {
        loop {
            let woken = self.wake.notified();
            if let Some(request) = self.pop() {
                return request;
            }
            woken.await;
        }
    }

    fn pop(&self) -> Option<RefreshRemoteRequest> {
        let mut waiting = self.waiting.lock().ok()?;
        let request = waiting.order.pop_front()?;
        self.in_flight.fetch_add(1, Ordering::Relaxed);
        Some(request)
    }

    /// The check of `key` ended: a later hit may queue it again.
    fn finish(&self, key: &str) {
        if let Ok(mut waiting) = self.waiting.lock() {
            waiting.keys.remove(key);
        }
        self.in_flight.fetch_sub(1, Ordering::Relaxed);
    }

    pub(crate) fn stats(&self) -> kache_protocol::RefreshStats {
        let waiting = self
            .waiting
            .lock()
            .map(|waiting| waiting.order.len() as u64)
            .unwrap_or(0);
        kache_protocol::RefreshStats {
            pending: waiting + self.in_flight.load(Ordering::Relaxed),
            checked: self.checked.load(Ordering::Relaxed),
            renewed: self.renewed.load(Ordering::Relaxed),
            uploaded: self.uploaded.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
        }
    }
}

/// The checks' pace: `per_hour` a token bucket refills, holding at most a
/// minute's worth, so a burst of hints after a quiet spell starts at once and
/// a long backlog drains at the cap. 0: no cap.
struct Pace {
    per_second: f64,
    burst: f64,
    tokens: f64,
    at: Instant,
}

impl Pace {
    fn new(per_hour: u32, now: Instant) -> Self {
        let burst = (f64::from(per_hour) / 60.0).max(1.0);
        Self {
            per_second: f64::from(per_hour) / 3600.0,
            burst,
            tokens: burst,
            at: now,
        }
    }

    /// Take a token for one check at `now`: how long to wait before it.
    fn take(&mut self, now: Instant) -> Duration {
        if self.per_second <= 0.0 {
            return Duration::ZERO;
        }
        let refill = now.saturating_duration_since(self.at).as_secs_f64() * self.per_second;
        self.at = now;
        self.tokens = (self.tokens + refill).min(self.burst) - 1.0;
        if self.tokens >= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(-self.tokens / self.per_second)
        }
    }
}

/// Checks in flight at once: a quarter of the remote's network slots
/// (`cache.s3_concurrency`), at least one and at most eight, so demand
/// restores keep the rest. A check is one or two round trips (a HEAD, and a
/// copy when it renews): one at a time held a worker to about one entry a
/// second against a remote 300 ms away, under the pace a large store needs.
fn refresh_concurrency(s3_concurrency: u32) -> usize {
    (s3_concurrency as usize / 4).clamp(1, 8)
}

/// Check the queued hints, a few at once ([`refresh_concurrency`]), each
/// started at the configured pace, until the daemon stops (the task is
/// aborted, and the checks it started with it; what waits is dropped).
pub(super) async fn run_refresh_worker(daemon: Arc<Daemon>) {
    let mut pace = Pace::new(daemon.config.remote_refresh_per_hour, Instant::now());
    let slots = Arc::new(tokio::sync::Semaphore::new(refresh_concurrency(
        daemon.config.s3_concurrency,
    )));
    let mut checks = tokio::task::JoinSet::new();
    loop {
        let request = daemon.refresh.next().await;
        let wait = pace.take(Instant::now());
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
        let Ok(slot) = Arc::clone(&slots).acquire_owned().await else {
            return;
        };
        while checks.try_join_next().is_some() {}
        let daemon = Arc::clone(&daemon);
        checks.spawn(async move {
            daemon.refresh_entry(&request).await;
            daemon.refresh.finish(&request.key);
            drop(slot);
        });
    }
}

fn unix_now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0)
}

impl Daemon {
    /// Whether this daemon refreshes what hits use: a writable remote and a
    /// refresh age.
    pub(crate) fn refreshes_remote(&self) -> bool {
        self.config.remote_refresh_age_secs > 0
            && self.config.remote.is_some()
            && !self.config.remote_readonly
    }

    /// Take a hit's refresh hint (`Request::RefreshRemote`), answered at
    /// once; ignored when this daemon does not refresh.
    pub(crate) fn handle_refresh_remote(&self, request: RefreshRemoteRequest) -> Response {
        if !crate::cache_key::is_valid_cache_key(&request.key) {
            return Response::err("invalid cache key");
        }
        if !crate::cache_key::is_valid_crate_name(&request.crate_name) {
            return Response::err("invalid crate name");
        }
        if self.refreshes_remote() && !kache_format::is_checkout_key(&request.key) {
            self.refresh.push(request);
        }
        Response::ok()
    }

    /// Record that the remote's pack of `key` was uploaded or renewed at
    /// `put_at` (unix seconds); written with the hit stamps.
    pub(super) fn note_remote_put(&self, key: &str, put_at: i64) {
        if !self.refreshes_remote() {
            return;
        }
        if let Ok(mut pending) = self.pending_remote_puts.lock()
            && (pending.len() < MAX_PENDING_HIT_STAMPS || pending.contains_key(key))
        {
            pending.insert(key.to_owned(), put_at);
        }
    }

    /// Write the upload times noted since the last call
    /// ([`Store::stamp_remote_puts`]); the ones the index refused go back.
    pub(super) fn flush_remote_puts(&self) {
        let batch: Vec<(String, i64)> = match self.pending_remote_puts.lock() {
            Ok(mut pending) if !pending.is_empty() => pending.drain().collect(),
            _ => return,
        };
        let written = match self.with_stamp_store(|store| Ok(store.stamp_remote_puts(&batch))) {
            Ok(Ok(())) => return,
            Ok(Err(left)) => left.written,
            Err(error) => {
                tracing::debug!("remote upload times not written yet: {error:#}");
                0
            }
        };
        if let Ok(mut pending) = self.pending_remote_puts.lock() {
            for (key, put_at) in batch.into_iter().skip(written) {
                if pending.len() >= MAX_PENDING_HIT_STAMPS {
                    break;
                }
                pending.entry(key).or_insert(put_at);
            }
        }
    }

    /// Look at the remote's pack of one hinted entry and upload, renew or
    /// note it. Background work: admitted only while the write direction is
    /// healthy, and a failure is the breaker's to judge, never retried here.
    async fn refresh_entry(self: &Arc<Self>, request: &RefreshRemoteRequest) {
        if self.pending_uploads.read().await.contains(&request.key) {
            // A compile's upload of it is on its way.
            return;
        }
        let key_short = key_prefix(&request.key);
        let Some(breaker) = self
            .remote_breaker
            .try_acquire_speculative(RemoteOperation::UploadHead)
        else {
            self.refresh.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let deadline = RemoteDeadline::from_secs(self.config.remote_restore_timeout_secs);
        let stat = deadline
            .run("refresh HEAD", async {
                let remote = self.cache_remote().await?;
                let _permit = self
                    .s3_semaphore
                    .acquire()
                    .await
                    .map_err(|_| anyhow::anyhow!("remote semaphore closed"))?;
                remote.stat_entry(&request.key, &request.crate_name).await
            })
            .await;
        let stat = match stat {
            Ok(stat) => {
                breaker.success();
                stat
            }
            Err(error) => {
                let class = classify_remote_error(&error);
                breaker.failure(
                    class,
                    &format!("refresh HEAD failed ({class:?}): {error:#}"),
                );
                tracing::debug!(key = key_short, "refresh HEAD failed: {error:#}");
                return;
            }
        };
        self.refresh.checked.fetch_add(1, Ordering::Relaxed);
        let now = unix_now_secs();
        let Some(stat) = stat else {
            self.refresh_upload(request).await;
            return;
        };
        let written_at = stat
            .written_at
            .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|at| at.as_secs() as i64);
        let age = self.config.remote_refresh_age_secs as i64;
        match (written_at, stat.size) {
            (Some(at), _) if now.saturating_sub(at) < age => self.note_remote_put(&request.key, at),
            (Some(_), Some(size)) if !self.refresh.renew_refused.load(Ordering::Relaxed) => {
                self.refresh_renew(request, size, deadline).await;
            }
            // The store does not say when, or cannot renew: the pack is
            // there now, and the next look is a refresh age away.
            _ => self.note_remote_put(&request.key, now),
        }
    }

    async fn refresh_renew(
        self: &Arc<Self>,
        request: &RefreshRemoteRequest,
        size: u64,
        deadline: RemoteDeadline,
    ) {
        let key_short = key_prefix(&request.key);
        let Some(breaker) = self
            .remote_breaker
            .try_acquire_speculative(RemoteOperation::UploadPut)
        else {
            self.refresh.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let renewal = deadline
            .run("refresh renew", async {
                let remote = self.cache_remote().await?;
                let _permit = self
                    .s3_semaphore
                    .acquire()
                    .await
                    .map_err(|_| anyhow::anyhow!("remote semaphore closed"))?;
                remote
                    .renew_entry(
                        &request.key,
                        &request.crate_name,
                        size,
                        self.config.remote_key_listing,
                    )
                    .await
            })
            .await;
        match renewal {
            Ok(crate::remote_backend::Renewal::Renewed) => {
                breaker.success();
                self.refresh.renewed.fetch_add(1, Ordering::Relaxed);
                self.note_remote_put(&request.key, unix_now_secs());
            }
            Ok(crate::remote_backend::Renewal::Missing) => {
                breaker.success();
                self.refresh_upload(request).await;
            }
            Ok(crate::remote_backend::Renewal::Unsupported) => {
                breaker.success();
                self.note_remote_put(&request.key, unix_now_secs());
            }
            Err(error) => {
                let class = classify_remote_error(&error);
                if class.is_retryable() {
                    breaker.failure(
                        class,
                        &format!("refresh renew failed ({class:?}): {error:#}"),
                    );
                    tracing::debug!(key = key_short, "refresh renew failed: {error:#}");
                } else if !self.refresh.renew_refused.swap(true, Ordering::Relaxed) {
                    // A speculative permit dropped unfinished leaves the
                    // breaker as it was: a refused renewal says nothing of
                    // the uploads.
                    tracing::warn!(
                        "the remote refused to renew an entry in place, so entries are only \
                         uploaded again once they expire: {error:#}"
                    );
                }
            }
        }
    }

    /// Upload a hinted entry the remote does not hold, as after a compile
    /// (create-only, so a writer that got there first keeps its pack).
    async fn refresh_upload(self: &Arc<Self>, request: &RefreshRemoteRequest) {
        let entry_dir = self.config.store_dir().join(&request.key);
        if !entry_dir.join("meta.json").is_file() {
            // Evicted since the hit.
            return;
        }
        let job = UploadJob {
            key: request.key.clone(),
            entry_dir: entry_dir.display().to_string(),
            crate_name: request.crate_name.clone(),
            client_epoch: 0,
            client_version: None,
        };
        if self.do_upload(&job).await.ok {
            self.refresh.uploaded.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A backlog drains at the cap after a minute's burst, and a quiet spell
    /// refills the burst, never more.
    #[test]
    fn the_pace_allows_a_minutes_burst_then_the_hourly_rate() {
        let start = Instant::now();
        let mut pace = Pace::new(3600, start);
        for _ in 0..60 {
            assert_eq!(pace.take(start), Duration::ZERO);
        }
        let wait = pace.take(start);
        assert!(
            (wait.as_secs_f64() - 1.0).abs() < 1e-6,
            "one a second after the burst: {wait:?}"
        );
        let later = start + Duration::from_secs(3600);
        for _ in 0..60 {
            assert_eq!(pace.take(later), Duration::ZERO);
        }
        assert!(!pace.take(later).is_zero());
        let mut unlimited = Pace::new(0, start);
        for _ in 0..10_000 {
            assert_eq!(unlimited.take(start), Duration::ZERO);
        }
    }

    /// Checks run a few at once, so a hint for a key being checked must not
    /// start a second check of it (a second HEAD and copy) until the first
    /// ends.
    #[test]
    fn a_key_is_queued_again_only_after_its_check_ends() {
        let hint = |key: &str| RefreshRemoteRequest {
            key: key.repeat(64),
            crate_name: "foo".into(),
        };
        let queue = RefreshQueue::default();
        queue.push(hint("a"));
        queue.push(hint("a"));
        assert_eq!(queue.stats().pending, 1, "a waiting key is queued once");
        let checking = queue.pop().expect("the hint waits");
        queue.push(hint("a"));
        assert!(queue.pop().is_none(), "a key being checked is not queued");
        assert_eq!(queue.stats().pending, 1, "the check is pending");
        queue.finish(&checking.key);
        assert_eq!(queue.stats().pending, 0);
        queue.push(hint("a"));
        assert!(queue.pop().is_some(), "a key whose check ended is queued");
    }
}
