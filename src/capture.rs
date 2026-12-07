//! Two capture workers, one scheduler/publisher. Failed or obsolete results
//! never replace a good frame. Visibility controls work, not cache lifetime.
use crate::{ffi, util};
use crate::state::{Core, MainCmd};
use std::collections::{HashMap, HashSet};
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, OnceLock, mpsc};
use std::time::{Duration, Instant};

static WAKE: OnceLock<mpsc::SyncSender<()>> = OnceLock::new();
pub fn wake() { if let Some(tx) = WAKE.get() { let _ = tx.try_send(()); } }

pub struct Thumb {
    pub image: ffi::CgImage,
    pub at: Instant,
    pub gen: u64,
    pub epoch: u64,
    pub used: Instant,
    pub bytes: usize,
    pub pid: i32,
    pub resolution: usize,
}
impl Drop for Thumb {
    fn drop(&mut self) { unsafe { ffi::cf_release(self.image.0) }; }
}

pub struct ThumbCache {
    entries: HashMap<u32, Thumb>,
    fallback: HashMap<u32, Thumb>,
    pub epoch: u64,
    pub paused: bool,
    pub resume_at: Instant,
}
impl Deref for ThumbCache {
    type Target = HashMap<u32, Thumb>;
    fn deref(&self) -> &Self::Target { &self.entries }
}
impl DerefMut for ThumbCache {
    fn deref_mut(&mut self) -> &mut Self::Target { &mut self.entries }
}
impl Default for ThumbCache { fn default() -> Self { Self::new() } }
impl ThumbCache {
    pub fn new() -> Self {
        Self { entries: HashMap::new(), fallback: HashMap::new(), epoch: 0, paused: false, resume_at: Instant::now() }
    }
    /// Display may use an old epoch: epoch only gates capture publication.
    /// Never show another process's pixels after a window id is reused.
    pub fn preview(&self, id: u32, pid: i32) -> Option<&Thumb> {
        self.entries.get(&id).filter(|th| th.pid == pid)
            .or_else(|| self.fallback.get(&id).filter(|th| th.pid == pid))
    }

    pub fn touch_preview(&mut self, id: u32, pid: i32, now: Instant) -> Option<&Thumb> {
        if let Some(th) = self.entries.get_mut(&id).filter(|th| th.pid == pid) { th.used = now; }
        if let Some(th) = self.fallback.get_mut(&id).filter(|th| th.pid == pid) { th.used = now; }
        self.preview(id, pid)
    }

    pub fn preview_ids(&self) -> HashSet<u32> {
        self.entries.keys().chain(self.fallback.keys()).copied().collect()
    }

    fn publish_fallback(&mut self, job: Job, image: Option<Thumb>) {
        if !self.accepts(job.epoch) { return; }
        // A reused window id must not keep a fallback for its previous owner.
        if self.fallback.get(&job.id).is_some_and(|th| th.pid != job.pid) { self.fallback.remove(&job.id); }
        if let Some(image) = image { self.fallback.insert(job.id, image); }
    }

    /// Called on main without Core held. The same write lock serializes this
    /// invalidation with publication, so no stale worker can overwrite it.
    pub fn invalidate(&mut self, paused: bool) {
        self.epoch = self.epoch.wrapping_add(1);
        self.paused = paused;
        self.resume_at = Instant::now() + Duration::from_millis(300);
    }
    fn accepts(&self, epoch: u64) -> bool { !self.paused && self.epoch == epoch }

    fn publish(&mut self, job: Job, image: Option<Thumb>) -> bool {
        if !self.accepts(job.epoch) { return false; }
        if let Some(image) = image {
            self.entries.insert(job.id, image);
            true
        } else { false }
    }

    fn publish_frame(&mut self, job: Job, image: Option<Thumb>, fallback: Option<Thumb>) -> bool {
        if !self.publish(job,image) { return false; }
        self.publish_fallback(job,fallback);
        true
    }

    /// Dormant Spaces retain good frames under a hard pixel-byte budget.
    /// Prefer active windows, but even those cannot exceed the hard cap.
    pub fn prune(&mut self, active: &HashSet<u32>, now: Instant) -> usize {
        self.prune_prioritized(active, active, now)
    }

