//! Window thumbnail capture via ScreenCaptureKit (`SCScreenshotManager`,
//! macOS 14.0+), with automatic fallback to `CGWindowListCreateImage` on
//! older macOS versions.
//!
//! Uses Objective-C runtime messaging (`objc2` + `block2`) without introducing
//! extra crates or linking `libdispatch`. All calls run on background capture
//! worker threads inside an `autoreleasepool` and never touch AppKit or hold
//! `Core` / `ThumbCache` locks.

use crate::{ffi, util};
use block2::RcBlock;
use objc2::rc::{autoreleasepool, Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{msg_send, sel};
use objc2_foundation::NSRect;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[link(name = "ScreenCaptureKit", kind = "framework")]
extern "C" {}

/// Timeout for ScreenCaptureKit XPC callbacks so a wedged WindowServer never
/// permanently blocks a capture worker thread.
const SCK_TIMEOUT: Duration = Duration::from_secs(2);
/// Reuse the `SCShareableContent` window map across burst captures on both
/// workers to avoid redundant XPC round trips per window.
const WINDOW_CACHE_TTL: Duration = Duration::from_secs(2);

/// `SCCaptureResolutionBest` (from `SCStream.h`).
const SC_CAPTURE_RESOLUTION_BEST: isize = 1;
/// `SCCaptureDynamicRangeSDR` (from `SCStream.h`).
const SC_CAPTURE_DYNAMIC_RANGE_SDR: isize = 0;

/// Thread-safe wrapper around an immutable retained Objective-C object
/// (`SCWindow` / `SCShareableContent`). Released via `Retained` on drop.
struct SendObj(Retained<AnyObject>);
unsafe impl Send for SendObj {}
unsafe impl Sync for SendObj {}

/// Owned `+1` `CGImageRef` that releases itself on drop, even if a completion
/// handler fires after `recv_timeout` has already returned.
struct OwnedCgImage(ffi::CGImageRef);
unsafe impl Send for OwnedCgImage {}
impl Drop for OwnedCgImage {
    fn drop(&mut self) {
        unsafe { ffi::cf_release(self.0) };
    }
}

struct WindowCache {
    epoch: u64,
    fetched_at: Option<Instant>,
    windows: HashMap<u32, Arc<SendObj>>,
}

static WINDOW_CACHE: OnceLock<Mutex<WindowCache>> = OnceLock::new();
static SCK_ERR_COUNT: AtomicU64 = AtomicU64::new(0);

fn window_cache() -> &'static Mutex<WindowCache> {
    WINDOW_CACHE.get_or_init(|| {
        Mutex::new(WindowCache {
            epoch: u64::MAX,
            fetched_at: None,
            windows: HashMap::new(),
        })
    })
}

/// True when macOS 14.0+ `SCScreenshotManager` capture is available at runtime.
pub fn is_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| unsafe {
        let Some(mgr) = AnyClass::get(c"SCScreenshotManager") else {
            return false;
        };
        let has_capture: bool = msg_send![
            mgr,
            respondsToSelector: sel!(captureImageWithFilter:configuration:completionHandler:)
        ];
        has_capture
            && AnyClass::get(c"SCShareableContent").is_some()
            && AnyClass::get(c"SCContentFilter").is_some()
            && AnyClass::get(c"SCStreamConfiguration").is_some()
    })
}

fn log_backend_once(using_sck: bool) {
    static LOGGED: OnceLock<()> = OnceLock::new();
    LOGGED.get_or_init(|| {
        if using_sck {
            util::log("capture backend: ScreenCaptureKit (SCScreenshotManager)");
        } else {
            util::log("capture backend: CGWindowListCreateImage (macOS < 14 fallback)");
        }
    });
}

fn log_sck_error(context: &str, id: u32, code: isize) {
    let n = SCK_ERR_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 8 || n % 25 == 0 {
        util::log(&format!(
            "ScreenCaptureKit {context} failed id={id} code={code} (count={n})"
        ));
    }
}

/// Capture a single window thumbnail using ScreenCaptureKit on macOS 14+,
/// falling back to `CGWindowListCreateImage` on older macOS releases.
///
/// Returns `(owned +1 CGImageRef or null, is_near_black)`.
pub unsafe fn capture_window_image_budget(
    id: ffi::CGWindowID,
    epoch: u64,
    target_h_px: usize,
    max_bytes: usize,
) -> (ffi::CGImageRef, bool) {
    let sck = is_available();
    log_backend_once(sck);
    if !sck {
        return ffi::capture_window_image_cg_budget(id, target_h_px, max_bytes);
    }
    // Never trigger a background Screen Recording permission dialog when
    // permission has not been granted.
    if !ffi::screen_capture_access() {
        return (std::ptr::null(), false);
    }
    autoreleasepool(|_| capture_window_sck(id, epoch, target_h_px, max_bytes))
}

