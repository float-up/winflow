//! Background thumbnail capture: a scheduler thread walks the tracked window
//! set on a timer, and a small pool of workers grab + downscale window images
//! into a shared cache. Results are pushed to the main thread as `ThumbUpdated`.

use crate::ffi;
use crate::state::{Core, MainCmd};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

pub struct Thumb {
    /// +1 CGImage (caller releases via cf_release).
    pub image: ffi::CgImage,
    pub at: Instant,
    /// Monotonic generation, used by the main thread to invalidate NSImage caches.
    pub gen: u64,
    /// False for a first (possibly partial) capture; true once a confirm shot
    /// has re-captured it after the window had time to settle.
    pub confirmed: bool,
}

pub type ThumbCache = HashMap<u32, Thumb>;

static GEN: AtomicU64 = AtomicU64::new(0);

/// How long a freshly captured window is given to settle before a one-time
/// confirm re-capture replaces the (possibly partial) first frame.
const SETTLE: Duration = Duration::from_millis(50);

struct Job {
    id: u32,
}

pub fn start(
    cfg: crate::config::Config,
    shared: Arc<Mutex<Core>>,
    thumbs: Arc<RwLock<ThumbCache>>,
    thumb_px_h: usize,
) {
    let (tx, rx) = std::sync::mpsc::channel::<Job>();
    let rx = Arc::new(Mutex::new(rx));
    let in_flight = Arc::new(Mutex::new(HashSet::<u32>::new()));
    for _ in 0..2 {
        let rx = rx.clone();
        let thumbs = thumbs.clone();
        let in_flight = in_flight.clone();
        std::thread::spawn(move || worker(rx, thumbs, in_flight, thumb_px_h));
    }
    std::thread::spawn(move || {
        let mut last_stale_pass = Instant::now();
        let mut last_resync = Instant::now();
        loop {
            // Poll quickly so `refresh_all` (startup warm-up / overlay just
            // opened) is acted on almost immediately instead of waiting for
            // the next full capture-interval pass.
            std::thread::sleep(Duration::from_millis(50));
            let (interval, refresh_all, resync, mut tracked) = {
                let mut core = shared.lock().unwrap_or_else(|e| e.into_inner());
                (
                    Duration::from_millis(core.capture_interval_ms.max(200)),
                    std::mem::take(&mut core.refresh_all),
                    !core.visible && last_resync.elapsed() >= Duration::from_secs(10),
                    core.tracked.clone(),
                )
            };
            // System enumeration can block. Neither it nor thumbnail lock
            // waits may hold Core, which the HID callback needs immediately.
            if resync {
                last_resync = Instant::now();
                let fresh = crate::windows::onscreen_window_ids(&cfg, std::process::id());
                tracked = merge_resync(&shared, fresh);
            }
            let stale_due = last_stale_pass.elapsed() >= interval;
            let thumbs_r = thumbs.read().unwrap();
            let provisional_due = tracked.iter().any(|id| {
                thumbs_r.get(id).is_some_and(|th| !th.confirmed && th.at.elapsed() >= SETTLE)
            });
            let capture = refresh_all || stale_due || provisional_due;

            let jobs = if capture {
                // Only a periodic stale pass advances the interval clock. A
                // wake/desktop-change pass must not, otherwise a busy user
                // (frequent ⌘Tab) could keep pushing the periodic refresh out
                // indefinitely and stale thumbnails would never refresh.
                if stale_due {
                    last_stale_pass = Instant::now();
                }
                let mut jobs: Vec<Job> = Vec::new();
                for id in &tracked {
                    match thumbs_r.get(id) {
                        None => {
                            if in_flight.lock().unwrap().insert(*id) {
                                jobs.push(Job { id: *id });
                            }
                        }
                        Some(th) => {
                            let provisional = !th.confirmed && th.at.elapsed() >= SETTLE;
                            let stale = stale_due && th.at.elapsed() > interval;
                            if (provisional || stale)
                                && in_flight.lock().unwrap().insert(*id)
                            {
                                jobs.push(Job { id: *id });
                            }
                        }
                    }
                }
                jobs
            } else {
                Vec::new()
            };
            drop(thumbs_r);
            for j in jobs {
                let _ = tx.send(j);
            }
        }
    });
}

/// A show may complete during enumeration. Preserve its warm set and refresh
/// request instead of overwriting it with an older CG snapshot.
fn merge_resync(shared: &Mutex<Core>, mut fresh: Vec<u32>) -> Vec<u32> {
    let mut core = shared.lock().unwrap_or_else(|e| e.into_inner());
    if core.visible || core.refresh_all || core.quick_pending || core.quick_show_dispatched {
        fresh.extend_from_slice(&core.tracked);
        fresh.sort_unstable();
        fresh.dedup();
    }
    core.tracked = fresh;
    core.tracked.clone()
}

fn worker(
    rx: Arc<Mutex<std::sync::mpsc::Receiver<Job>>>,
    thumbs: Arc<RwLock<ThumbCache>>,
    in_flight: Arc<Mutex<HashSet<u32>>>,
    thumb_px_h: usize,
) {
    loop {
        let job = rx.lock().unwrap().recv();
        let Ok(job) = job else { return };
        let img = unsafe { ffi::capture_window_image(job.id, thumb_px_h) };
        in_flight.lock().unwrap().remove(&job.id);
        if img.is_null() {
            continue;
        }
        let gen = GEN.fetch_add(1, Ordering::Relaxed) + 1;
        let existed = {
            let t = thumbs.read().unwrap();
            t.contains_key(&job.id)
        };
        let old = {
            let mut t = thumbs.write().unwrap();
            // First capture of a window is provisional (may be partial); any
            // re-capture (confirm or stale refresh) is confirmed.
            t.insert(job.id, Thumb { image: ffi::CgImage(img), at: Instant::now(), gen, confirmed: existed })
        };
        if let Some(o) = old {
            unsafe { ffi::cf_release(o.image.0) };
        }
        crate::state::dispatch_main(MainCmd::ThumbUpdated(job.id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resync_preserves_new_show_windows_and_refresh_request() {
        let shared = Mutex::new(Core::new(true));
        {
            let mut core = shared.lock().unwrap();
            core.tracked = vec![1, 2];
            core.refresh_all = true;
        }
        assert_eq!(merge_resync(&shared, vec![1, 3]), vec![1, 2, 3]);
        assert!(shared.lock().unwrap().refresh_all);
        {
            let mut core = shared.lock().unwrap();
            core.refresh_all = false;
            core.visible = true;
        }
        assert_eq!(merge_resync(&shared, vec![1]), vec![1, 2, 3]);
        shared.lock().unwrap().visible = false;
        assert_eq!(merge_resync(&shared, vec![1]), vec![1], "idle resync prunes closed windows");
    }
}