    fn prune_prioritized(&mut self, active: &HashSet<u32>, priority: &HashSet<u32>, now: Instant) -> usize {
        let before = self.len();
        // Last-good small previews have no time expiry. Bound them separately,
        // preferring current windows, so periodic refresh cannot erase a Space.
        let mut fallback_bytes: usize = self.fallback.values().map(|th| th.bytes).sum();
        if fallback_bytes > FALLBACK_BYTES {
            let mut order: Vec<_> = self.fallback.iter().map(|(id,th)|
                (*id, priority.contains(id), active.contains(id), th.used)).collect();
            order.sort_by_key(|&(id,priority,active,used)| (priority,active,used,id));
            for (id,_,_,_) in order {
                if fallback_bytes <= FALLBACK_BYTES { break; }
                if let Some(th) = self.fallback.remove(&id) { fallback_bytes -= th.bytes; }
            }
        }
        // TTL is allowed to remove a detailed frame only after a usable
        // same-owner fallback exists. A failed downscale must not turn expiry
        // into loss of the last successful image. Budget pressure is separate.
        let fallback = &self.fallback;
        self.entries.retain(|id, th| active.contains(id)
            || now.saturating_duration_since(th.used) < CACHE_TTL
            || !fallback.get(id).is_some_and(|small| small.pid == th.pid));
        let mut total: usize = self.values().map(|th| th.bytes).sum();
        if total > PRIMARY_BYTES {
            let mut order: Vec<_> = self.iter().map(|(id, th)| (*id, priority.contains(id), active.contains(id), th.used)).collect();
            order.sort_by_key(|(_, priority, active, used)| (*priority, *active, *used));
            for (id, _, _, _) in order {
                if total <= PRIMARY_BYTES { break; }
                if let Some(th) = self.entries.remove(&id) { total -= th.bytes; }
            }
        }
        before - self.len()
    }
}
const CACHE_BYTES: usize = 32 * 1024 * 1024;
const FALLBACK_BYTES: usize = 8 * 1024 * 1024;
const PRIMARY_BYTES: usize = CACHE_BYTES - FALLBACK_BYTES;
const FALLBACK_IMAGE_BYTES: usize = 128 * 1024;
const FALLBACK_HEIGHT: usize = 128;
const CACHE_TTL: Duration = Duration::from_secs(300);
static GEN: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy)]
struct Job { id: u32, pid: i32, epoch: u64, height: usize, budget: usize }
struct ResultFrame { job: Job, image: Option<Thumb>, fallback: Option<Thumb>, size: (usize, usize), dark: bool, elapsed: Duration }

#[derive(Clone, Copy)]
struct Retry { failures: u32, at: Instant }
impl Retry {
    fn failed(previous: Option<Self>, now: Instant) -> Self {
        let failures = previous.map_or(1, |p| p.failures.saturating_add(1));
        let delay = match failures { 1 => 200, 2 => 500, 3 => 1000, 4 => 2000, _ => 5000 };
        Self { failures, at: now + Duration::from_millis(delay) }
    }
}

fn capture_due(th: Option<&Thumb>, retry: Option<&Retry>, pid: i32,
    epoch: u64, now: Instant, interval: Duration) -> bool {
    if let Some(retry) = retry {
        now >= retry.at || (retry.failures == 0
            && th.is_none_or(|th| th.pid != pid || th.epoch != epoch || now.duration_since(th.at) >= interval))
    } else {
        th.is_none_or(|th| th.pid != pid || th.epoch != epoch || now.duration_since(th.at) >= interval)
    }
}

/// Reserve up to 6MiB for three focused cards; distribute the rest across all
/// active windows. Actual capture dimensions also obey each job's byte cap.
fn preview_budget(count: usize, preferred: usize, important: bool) -> (usize, usize) {
    if important { return (preferred, 2*1024*1024); }
    let bytes=(PRIMARY_BYTES-6*1024*1024)/count.max(1);
    (((bytes as f64/12.0).sqrt() as usize).min(preferred).max(1),bytes.max(4))
}