unsafe fn capture_window_sck(
    id: u32,
    epoch: u64,
    target_h_px: usize,
    max_bytes: usize,
) -> (ffi::CGImageRef, bool) {
    let Some((win, was_fresh)) = lookup_sc_window(id, epoch, false) else {
        return (std::ptr::null(), false);
    };
    let raw = match capture_sc_window(&win.0, id, target_h_px, max_bytes) {
        Some(img) => img,
        None if !was_fresh => {
            // The cached SCWindow handle may be stale; refresh once and retry.
            let Some((fresh_win, _)) = lookup_sc_window(id, epoch, true) else {
                return (std::ptr::null(), false);
            };
            match capture_sc_window(&fresh_win.0, id, target_h_px, max_bytes) {
                Some(img) => img,
                None => return (std::ptr::null(), false),
            }
        }
        None => return (std::ptr::null(), false),
    };
    let result = ffi::thumbnail_from_image(raw.0, target_h_px, max_bytes);
    drop(raw);
    result
}

fn cache_is_fresh(cached_epoch: u64, fetched_at: Option<Instant>, epoch: u64, now: Instant) -> bool {
    cached_epoch == epoch
        && fetched_at.is_some_and(|t| now.saturating_duration_since(t) < WINDOW_CACHE_TTL)
}

unsafe fn lookup_sc_window(id: u32, epoch: u64, force_refresh: bool) -> Option<(Arc<SendObj>, bool)> {
    let mut guard = window_cache().lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if !force_refresh && cache_is_fresh(guard.epoch, guard.fetched_at, epoch, now) {
        if let Some(win) = guard.windows.get(&id) {
            return Some((win.clone(), false));
        }
    }
    let fresh = fetch_shareable_windows()?;
    guard.epoch = epoch;
    guard.fetched_at = Some(Instant::now());
    guard.windows = fresh;
    guard.windows.get(&id).cloned().map(|w| (w, true))
}

unsafe fn fetch_shareable_windows() -> Option<HashMap<u32, Arc<SendObj>>> {
    let cls = AnyClass::get(c"SCShareableContent")?;
    let (tx, rx) = mpsc::sync_channel::<Result<SendObj, isize>>(1);
    let block = RcBlock::new(move |content: *mut AnyObject, error: *mut AnyObject| {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if !content.is_null() {
                if let Some(retained) = Retained::retain(content) {
                    let _ = tx.try_send(Ok(SendObj(retained)));
                    return;
                }
            }
            let code: isize = if !error.is_null() {
                msg_send![&*error, code]
            } else {
                -1
            };
            let _ = tx.try_send(Err(code));
        }));
    });
    let _: () = msg_send![
        cls,
        getShareableContentExcludingDesktopWindows: true,
        onScreenWindowsOnly: true,
        completionHandler: &*block
    ];
    let content = match rx.recv_timeout(SCK_TIMEOUT) {
        Ok(Ok(c)) => c,
        Ok(Err(code)) => {
            log_sck_error("shareableContent", 0, code);
            return None;
        }
        Err(_) => {
            log_sck_error("shareableContent timeout", 0, -2);
            return None;
        }
    };
    let arr: Option<Retained<AnyObject>> = msg_send![&*content.0, windows];
    let Some(arr) = arr else {
        return Some(HashMap::new());
    };
    let count: usize = msg_send![&*arr, count];
    let mut map = HashMap::with_capacity(count);
    for i in 0..count {
        let win: Option<Retained<AnyObject>> = msg_send![&*arr, objectAtIndex: i];
        let Some(win) = win else { continue };
        let wid: u32 = msg_send![&*win, windowID];
        if wid != 0 {
            map.insert(wid, Arc::new(SendObj(win)));
        }
    }
    Some(map)
}