pub fn start(cfg: crate::config::Config, shared: Arc<Mutex<Core>>,
    thumbs: Arc<RwLock<ThumbCache>>, thumb_px_h: usize) {
    let (wake_tx, wake_rx) = mpsc::sync_channel(1);
    let _ = WAKE.set(wake_tx);
    let (tx, rx) = mpsc::sync_channel::<Job>(2);
    let rx = Arc::new(Mutex::new(rx));
    let (done_tx, done_rx) = mpsc::channel::<ResultFrame>();
    for _ in 0..2 {
        let rx = rx.clone();
        let done = done_tx.clone();
        let cache = thumbs.clone();
        std::thread::spawn(move || loop {
            let Ok(job) = rx.lock().unwrap().recv() else { return };
            let started = Instant::now();
            let valid = cache.read().unwrap().accepts(job.epoch);
            let (raw, dark) = if valid {
                unsafe { crate::sck::capture_window_image_budget(job.id, job.epoch, job.height, job.budget) }
            } else { (std::ptr::null(), false) };
            let (image, size) = if raw.is_null() { (None, (0, 0)) } else {
                let (w, h) = unsafe { ffi::cg_image_size(raw) };
                (Some(Thumb { image: ffi::CgImage(raw), at: Instant::now(), used: Instant::now(),
                    gen: GEN.fetch_add(1, Ordering::Relaxed) + 1, epoch: job.epoch, bytes: w * h * 4, pid: job.pid, resolution: job.height }), (w, h))
            };
            let fallback = image.as_ref().and_then(|th| {
                let (raw, _) = unsafe { ffi::thumbnail_from_image(th.image.0, FALLBACK_HEIGHT, FALLBACK_IMAGE_BYTES) };
                if raw.is_null() { return None; }
                let (w,h) = unsafe { ffi::cg_image_size(raw) };
                Some(Thumb { image: ffi::CgImage(raw), at: th.at, used: th.used,
                    gen: GEN.fetch_add(1,Ordering::Relaxed)+1, epoch: th.epoch,
                    bytes:w*h*4, pid:th.pid, resolution:h })
            });
            if done.send(ResultFrame { job, image, fallback, size, dark, elapsed: started.elapsed() }).is_err() { return; }
            wake();
        });
    }
    std::thread::spawn(move || {
        let mut epoch = u64::MAX;
        let mut last_resync = Instant::now() - Duration::from_secs(10);
        let mut last_gc = Instant::now();
        let mut stable = crate::lifecycle::StableSet::new(Instant::now());
        let mut settling = false;
        let mut tracked = Vec::new();
        let mut owners = HashMap::new();
        let mut in_flight = HashSet::new();
        let mut retries: HashMap<u32, Retry> = HashMap::new();
        let mut wait = Duration::from_millis(50);
        let mut priority = HashSet::new();
        loop {
            let _ = wake_rx.recv_timeout(wait);
            wait = Duration::from_millis(50);
            let now = Instant::now();
            let (current, paused, resume_at) = {
                let cache = thumbs.read().unwrap();
                (cache.epoch, cache.paused, cache.resume_at)
            };
            if current != epoch {
                epoch = current;
                retries.clear();
                // Startup tracked windows are already collected by main;
                // preserve the ~50ms first prewarm. Recovery must settle.
                settling = epoch != 0;
                stable = crate::lifecycle::StableSet::new(now);
                util::log(&format!("capture environment epoch={epoch} paused={paused}"));
            }
            let interval = {
                let mut core = shared.lock().unwrap();
                let requested = std::mem::take(&mut core.refresh_all);
                if requested { last_resync = now - Duration::from_secs(10); }
                Duration::from_millis(core.capture_interval_ms.max(200))
            };
            while let Ok(result) = done_rx.try_recv() {
                in_flight.remove(&(result.job.epoch, result.job.id));
                let mut cache = thumbs.write().unwrap();
                if !cache.accepts(result.job.epoch) || owners.get(&result.job.id).is_some_and(|pid| *pid != result.job.pid) {
                    util::log(&format!("capture discard obsolete id={} epoch={}", result.job.id, result.job.epoch));
                    continue;
                }
                // During recovery allow a genuinely black window after three
                // short retries. Until then keep its previous valid preview.
                let recovery = cache.get(&result.job.id).is_none_or(|th| th.epoch != epoch);
                let failures = retries.get(&result.job.id).map_or(0, |r| r.failures);
                let suspicious = defer_dark_frame(result.dark, recovery, failures);
                let success = if suspicious { false } else { cache.publish_frame(result.job, result.image, result.fallback) };
                if success {
                    let active=tracked.iter().copied().chain(priority.iter().copied()).collect();
                    let removed = cache.prune_prioritized(&active,&priority, now);
                    if removed != 0 { util::log(&format!("thumbnail primary cache evicted={removed} (publish budget; fallback retained within 8MiB)")); }
                }
                drop(cache);
                if success {
                    // Confirm a new/recovered frame once after surfaces settle.
                    let delay = if recovery { Duration::from_millis(250) } else { interval };
                    retries.insert(result.job.id, Retry { failures: 0, at: now + delay });
                    util::log(&format!("capture ok id={} epoch={epoch} ms={} size={}x{}",
                        result.job.id, result.elapsed.as_millis(), result.size.0, result.size.1));
                    crate::state::dispatch_main(MainCmd::ThumbUpdated(result.job.id));
                } else {
                    let retry = Retry::failed(retries.get(&result.job.id).copied(), now);
                    // Log early attempts and sparse persistent failures, not every poll.
                    if retry.failures <= 4 || retry.failures % 12 == 0 {
                        util::log(&format!("capture unavailable/transparent/dark id={} attempt={} retry_ms={}",
                            result.job.id, retry.failures, retry.at.duration_since(now).as_millis()));
                    }
                    retries.insert(result.job.id, retry);
                }
            }
            if paused { wait = Duration::from_secs(1); continue; }
            if now < resume_at { wait = resume_at - now; continue; }
            if settling || last_resync.elapsed() >= Duration::from_secs(10) {
                // No Core/cache lock during window-server enumeration.
                let fresh_owners = crate::windows::onscreen_window_owners(&cfg, std::process::id());
                let mut fresh: Vec<_> = fresh_owners.keys().copied().collect();
                fresh.sort_unstable();
                if thumbs.read().unwrap().epoch != epoch { continue; }
                if settling && !stable.observe(&fresh, now) { continue; }
                settling = false;
                last_resync = now;
                tracked = fresh;
                retries.retain(|id, _| owners.get(id) == fresh_owners.get(id));
                owners = fresh_owners;
                shared.lock().unwrap().tracked = tracked.clone();
                retries.retain(|id, _| tracked.contains(id));
            }
            // Main thread can add freshly collected windows between resyncs.
            let (visible, selected) = {
                let core = shared.lock().unwrap();
                let cards = if core.visible {
                    core.items.iter().enumerate().filter(|(i,_)| core.layout.as_ref().is_some_and(|l| l.card_visible(*i)))
                        .map(|(_,i)| (i.id, i.pid)).collect::<Vec<_>>()
                } else { Vec::new() };
                (cards, core.items.get(core.selection).map(|it| it.id))
            };
            let mut focused = visible.clone();
            if let Some(idx) = visible.iter().position(|(id,_)| Some(*id) == selected) {
                focused.sort_by_key(|(id,_)| {
                    let i = visible.iter().position(|(v,_)| v == id).unwrap();
                    i.abs_diff(idx)
                });
            }
            priority = focused.iter().take(3).map(|(id,_)| *id).collect();
            for (id, pid) in &visible { owners.insert(*id, *pid); }
            let cache = thumbs.read().unwrap();
            // Prioritize the displayed cards over other monitors' warm-up.
            let displayed: HashSet<_> = visible.iter().map(|(id,_)| *id).collect();
            let mut candidates: Vec<_> = focused.into_iter().map(|(id, _)| id).collect();
            for id in &tracked {
                if !candidates.contains(id) { candidates.push(*id); }
            }
            let count = candidates.len().max(1);
            let mut next_due = now + Duration::from_secs(1);
            for id in candidates {
                if in_flight.len() >= 2 { break; }
                if in_flight.contains(&(epoch, id)) { continue; }
                let pid = owners[&id];
                let important = priority.contains(&id);
                let (height,budget)=preview_budget(count,thumb_px_h,important);
                let cadence = if important { interval.min(Duration::from_millis(750)) }
                    else if displayed.contains(&id) { interval.min(Duration::from_secs(3)) } else { interval };
                let th = cache.get(&id);
                let retry = retries.get(&id);
                let resize = th.is_some_and(|t| t.bytes > budget || (important && t.resolution < height));
                let due = capture_due(th, retry, pid, epoch, now, cadence)
                    || (resize && retry.is_none_or(|r| r.failures == 0 || now >= r.at));
                let deadline = match retry {
                    Some(r) if r.failures > 0 => r.at,
                    Some(r) => th.map_or(now, |t| r.at.min(t.at + cadence)),
                    None => th.map_or(now, |t| t.at + cadence),
                };
                next_due = next_due.min(deadline);
                if due {
                    in_flight.insert((epoch, id));
                    if tx.try_send(Job { id, pid, epoch, height, budget }).is_err() { in_flight.remove(&(epoch, id)); }
                }
            }
            drop(cache);
            wait = if in_flight.is_empty() { next_due.saturating_duration_since(now).max(Duration::from_millis(50)) }
                else { Duration::from_secs(1) }; // worker completion wakes immediately
            if last_gc.elapsed() >= Duration::from_secs(1) {
                last_gc = now;
                let active: HashSet<_>=tracked.iter().copied().chain(priority.iter().copied()).collect();
                let mut cache=thumbs.write().unwrap();
                for id in &active {
                    if let Some(&pid)=owners.get(id) { cache.touch_preview(*id,pid,now); }
                }
                let removed = cache.prune_prioritized(&active,&priority, now);
                if removed != 0 { util::log(&format!("thumbnail primary cache evicted={removed} (TTL/budget; fallback retained within 8MiB)")); }
            }
        }
    });
}

fn defer_dark_frame(dark: bool, recovery: bool, failures: u32) -> bool {
    dark && recovery && failures < 3
}

#[cfg(test)]
mod tests {
    use super::*;
    fn thumb(at: Instant, epoch: u64, bytes: usize) -> Thumb {
        Thumb { image: ffi::CgImage(std::ptr::null()), at, used: at, gen: 1, epoch, bytes, pid: 10, resolution: 400 }
    }
    fn job(id:u32,epoch:u64)->Job { Job{id,pid:10,epoch,height:400,budget:PRIMARY_BYTES} }

    #[test]
    fn every_window_on_idle_space_keeps_preview_after_repeated_ttl_gc() {
        let t = Instant::now();
        let mut cache = ThumbCache::new();
        for id in 1..=12 {
            assert!(cache.publish_frame(job(id, 0), Some(thumb(t, 0, 1024*1024)),
                Some(thumb(t, 0, 100_000))));
        }
        cache.invalidate(false); // Space B; Space A cannot be captured now.
        let active = HashSet::from([99]);
        for seconds in [360, 600, 1800] {
            let now = t + Duration::from_secs(seconds);
            cache.publish_frame(job(99, 1), Some(thumb(now, 1, 1024*1024)),
                Some(thumb(now, 1, 100_000)));
            cache.prune(&active, now);
            for id in 1..=12 {
                assert!(!cache.contains_key(&id), "expired primary can be released");
                assert_eq!(cache.preview(id, 10).unwrap().at, t,
                    "window {id} must keep its last preview after {seconds}s");
            }
        }
        cache.invalidate(false); // Return to A; immediate rendering precedes capture.
        for id in 1..=12 {
            assert!(!cache.publish_frame(job(id, 2), None, None));
            assert_eq!(cache.touch_preview(id, 10, t+Duration::from_secs(1801)).unwrap().at, t);
            assert!(capture_due(cache.get(&id), None, 10, 2,
                t+Duration::from_secs(1801), Duration::from_secs(30)));
        }
    }