unsafe fn capture_sc_window(
    sc_win: &AnyObject,
    id: u32,
    target_h_px: usize,
    max_bytes: usize,
) -> Option<OwnedCgImage> {
    let filter_cls = AnyClass::get(c"SCContentFilter")?;
    let cfg_cls = AnyClass::get(c"SCStreamConfiguration")?;
    let mgr_cls = AnyClass::get(c"SCScreenshotManager")?;

    let alloc: Allocated<AnyObject> = msg_send![filter_cls, alloc];
    let filter: Option<Retained<AnyObject>> =
        msg_send![alloc, initWithDesktopIndependentWindow: sc_win];
    let filter = filter?;

    let (sw, sh) = content_pixel_size(sc_win, &filter)?;
    let (tw, th) = ffi::scaled_dimensions(sw, sh, target_h_px, max_bytes)?;

    let cfg: Retained<AnyObject> = msg_send![cfg_cls, new];
    let _: () = msg_send![&*cfg, setWidth: tw.max(2)];
    let _: () = msg_send![&*cfg, setHeight: th.max(2)];
    let _: () = msg_send![&*cfg, setShowsCursor: false];
    let _: () = msg_send![&*cfg, setScalesToFit: true];
    if responds(&cfg, sel!(setPreservesAspectRatio:)) {
        let _: () = msg_send![&*cfg, setPreservesAspectRatio: true];
    }
    if responds(&cfg, sel!(setIgnoreShadowsSingleWindow:)) {
        let _: () = msg_send![&*cfg, setIgnoreShadowsSingleWindow: true];
    }
    if responds(&cfg, sel!(setIgnoreGlobalClipSingleWindow:)) {
        let _: () = msg_send![&*cfg, setIgnoreGlobalClipSingleWindow: true];
    }
    if responds(&cfg, sel!(setCaptureResolution:)) {
        let _: () = msg_send![&*cfg, setCaptureResolution: SC_CAPTURE_RESOLUTION_BEST];
    }
    if responds(&cfg, sel!(setIncludeChildWindows:)) {
        let _: () = msg_send![&*cfg, setIncludeChildWindows: false];
    }
    if responds(&cfg, sel!(setCaptureDynamicRange:)) {
        let _: () = msg_send![&*cfg, setCaptureDynamicRange: SC_CAPTURE_DYNAMIC_RANGE_SDR];
    }

    let (tx, rx) = mpsc::sync_channel::<Result<OwnedCgImage, isize>>(1);
    let block = RcBlock::new(move |image: ffi::CGImageRef, error: *mut AnyObject| {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if !image.is_null() {
                ffi::CFRetain(image);
                let _ = tx.try_send(Ok(OwnedCgImage(image)));
                return;
            }
            let code: isize = if !error.is_null() {
                msg_send![&*error, code]
            } else {
                -1
            };
            let _ = tx.try_send(Err(code));
        }));
    });
    let _: () = msg_send![
        mgr_cls,
        captureImageWithFilter: &*filter,
        configuration: &*cfg,
        completionHandler: &*block
    ];

    match rx.recv_timeout(SCK_TIMEOUT) {
        Ok(Ok(img)) => Some(img),
        Ok(Err(code)) => {
            log_sck_error("captureImage", id, code);
            None
        }
        Err(_) => {
            log_sck_error("captureImage timeout", id, -2);
            None
        }
    }
}

unsafe fn content_pixel_size(sc_win: &AnyObject, filter: &AnyObject) -> Option<(usize, usize)> {
    let mut scale = 2.0f64;
    let mut info_rect: Option<NSRect> = None;
    if let Some(sc_cls) = AnyClass::get(c"SCShareableContent") {
        let has_info: bool = msg_send![sc_cls, respondsToSelector: sel!(infoForFilter:)];
        if has_info {
            let info: Option<Retained<AnyObject>> = msg_send![sc_cls, infoForFilter: filter];
            if let Some(info) = info {
                let s: f32 = msg_send![&*info, pointPixelScale];
                if s >= 1.0 {
                    scale = s as f64;
                }
                let rect: NSRect = msg_send![&*info, contentRect];
                if rect.size.width >= 1.0 && rect.size.height >= 1.0 {
                    info_rect = Some(rect);
                }
            }
        }
    }
    // Prefer `sc_win.frame` (shadowless window bounds matching `kCGWindowBounds`
    // and `ignoreShadowsSingleWindow = true`); fall back to `info.contentRect`.
    let frame: NSRect = msg_send![sc_win, frame];
    let rect = if frame.size.width >= 1.0 && frame.size.height >= 1.0 {
        frame
    } else {
        info_rect?
    };
    let w = (rect.size.width * scale).round();
    let h = (rect.size.height * scale).round();
    if w >= 1.0 && h >= 1.0 {
        Some((w as usize, h as usize))
    } else {
        None
    }
}

unsafe fn responds(obj: &AnyObject, sel: objc2::runtime::Sel) -> bool {
    msg_send![obj, respondsToSelector: sel]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sck_classes_and_selectors_are_discoverable_on_macos_14_plus() {
        // Verifies ScreenCaptureKit links cleanly and expected Objective-C
        // classes/selectors exist on macOS 14+ without triggering TCC prompts.
        if is_available() {
            unsafe {
                let cfg_cls = AnyClass::get(c"SCStreamConfiguration").unwrap();
                let cfg: Retained<AnyObject> = msg_send![cfg_cls, new];
                assert!(responds(&cfg, sel!(setWidth:)));
                assert!(responds(&cfg, sel!(setHeight:)));
                assert!(responds(&cfg, sel!(setShowsCursor:)));
                assert!(responds(&cfg, sel!(setScalesToFit:)));
                assert!(responds(&cfg, sel!(setIgnoreShadowsSingleWindow:)));
                assert!(responds(&cfg, sel!(setCaptureResolution:)));
            }
        }
    }

    #[test]
    fn window_cache_freshness_respects_epoch_and_ttl() {
        let t = Instant::now();
        assert!(!cache_is_fresh(0, None, 0, t));
        assert!(cache_is_fresh(1, Some(t), 1, t + Duration::from_millis(500)));
        assert!(!cache_is_fresh(1, Some(t), 2, t + Duration::from_millis(500)));
        assert!(!cache_is_fresh(1, Some(t), 1, t + WINDOW_CACHE_TTL));
    }
}