    #[test]
    fn ttl_cannot_remove_last_image_when_fallback_generation_failed() {
        let t = Instant::now();
        let mut cache = ThumbCache::new();
        cache.publish_frame(job(1, 0), Some(thumb(t, 0, 1000)), None);
        for seconds in [360, 600, 1800] {
            cache.prune(&HashSet::new(), t+Duration::from_secs(seconds));
            assert_eq!(cache.preview(1, 10).unwrap().at, t);
        }
        // A fallback from a different owner is not a substitute.
        let mut foreign = thumb(t, 0, 100);
        foreign.pid = 20;
        cache.fallback.insert(1, foreign);
        cache.prune(&HashSet::new(), t+Duration::from_secs(3600));
        assert!(cache.contains_key(&1));
        // Once a same-owner small frame exists, expiry may release the primary.
        cache.fallback.insert(1, thumb(t, 0, 100));
        cache.prune(&HashSet::new(), t+Duration::from_secs(3601));
        assert!(!cache.contains_key(&1));
        assert!(cache.preview(1, 10).is_some());
    }

    #[test]
    fn returning_after_30_seconds_or_ttl_uses_last_good_preview() {
        let t=Instant::now(); let mut c=ThumbCache::new();
        c.publish_frame(job(1,0),Some(thumb(t,0,PRIMARY_BYTES/2)),Some(thumb(t,0,100_000)));
        c.invalidate(false); // leave desktop A for B
        let later=t+Duration::from_secs(30);
        for id in [2,3,4] {
            c.publish_frame(job(id,1),Some(thumb(later,1,PRIMARY_BYTES/2)),Some(thumb(later,1,100_000)));
            c.prune(&HashSet::from([2,3,4]),later);
        }
        assert!(!c.contains_key(&1),"primary from A was evicted under pressure");
        assert_eq!(c.preview(1,10).unwrap().at,t);
        c.prune(&HashSet::from([2,3,4]),t+CACHE_TTL+Duration::from_secs(1));
        assert!(c.preview(1,10).is_some(),"fallback has no timer expiry");
        c.invalidate(false); // return to A
        assert!(capture_due(c.get(&1),None,10,2,later,Duration::from_secs(30)));
        assert!(!c.publish_frame(job(1,2),None,None));
        assert_eq!(c.preview(1,10).unwrap().at,t,"failed refresh keeps last good image");
        assert!(!c.publish_frame(job(1,1),Some(thumb(later,1,20)),Some(thumb(later,1,10))));
        assert_eq!(c.preview(1,10).unwrap().at,t,"late result cannot overwrite fallback");
        assert!(c.publish_frame(job(1,2),Some(thumb(later,2,20)),Some(thumb(later,2,10))));
        assert_eq!(c.preview(1,10).unwrap().epoch,2);
        assert!(c.preview(1,20).is_none(),"PID reuse never exposes old pixels");
    }

    #[test]
    fn fallback_lru_and_primary_share_bounded_32_mib() {
        let t=Instant::now(); let mut c=ThumbCache::new();
        for id in 1..=80 {
            let at=t+Duration::from_millis(id as u64);
            c.publish_frame(job(id,0),Some(thumb(at,0,1024*1024)),Some(thumb(at,0,FALLBACK_IMAGE_BYTES)));
        }
        c.touch_preview(1,10,t+Duration::from_secs(1));
        c.prune_prioritized(&HashSet::from([80]),&HashSet::from([80]),t+Duration::from_secs(2));
        assert_eq!(c.fallback.len(),64);
        assert!(c.fallback.contains_key(&1)); assert!(c.fallback.contains_key(&80));
        assert!(!c.fallback.contains_key(&2));
        assert!(c.values().map(|t|t.bytes).sum::<usize>()<=PRIMARY_BYTES);
        assert!(c.fallback.values().map(|t|t.bytes).sum::<usize>()<=FALLBACK_BYTES);
        assert!(c.values().chain(c.fallback.values()).map(|t|t.bytes).sum::<usize>()<=CACHE_BYTES);
    }

    #[test]
    fn fallback_reuse_checks_pid_and_failed_conversion_keeps_previous() {
        let t=Instant::now(); let mut c=ThumbCache::new();
        c.publish_frame(job(1,0),Some(thumb(t,0,20)),Some(thumb(t,0,10)));
        c.publish_frame(job(1,0),Some(thumb(t,0,20)),None);
        assert!(c.fallback.contains_key(&1));
        let mut replacement=thumb(t,0,20);replacement.pid=20;
        c.publish_frame(Job{pid:20,..job(1,0)},Some(replacement),None);
        assert!(!c.fallback.contains_key(&1));assert!(c.preview(1,10).is_none());
    }

    #[test]
    fn tiered_budget_fits_many_windows_and_keeps_selected_sharp() {
        for count in [3,30,60,100,1000] {
            let (low_h,low_bytes)=preview_budget(count,400,false);
            let (high_h,high_bytes)=preview_budget(count,400,true);
            assert_eq!(high_h,400);assert!(low_h<=high_h);
            assert!(low_bytes*(count-3)+high_bytes*3<=PRIMARY_BYTES);
        }
    }

    #[test]
    fn evicted_success_is_due_but_failure_keeps_backoff() {
        let now=Instant::now(); let periodic=Retry{failures:0,at:now+Duration::from_secs(45)};
        assert!(capture_due(None,Some(&periodic),10,0,now,Duration::from_secs(45)));
        let failed=Retry::failed(None,now);
        assert!(!capture_due(None,Some(&failed),10,0,now,Duration::from_secs(45)));
    }

    #[test]
    fn failed_or_old_capture_never_replaces_last_good_frame() {
        let now = Instant::now();
        let mut c = ThumbCache::new();
        c.insert(1, thumb(now, 0, 10));
        assert!(!c.publish(Job { id: 1, pid: 10, epoch: 0, height: 400, budget: CACHE_BYTES }, None));
        c.invalidate(false);
        assert!(!c.publish(Job { id: 1, pid: 10, epoch: 0, height: 400, budget: CACHE_BYTES }, Some(thumb(now, 0, 99))));
        assert_eq!(c[&1].bytes, 10);
        assert!(c.publish(Job { id: 1, pid: 10, epoch: 1, height: 400, budget: CACHE_BYTES }, Some(thumb(now, 1, 20))));
        assert_eq!(c[&1].bytes, 20);
        c.invalidate(true);
        assert!(!c.publish(Job { id: 1, pid: 10, epoch: 2, height: 400, budget: CACHE_BYTES }, Some(thumb(now, 2, 30))));
        assert_eq!(c[&1].bytes, 20);
    }
    #[test]
    fn retry_deadlines_back_off_without_waiting_for_periodic_capture() {
        let now = Instant::now();
        let mut previous = None;
        for ms in [200, 500, 1000, 2000, 5000, 5000] {
            let retry = Retry::failed(previous, now);
            assert_eq!(retry.at.duration_since(now), Duration::from_millis(ms));
            previous = Some(retry);
        }
    }
    #[test]
    fn opaque_black_recovery_is_retried_but_not_permanently_rejected() {
        assert!(defer_dark_frame(true, true, 0));
        assert!(defer_dark_frame(true, true, 2));
        assert!(!defer_dark_frame(true, true, 3));
        assert!(!defer_dark_frame(true, false, 0));
        assert!(!defer_dark_frame(false, true, 0));
    }
    #[test]
    fn wake_failure_then_success_recovers_before_45_second_interval() {
        let t = Instant::now();
        let interval = Duration::from_secs(45);
        let mut c = ThumbCache::new();
        c.insert(1, thumb(t, 0, 10));
        assert!(!capture_due(c.get(&1), None, 10, 0, t, interval));
        c.invalidate(false);
        assert!(capture_due(c.get(&1), None, 10, 1, t, interval));
        assert!(!c.publish(Job { id: 1, pid: 10, epoch: 1, height: 400, budget: CACHE_BYTES }, None));
        let retry = Retry::failed(None, t);
        assert!(!capture_due(c.get(&1), Some(&retry), 10, 1, t, interval));
        let later = t + Duration::from_millis(200);
        assert!(capture_due(c.get(&1), Some(&retry), 10, 1, later, interval));
        assert!(c.publish(Job { id: 1, pid: 10, epoch: 1, height: 400, budget: CACHE_BYTES }, Some(thumb(later, 1, 20))));
        assert_eq!(c[&1].bytes, 20);
        assert!(!capture_due(c.get(&1), None, 10, 1, later, interval));
        assert!(capture_due(None, None, 10, 1, later, interval), "new windows prewarm immediately");
        assert!(capture_due(c.get(&1), None, 20, 1, later, interval), "reused id requires a new frame");
        assert!(!capture_due(c.get(&1), Some(&retry), 20, 1, t, interval), "PID mismatch respects backoff");
    }
    #[test]
    fn space_switch_retains_frames_but_ttl_and_byte_budget_are_bounded() {
        let now = Instant::now();
        let mut c = ThumbCache::new();
        c.insert(1, thumb(now - Duration::from_secs(10), 0, PRIMARY_BYTES / 2));
        c.insert(2, thumb(now, 0, PRIMARY_BYTES / 2));
        assert_eq!(c.prune(&HashSet::from([2]), now), 0);
        c.insert(3, thumb(now, 0, PRIMARY_BYTES / 2));
        assert_eq!(c.prune(&HashSet::from([2, 3]), now), 1);
        assert!(!c.contains_key(&1));
        c.fallback.insert(2, thumb(now, 0, 100));
        c.fallback.insert(3, thumb(now, 0, 100));
        assert_eq!(c.prune(&HashSet::new(), now + CACHE_TTL), 2);
        assert!(c.preview(2, 10).is_some() && c.preview(3, 10).is_some());
    }
}
