//! Window discovery, filtering, per-app representative selection,
//! Accessibility-based raise/focus and app activation.

use crate::config::Config;
use crate::ffi;
use crate::state::{Item, Mode};
use crate::util;
use objc2::rc::Retained;
use objc2::{msg_send, ClassType, MainThreadMarker};
use objc2_app_kit::{NSRunningApplication, NSWorkspace};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, PartialEq, Eq)]
enum AppIdentity {
    Bundle(String),
    Process(i32),
}

/// Main-thread-resolved application membership. Contains only Rust data so
/// background collection never needs to access NSRunningApplication/AppKit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppScope {
    identity: AppIdentity,
    pids: Vec<i32>,
}

impl AppScope {
    pub fn for_pid(pid: i32, mtm: MainThreadMarker) -> Option<Self> {
        if pid <= 0 {
            return None;
        }
        let bundle = running_app(pid)
            .and_then(|app| app.bundleIdentifier())
            .map(|id| id.to_string())
            .filter(|id| !id.is_empty());
        let identity = bundle
            .map(AppIdentity::Bundle)
            .unwrap_or(AppIdentity::Process(pid));
        let mut scope = Self { identity, pids: Vec::new() };
        scope.refresh(mtm);
        // Keep the focused process even if LaunchServices is still catching up.
        scope.pids.push(pid);
        scope.pids.sort_unstable();
        scope.pids.dedup();
        Some(scope)
    }

    /// Refresh membership without changing the application selected at show
    /// time, even if winflow is now frontmost or the original process exited.
    pub fn refresh(&mut self, _mtm: MainThreadMarker) {
        self.pids = match &self.identity {
            AppIdentity::Bundle(bundle) => {
                let apps = NSRunningApplication::runningApplicationsWithBundleIdentifier(
                    &util::ns_string(bundle),
                );
                apps.iter()
                    .map(|app| app.processIdentifier())
                    .filter(|pid| *pid > 0)
                    .collect()
            }
            AppIdentity::Process(pid) => vec![*pid],
        };
        self.pids.sort_unstable();
        self.pids.dedup();
    }

    fn contains(&self, pid: i32) -> bool {
        self.pids.binary_search(&pid).is_ok()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct FocusSnapshot {
    /// Frontmost application.
    pub pid: i32,
    /// Exact focused CG window id when AX/CG can resolve it.
    pub window_id: Option<u32>,
    /// Display containing the focused window's center.
    pub display_id: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct Win {
    pub id: u32,
    pub pid: i32,
    pub owner: String,
    pub title: String,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub layer: i32,
    pub alpha: f64,
    pub onscreen: bool,
}

/// Owner names that are never real windows worth switching to.
const NOISE_OWNERS: &[&str] = &[
    "Window Server",
    "Dock",
    "Control Center",
    "Notification Center",
    "Spotlight",
    "Siri",
    "TextInputMenuAgent",
    "SystemUIServer",
    "loginwindow",
];

/// Owner names whose windows are only watermarks / overlays.
fn is_noise_owner(owner: &str) -> bool {
    NOISE_OWNERS.iter().any(|n| owner.eq_ignore_ascii_case(n))
}

/// Fetch and parse the on-screen window list (front-to-back order).
fn all_windows() -> Vec<Win> {
    let arr = unsafe { ffi::cg_window_list() };
    if arr.is_null() {
        return Vec::new();
    }
    let n = unsafe { ffi::cf_array_count(arr) };
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let d = unsafe { ffi::cf_array_get(arr, i) };
        if d.is_null() {
            continue;
        }
        let d = d as ffi::CFDictionaryRef;
        let bounds = unsafe { ffi::cf_dict_bounds(d) }.unwrap_or((0.0, 0.0, 0.0, 0.0));
        let onscreen = unsafe { ffi::cf_dict_bool(d, ffi::kCGWindowIsOnscreen) }.unwrap_or(false);
        out.push(Win {
            id: unsafe { ffi::cf_dict_num_i32(d, ffi::kCGWindowNumber) }.unwrap_or(0) as u32,
            pid: unsafe { ffi::cf_dict_num_i32(d, ffi::kCGWindowOwnerPID) }.unwrap_or(-1),
            owner: unsafe { ffi::cf_dict_str(d, ffi::kCGWindowOwnerName) }.unwrap_or_default(),
            title: unsafe { ffi::cf_dict_str(d, ffi::kCGWindowName) }.unwrap_or_default(),
            x: bounds.0,
            y: bounds.1,
            w: bounds.2,
            h: bounds.3,
            layer: unsafe { ffi::cf_dict_num_i32(d, ffi::kCGWindowLayer) }.unwrap_or(0),
            alpha: unsafe { ffi::cf_dict_num_double(d, ffi::kCGWindowAlpha) }.unwrap_or(1.0),
            onscreen,
        });
    }
    unsafe { ffi::cf_release(arr) };
    out
}

/// Cheap O(n) sanity filter shared by `sanitize` and the capture scheduler's
/// idle re-sync (`onscreen_window_ids`): a real window is layer-0, on-screen,
/// fully opaque, big enough to matter, and neither a known system/UI owner nor
/// a configured filter term. The expensive overlay heuristics (duplicate-bounds
/// dedup, contained-watermark removal, per-app main-window guarantee) live in
/// `sanitize` only.
fn basic_ok(w: &Win, cfg: &Config) -> bool {
    w.layer == 0
        && w.onscreen
        && w.alpha >= 0.95
        && w.w >= cfg.min_window_w
        && w.h >= cfg.min_window_h
        && !is_noise_owner(&w.owner)
        && !cfg
            .filter_terms
            .iter()
            .any(|t| w.owner.contains(t) || w.title.contains(t))
}

/// Filter out anomalous windows (watermark layers, duplicates, tiny helpers).
/// All surviving windows are kept — the switcher shows every active window on
/// the current Space, one entry per window (not one per app).
///
/// Guarantee: an app that has at least one window passing the basic checks
/// always keeps ONE main window in the list, even if every one of its windows
/// would otherwise be dropped as a suspicious overlay (e.g. Feishu keeps its
/// titled fullscreen main window instead of vanishing entirely).
fn sanitize(wins: &mut Vec<Win>, cfg: &Config) {
    wins.retain(|w| basic_ok(w, cfg));

    // Remember each app's main window candidate (from the basic-filtered
    // list): the frontmost titled window; fall back to the frontmost window.
    let mut mains: HashMap<i32, Win> = HashMap::new();
    for w in wins.iter() {
        let cur = mains.entry(w.pid).or_insert_with(|| w.clone());
        if cur.title.is_empty() && !w.title.is_empty() {
            *cur = w.clone();
        }
    }

    // Dedupe exact duplicate bounds within the same app. Two windows with
    // identical bounds are only duplicates when at least one is an UNTITLED
    // overlay layer (e.g. Feishu's fullscreen main window + its untitled
    // child). Two genuinely titled windows with the same bounds (e.g. two
    // maximized VSCode windows on one display) are both real — keep both.
    let mut seen: HashMap<(i32, i64, i64, i64, i64), usize> = HashMap::new();
    let mut keep = vec![true; wins.len()];
    for i in 0..wins.len() {
        let w = &wins[i];
        let k = (w.pid, w.x as i64, w.y as i64, w.w as i64, w.h as i64);
        match seen.get(&k) {
            None => {
                seen.insert(k, i);
            }
            Some(&j) => {
                // Both titled: two real windows, no dedup.
                if !wins[j].title.is_empty() && !w.title.is_empty() {
                    continue;
                }
                // At least one untitled overlay layer: keep the titled one,
                // otherwise the frontmost.
                if wins[j].title.is_empty() && !w.title.is_empty() {
                    keep[j] = false;
                    seen.insert(k, i);
                } else {
                    keep[i] = false;
                }
            }
        }
    }
    let mut keep_iter = keep.into_iter();
    wins.retain(|_| keep_iter.next().unwrap());

    // Drop same-app windows fully contained in another window when they look
    // like overlays (empty title, transparent, or much smaller). This is the
    // Feishu "watermark layer" case: a child overlay window with no title.
    // Only apply the empty-title rule when titles are actually available
    // (without Screen Recording permission every title comes back empty).
    let titles_available = wins.iter().any(|w| !w.title.is_empty());
    let n = wins.len();
    let mut remove = vec![false; n];

    // Group indices by pid: only same-app windows can contain one another, so
    // the containment scan is per-app instead of an O(n²) cross-app sweep. With
    // many apps this turns sum(group_size²) comparisons into just the few
    // relevant ones.
    let mut by_pid: HashMap<i32, Vec<usize>> = HashMap::new();
    for (i, w) in wins.iter().enumerate() {
        by_pid.entry(w.pid).or_default().push(i);
    }

    for (i, w) in wins.iter().enumerate() {
        let empty_title = titles_available && w.title.is_empty();
        let suspicious = by_pid.get(&w.pid).is_some_and(|group| group.iter().any(|&j| {
            if i == j { return false; }
            let o = &wins[j];
            let contained = o.x <= w.x + 2.0 && o.y <= w.y + 2.0
                && o.x + o.w >= w.x + w.w - 2.0 && o.y + o.h >= w.y + w.h - 2.0;
            contained && (empty_title || w.alpha < 0.98 || w.w * w.h < 0.3 * o.w * o.h)
        }));
        remove[i] = suspicious;
    }
    let mut remove_iter = remove.into_iter();
    wins.retain(|_| !remove_iter.next().unwrap());

    // Per-app guarantee: never wipe out an entire app. If every window of an
    // app was dropped by the overlay heuristics above, re-add its main window.
    for (pid, main) in mains {
        if !wins.iter().any(|w| w.pid == pid) {
            wins.push(main);
        }
    }
}

/// Cheap on-screen window-id enumeration for background warm-up: applies only
/// `basic_ok` (O(n)) and skips `sanitize`'s O(n²) overlay heuristics. The
/// capture scheduler's idle re-sync uses this to keep `tracked` warm between
/// shows; exactness is not required because `collect()` runs again on every
/// show (and its refresh captures anything missing).
pub fn onscreen_window_ids(cfg: &Config, our_pid: u32) -> Vec<u32> {
    let mut ids: Vec<u32> = onscreen_window_owners(cfg, our_pid).into_keys().collect();
    ids.sort_unstable();
    ids
}

pub fn onscreen_window_owners(cfg: &Config, our_pid: u32) -> HashMap<u32, i32> {
    all_windows()
        .iter()
        .filter(|w| w.pid != our_pid as i32 && basic_ok(w, cfg))
        .map(|w| (w.id, w.pid))
        .collect()
}

/// True when the window's center lies inside `b` (x, y, w, h in global CG
/// coordinates, top-left origin — the same space as `kCGWindowBounds`).
fn center_in_bounds(w: &Win, b: (f64, f64, f64, f64)) -> bool {
    let cx = w.x + w.w / 2.0;
    let cy = w.y + w.h / 2.0;
    cx >= b.0 && cx < b.0 + b.2 && cy >= b.1 && cy < b.1 + b.3
}

/// Sorted ids of the layer-0 on-screen windows on `display` (noise owners
/// excluded). Used to detect a desktop switch on the overlay's display while
/// it is visible — per-display space SPI (`CGSGetDisplayActiveSpace`) is
/// unavailable on modern macOS, so we fingerprint the visible window set
/// instead.
pub fn display_window_ids(display: (f64, f64, f64, f64)) -> Vec<u32> {
    // Fingerprints need neither titles nor alpha; avoid allocating those strings.
    let arr = unsafe { ffi::cg_window_list() };
    if arr.is_null() { return Vec::new(); }
    let mut ids = Vec::new();
    for i in 0..unsafe { ffi::cf_array_count(arr) } {
        let d = unsafe { ffi::cf_array_get(arr, i) } as ffi::CFDictionaryRef;
        if d.is_null() { continue; }
        unsafe {
            if ffi::cf_dict_num_i32(d, ffi::kCGWindowLayer) != Some(0) { continue; }
            let Some((x,y,w,h)) = ffi::cf_dict_bounds(d) else { continue };
            let (cx,cy) = (x+w/2.0,y+h/2.0);
            if cx < display.0 || cx >= display.0+display.2 || cy < display.1 || cy >= display.1+display.3 { continue; }
            if is_noise_owner(&ffi::cf_dict_str(d, ffi::kCGWindowOwnerName).unwrap_or_default()) { continue; }
            if let Some(id) = ffi::cf_dict_num_i32(d, ffi::kCGWindowNumber) { ids.push(id as u32); }
        }
    }
    unsafe { ffi::cf_release(arr); }
    ids.sort_unstable();
    ids
}

/// List and fingerprint from one window-server snapshot.
pub fn collect_snapshot(cfg: &Config, mode: Mode, our_pid: u32,
    display: &(f64,f64,f64,f64), scope: Option<&AppScope>) -> (Vec<Item>, Vec<u32>) {
    let mut wins = all_windows();
    let mut ids: Vec<_> = wins.iter().filter(|w| w.layer == 0 && !is_noise_owner(&w.owner)
        && center_in_bounds(w, *display)).map(|w| w.id).collect();
    ids.sort_unstable();
    wins.retain(|w| w.pid != our_pid as i32);
    sanitize(&mut wins, cfg);
    (scope_and_annotate(wins, mode, Some(display), scope, our_pid), ids)
}

/// All window ids currently managed by the window server, INCLUDING minimized
/// windows and windows on other Spaces (no on-screen filter). Used to decide
/// whether a tag slot is free after its window closed: a window that merely
/// lives on another Space is still alive and keeps its slot; a closed window
/// disappears from the window server and frees the slot for reuse.
pub fn window_ids_all() -> HashSet<u32> {
    let arr = unsafe { ffi::cg_window_list_all() };
    if arr.is_null() {
        return HashSet::new();
    }
    let n = unsafe { ffi::cf_array_count(arr) };
    let mut ids = HashSet::with_capacity(n);
    for i in 0..n {
        let d = unsafe { ffi::cf_array_get(arr, i) };
        if d.is_null() {
            continue;
        }
        if let Some(id) = unsafe {
            ffi::cf_dict_num_i32(d as ffi::CFDictionaryRef, ffi::kCGWindowNumber)
        } {
            ids.insert(id as u32);
        }
    }
    unsafe { ffi::cf_release(arr) };
    ids
}

/// Collect the item list for a mode.
///
/// `display` is the frame (global CG coords) of the display the switcher is
/// scoped to. Each display's current desktop is its own independent world:
/// `CGWindowList` is on-screen-only, so once windows are limited to one
/// display's bounds they are exactly that display's current desktop.
///
/// `app_scope` is resolved on the main thread before collecting `Mode::App`.
/// No scope means no app windows; `Mode::Space` does not need a scope.
/// Collection itself uses only CG/CoreFoundation and can run off-thread.
pub fn collect(
    cfg: &Config,
    mode: Mode,
    our_pid: u32,
    display: Option<&(f64, f64, f64, f64)>,
    app_scope: Option<&AppScope>,
) -> Vec<Item> {
    let mut wins = all_windows();
    wins.retain(|w| w.pid != our_pid as i32);
    sanitize(&mut wins, cfg);
    scope_and_annotate(wins, mode, display, app_scope, our_pid)
}

/// Post-sanitize stage of `collect`: compute per-app sibling counts, scope to
/// the target display, then map to items.
///
/// Counts MUST be computed over the GLOBAL on-screen list (before scoping):
/// `activate_item` skips the AX raise/focus round trips only when the count is
/// 1. Using the display-scoped count would mislabel a multi-display app (e.g.
/// one VSCode window per display) as "single-window", and `ActivateAllWindows`
/// would then wrongly raise the windows on the OTHER displays too.
fn scope_and_annotate(
    wins: Vec<Win>,
    mode: Mode,
    display: Option<&(f64, f64, f64, f64)>,
    app_scope: Option<&AppScope>,
    our_pid: u32,
) -> Vec<Item> {
    let mut counts: HashMap<i32, usize> = HashMap::new();
    for w in &wins {
        *counts.entry(w.pid).or_insert(0) += 1;
    }

    // Scope to the target display. A failed match is intentionally empty:
    // falling back to the global list would violate display isolation.
    let mut wins = wins;
    if let Some(b) = display {
        let matched = wins.iter().filter(|w| center_in_bounds(w, *b)).count();
        if matched == 0 {
            return Vec::new();
        }
        wins.retain(|w| center_in_bounds(w, *b));
    }

    match mode {
        Mode::Space => {
            // Every active window on the current Space, one entry per window.
            // (A per-app representative list was tried before, but the product
            // wants every window — e.g. multiple VSCode/Chrome windows.)
            wins.iter().map(|w| item_from(w, counts[&w.pid])).collect()
        }
        Mode::App => {
            // One application may have several processes (e.g. Coco starts
            // each window with `open -n`). Preserve each window's real PID for
            // activation and the per-process sibling count for AX decisions.
            let Some(scope) = app_scope else { return Vec::new() };
            wins.iter()
                .filter(|w| w.pid != our_pid as i32 && scope.contains(w.pid))
                .map(|w| item_from(w, counts[&w.pid]))
                .collect()
        }
    }
}

fn item_from(w: &Win, n_same_pid: usize) -> Item {
    let aspect = if w.h > 1.0 { w.w / w.h } else { 1.0 };
    Item {
        id: w.id,
        pid: w.pid,
        owner: w.owner.clone(),
        title: w.title.clone(),
        aspect: aspect.clamp(0.4, 3.0),
        x: w.x,
        y: w.y,
        w: w.w,
        h: w.h,
        n_same_pid,
    }
}

// ---------- Accessibility helpers ----------

/// True if the process has Accessibility trust.
pub fn ax_available() -> bool {
    unsafe { ffi::AXIsProcessTrusted() }
}

/// True when the AX window bounds match the item's CG bounds closely enough.
fn bounds_match(item: &Item, x: f64, y: f64, w: f64, h: f64) -> bool {
    (x - item.x).abs() <= 6.0
        && (y - item.y).abs() <= 6.0
        && (w - item.w).abs() <= 8.0
        && (h - item.h).abs() <= 8.0
}

/// Raise + focus a window via AX. Returns whether AX succeeded.
fn ax_raise_window(item: &Item) -> bool {
    if !ax_available() {
        return false;
    }
    let app = unsafe { ffi::AXUIElementCreateApplication(item.pid) };
    if app.is_null() {
        return false;
    }
    unsafe { ffi::AXUIElementSetMessagingTimeout(app, 0.05); }
    let mut val: ffi::CFTypeRef = std::ptr::null();
    let err =
        unsafe { ffi::AXUIElementCopyAttributeValue(app, ffi::cstr_static("AXWindows"), &mut val) };
    if err != 0 || val.is_null() {
        unsafe { ffi::cf_release(app) };
        return false;
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(150);
    let arr = val as ffi::CFArrayRef;
    let n = unsafe { ffi::cf_array_count(arr) };
    let mut target: ffi::AXUIElementRef = std::ptr::null();

    // Pass 0: match by CGWindowID. `_AXUIElementGetWindow` maps an AX window
    // element to its CGWindowNumber, which is exactly `item.id` — authoritative
    // and immune to AX/CG coordinate mismatches (which otherwise confuse two
    // same-size windows of one app on different displays).
    for i in 0..n {
        if std::time::Instant::now() >= deadline { break; }
        let el = unsafe { ffi::cf_array_get(arr, i) };
        let ax = el as ffi::AXUIElementRef;
        let mut cg_id: ffi::CGWindowID = 0;
        if unsafe { ffi::_AXUIElementGetWindow(ax, &mut cg_id) } == 0 && cg_id == item.id {
            target = ax;
            break;
        }
    }

    // Pass 1: prefer the AX window whose pid, bounds AND title match. Two
    // maximized windows of the same app (e.g. VSCode) have identical bounds,
    // so matching by bounds alone raises the frontmost one instead of the
    // selected one. The pid check guards against apps that proxy windows
    // from helper/child processes into their AXWindows list.
    if target.is_null() && !item.title.is_empty() {
        for i in 0..n {
        if std::time::Instant::now() >= deadline { break; }
            let el = unsafe { ffi::cf_array_get(arr, i) };
            let ax = el as ffi::AXUIElementRef;
            unsafe { ffi::AXUIElementSetMessagingTimeout(ax, 0.05); }
            if let Some(pid) = unsafe { ffi::ax_copy_pid(ax) } {
                if pid != item.pid {
                    continue;
                }
            }
            let Some((x, y, w, h)) = (unsafe { ffi::ax_window_bounds(el) }) else {
                continue;
            };
            if !bounds_match(item, x, y, w, h) {
                continue;
            }
            let title = unsafe { ffi::ax_copy_string(ax, ffi::cstr_static("AXTitle")) };
            if let Some(t) = title {
                if t.trim() == item.title.trim() {
                    target = ax;
                    break;
                }
            }
        }
    }

    // Pass 2: fall back to bounds-only matching (previous behavior), still
    // preferring the window whose own pid matches the item.
    if target.is_null() {
        let mut any_bounds: ffi::AXUIElementRef = std::ptr::null();
        for i in 0..n {
        if std::time::Instant::now() >= deadline { break; }
            let el = unsafe { ffi::cf_array_get(arr, i) };
            let ax = el as ffi::AXUIElementRef;
            unsafe { ffi::AXUIElementSetMessagingTimeout(ax, 0.05); }
            // If the element exposes AXPid, require it to match; otherwise
            // (attribute unavailable) accept it so existing behavior is kept.
            let pid_ok = match unsafe { ffi::ax_copy_pid(ax) } {
                Some(pid) => pid == item.pid,
                None => true,
            };
            let Some((x, y, w, h)) = (unsafe { ffi::ax_window_bounds(el) }) else {
                continue;
            };
            if !bounds_match(item, x, y, w, h) {
                continue;
            }
            // Last-resort: keep the first bounds-matching window in case no
            // pid-matching window exists.
            if any_bounds.is_null() {
                any_bounds = ax;
            }
            if pid_ok {
                target = ax;
                break;
            }
        }
        if target.is_null() {
            target = any_bounds;
        }
    }

    // First make the selected AX window the process's own front window, then
    // activate ONLY that window. AXFrontmost and NSRunningApplication activation
    // are process-wide and make every VSCode/Electron window surface on every
    // display. Carbon's deprecated-but-still-exported FrontWindowOnly option is
    // specifically designed to avoid that behavior.
    if !target.is_null() { unsafe { ffi::AXUIElementSetMessagingTimeout(target, 0.05); } }
    let prefocus_ok = if !target.is_null() {
        unsafe {
            ffi::AXUIElementSetAttributeValue(app, ffi::cstr_static("AXFocusedWindow"), target)
                == 0
        }
    } else {
        false
    };
    let preraise_ok = if !target.is_null() {
        unsafe { ffi::AXUIElementPerformAction(target, ffi::cstr_static("AXRaise")) == 0 }
    } else {
        false
    };
    let front_ok = if !target.is_null() && (prefocus_ok || preraise_ok) {
        let mut psn = ffi::ProcessSerialNumber::default();
        unsafe {
            ffi::GetProcessForPID(item.pid, &mut psn) == 0
                && ffi::SetFrontProcessWithOptions(
                    &psn,
                    ffi::KSET_FRONT_PROCESS_FRONT_WINDOW_ONLY,
                ) == 0
        }
    } else {
        false
    };

    // Reassert after process activation because Electron can update its key
    // window while coming front.
    let focus_ok = if front_ok {
        unsafe {
            ffi::AXUIElementSetAttributeValue(app, ffi::cstr_static("AXFocusedWindow"), target)
                == 0
        }
    } else {
        false
    };
    let raise_ok = if front_ok {
        unsafe { ffi::AXUIElementPerformAction(target, ffi::cstr_static("AXRaise")) == 0 }
    } else {
        false
    };
    let refocus_ok = if front_ok {
        unsafe {
            ffi::AXUIElementSetAttributeValue(app, ffi::cstr_static("AXFocusedWindow"), target)
                == 0
        }
    } else {
        false
    };
    let ok = front_ok && (focus_ok || raise_ok || refocus_ok);
    unsafe {
        ffi::cf_release(val);
        ffi::cf_release(app);
    }
    ok
}

/// Activate the app of `item`, raising the window first (AX) when possible.
pub fn activate_item(item: &Item) -> bool {
    // A globally single-window app has no ambiguity about which window to
    // raise, so skip the AX round trips and activate the app directly. Apps
    // with more than one on-screen window (across all displays — e.g. one
    // VSCode window per display, or two same-bounds VSCode windows) still go
    // through AX so we raise the specific window instead of `ActivateAllWindows`
    // (which would wrongly raise the other displays' windows too).
    let multi = item.n_same_pid > 1;
    let ax_ok = if multi { ax_raise_window(item) } else { false };
    if multi {
        if !ax_ok {
            // Never fall back to ActivateAllWindows for an ambiguous app: it
            // can focus that app's last-used window on another display, which
            // is worse than leaving focus unchanged. Missing AX permission is
            // handled separately below as the documented degraded mode.
            util::log(&format!(
                "AX exact activation failed for [{}] {} (pid {}); refusing cross-display fallback",
                item.id, item.owner, item.pid
            ));
            if !ax_available() {
                if let Some(app) = running_app(item.pid) {
                    unsafe {
                        return msg_send![&app, activateWithOptions: 3u64];
                    }
                }
            }
        }
        // Successful multi-window activation was completed with
        // FrontWindowOnly + exact AX focus. A later process-wide activation
        // would surface same-app windows on other displays and race the target.
        return ax_ok;
    }

    // A truly single-window app has no cross-display ambiguity.
    if let Some(app) = running_app(item.pid) {
        unsafe {
            return msg_send![&app, activateWithOptions: 3u64];
        }
    }
    false
}

/// Reassert a specific multi-window target after application activation has
/// settled. Refuse to act if another application is now frontmost, so a
/// delayed retry can never steal focus back from an external user switch.
pub fn refocus_item(item: &Item) -> bool {
    if frontmost_pid() != Some(item.pid) {
        return false;
    }
    ax_raise_window(item)
}

pub fn running_app(pid: i32) -> Option<Retained<NSRunningApplication>> {
    unsafe {
        let app: Option<Retained<NSRunningApplication>> = msg_send![
            NSRunningApplication::class(),
            runningApplicationWithProcessIdentifier: pid
        ];
        app
    }
}

pub fn frontmost_pid() -> Option<i32> {
    unsafe {
        let ws = NSWorkspace::sharedWorkspace();
        let front: Option<Retained<NSRunningApplication>> = msg_send![&ws, frontmostApplication];
        front.map(|a| msg_send![&a, processIdentifier])
    }
}

/// Snapshot the globally focused window and the display that contains it.
///
/// The frontmost PID comes from NSWorkspace; `AXFocusedWindow` then identifies
/// the exact window within a multi-window app. Its AX bounds are enough to
/// choose a display. If AX is temporarily unavailable, fall back to the first
/// on-screen layer-0 CG window of the frontmost process (CG order is
/// front-to-back). Call this on the main thread because `frontmost_pid` uses
/// AppKit.
pub fn focus_snapshot() -> Option<FocusSnapshot> {
    let pid = frontmost_pid()?;
    if pid <= 0 {
        return None;
    }

    let mut window_id = None;
    let mut bounds = None;
    if ax_available() {
        let app = unsafe { ffi::AXUIElementCreateApplication(pid) };
        if !app.is_null() {
            unsafe { ffi::AXUIElementSetMessagingTimeout(app, 0.05); }
            let mut focused: ffi::CFTypeRef = std::ptr::null();
            let err = unsafe {
                ffi::AXUIElementCopyAttributeValue(
                    app,
                    ffi::cstr_static("AXFocusedWindow"),
                    &mut focused,
                )
            };
            if err == 0 && !focused.is_null() {
                let ax = focused as ffi::AXUIElementRef;
                let mut id: ffi::CGWindowID = 0;
                if unsafe { ffi::_AXUIElementGetWindow(ax, &mut id) } == 0 && id != 0 {
                    window_id = Some(id);
                }
                bounds = unsafe { ffi::ax_window_bounds(focused) };
            }
            unsafe {
                ffi::cf_release(focused);
                ffi::cf_release(app);
            }
        }
    }

    // Fill any AX gaps from the CG list. Prefer the exact AX-derived id; when
    // that is unavailable, CG's first matching layer-0 window is the best
    // front-to-back fallback for this process.
    if window_id.is_none() || bounds.is_none() {
        let wins = all_windows();
        let candidate = window_id
            .and_then(|id| wins.iter().find(|w| w.id == id))
            .or_else(|| {
                wins.iter().find(|w| {
                    w.pid == pid && w.layer == 0 && w.onscreen && w.w > 1.0 && w.h > 1.0
                })
            });
        if let Some(w) = candidate {
            window_id.get_or_insert(w.id);
            bounds.get_or_insert((w.x, w.y, w.w, w.h));
        }
    }

    let display_id = bounds.and_then(|(x, y, w, h)| unsafe {
        ffi::display_at_point(ffi::CGPoint { x: x + w / 2.0, y: y + h / 2.0 })
    });
    Some(FocusSnapshot { pid, window_id, display_id })
}

/// Open a System Settings pane URL once (best-effort).
pub fn open_settings_pane(url: &str) {
    unsafe {
        let ns = util::ns_string(url);
        let url: Option<Retained<objc2_foundation::NSURL>> =
            msg_send![objc2_foundation::NSURL::class(), URLWithString: &*ns];
        if let Some(u) = url {
            let ws = NSWorkspace::sharedWorkspace();
            let _: bool = msg_send![&ws, openURL: &*u];
        }
    }
}

#[cfg(test)]
mod sanitize_tests {
    use super::*;
    use crate::config::Config;

    fn win(pid: i32, id: u32, title: &str, x: f64, y: f64, w: f64, h: f64) -> Win {
        Win {
            id,
            pid,
            owner: "App".into(),
            title: title.into(),
            x,
            y,
            w,
            h,
            layer: 0,
            alpha: 1.0,
            onscreen: true,
        }
    }

    #[test]
    fn standalone_untitled_windows_survive_on_each_display() {
        let mut wins=vec![win(7,1,"Title",0.0,0.0,800.0,600.0),win(7,2,"",1000.0,0.0,800.0,600.0)];
        sanitize(&mut wins,&Config::default());
        assert_eq!(wins.len(),2);
        let items=scope_and_annotate(wins,Mode::Space,Some(&(1000.0,0.0,1000.0,800.0)),None,999);
        assert_eq!(items[0].id,2); assert_eq!(items[0].n_same_pid,2);
    }

    #[test]
    fn feishu_keeps_titled_main_window() {
        // Feishu: two fullscreen windows, identical bounds. The UNTITLED child
        // layer is frontmost (appears first); the titled main window is behind.
        // Before the fix the frontmost untitled one survived the bounds-dedup,
        // then the empty-title rule erased it -> Feishu vanished entirely.
        let mut wins = vec![
            win(1375, 112, "", 0.0, 30.0, 1920.0, 1050.0), // frontmost, untitled
            win(1375, 99, "飞书", 0.0, 30.0, 1920.0, 1050.0),
        ];
        sanitize(&mut wins, &Config::default());
        assert_eq!(wins.len(), 1, "Feishu must keep exactly one window");
        assert_eq!(wins[0].id, 99, "the titled main window must survive");
        assert!(!wins[0].title.is_empty());
    }

    #[test]
    fn app_with_all_untitled_windows_keeps_one_main() {
        // An app whose windows all have empty titles must still keep one
        // (frontmost) window instead of disappearing.
        let mut wins = vec![
            win(7, 1, "", 0.0, 0.0, 800.0, 600.0),
            win(7, 2, "", 100.0, 100.0, 400.0, 300.0),
        ];
        sanitize(&mut wins, &Config::default());
        assert!(!wins.is_empty(), "app with only untitled windows must survive");
        assert!(wins.iter().all(|w| w.pid == 7));
        assert_eq!(wins.len(), 1, "the frontmost main window is kept");
        assert_eq!(wins[0].id, 1);
    }

    #[test]
    fn real_watermark_layer_still_dropped() {
        // A genuine Feishu watermark: untitled child fully contained in a much
        // bigger same-app window. The bigger (titled) window survives; the
        // watermark is dropped and NOT resurrected by the per-app guarantee.
        let mut wins = vec![
            win(1375, 100, "飞书", 0.0, 30.0, 1920.0, 1050.0),
            win(1375, 101, "", 200.0, 200.0, 400.0, 300.0), // watermark
        ];
        sanitize(&mut wins, &Config::default());
        assert_eq!(wins.len(), 1);
        assert_eq!(wins[0].id, 100);
        assert!(!wins[0].title.is_empty());
    }

    #[test]
    fn exact_duplicate_bounds_dedupe_prefers_title() {
        // Same bounds, both untitled: keep the frontmost only.
        let mut wins = vec![win(3, 11, "", 0.0, 0.0, 500.0, 400.0), win(3, 12, "", 0.0, 0.0, 500.0, 400.0)];
        sanitize(&mut wins, &Config::default());
        assert_eq!(wins.len(), 1);
        assert_eq!(wins[0].id, 11);
    }

    #[test]
    fn two_titled_windows_same_bounds_both_kept() {
        // Two maximized VSCode windows on one display: identical bounds but
        // both genuinely titled windows — neither is an overlay layer, so
        // both must stay (only one used to survive the bounds dedup).
        let mut wins = vec![
            win(24334, 9603, "dev.log — workspace [SSH: a]", 0.0, 30.0, 1920.0, 1050.0),
            win(24334, 9602, ".gitignore — workspace [SSH: b]", 0.0, 30.0, 1920.0, 1050.0),
        ];
        sanitize(&mut wins, &Config::default());
        assert_eq!(wins.len(), 2, "both titled same-bounds windows must survive");
        assert_eq!(wins[0].id, 9603);
        assert_eq!(wins[1].id, 9602);
    }

    #[test]
    fn distinct_windows_all_kept() {
        // Multiple distinct windows per app (the ⌘Tab all-windows feature):
        // nothing is wrongly deduped when bounds differ.
        let mut wins = vec![
            win(5, 20, "a", 0.0, 0.0, 800.0, 600.0),
            win(5, 21, "b", 900.0, 0.0, 800.0, 600.0),
            win(5, 22, "c", 0.0, 700.0, 800.0, 600.0),
        ];
        sanitize(&mut wins, &Config::default());
        assert_eq!(wins.len(), 3);
    }

    #[test]
    fn multi_display_app_keeps_global_sibling_count() {
        // Regression: an app with one window per display must keep
        // n_same_pid == 2 even after scoping to a single display. A scoped
        // count of 1 would make `activate_item` skip AX and use
        // `ActivateAllWindows`, wrongly raising the OTHER display's window too.
        let wins = vec![
            win(24334, 9601, "a.ts", 0.0, 30.0, 1920.0, 1050.0),     // display 1
            win(24334, 9602, "b.ts", 2560.0, 30.0, 1920.0, 1050.0),  // display 2
        ];
        let display2 = (2560.0, 0.0, 1920.0, 1080.0);
        let items = scope_and_annotate(wins, Mode::Space, Some(&display2), None, 9999);
        assert_eq!(items.len(), 1, "only the display-2 window is in scope");
        assert_eq!(items[0].id, 9602);
        assert_eq!(items[0].n_same_pid, 2, "sibling count must be global, not scoped");
    }

    #[test]
    fn single_window_app_sibling_count_one() {
        let wins = vec![win(7, 1, "only", 0.0, 0.0, 800.0, 600.0)];
        let items = scope_and_annotate(wins, Mode::Space, None, None, 9999);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].n_same_pid, 1);
    }

    #[test]
    fn display_filter_failure_returns_empty() {
        let wins = vec![win(7, 1, "only", 0.0, 0.0, 800.0, 600.0)];
        let display = (2000.0, 0.0, 1000.0, 800.0);
        let items = scope_and_annotate(wins, Mode::Space, Some(&display), None, 9999);
        assert!(items.is_empty());
    }

    #[test]
    fn app_mode_includes_instances_but_preserves_display_and_process_counts() {
        let mut wins = vec![
            win(10, 1, "coco", 0.0, 0.0, 800.0, 600.0),
            win(20, 2, "coco", 0.0, 0.0, 800.0, 600.0),
            win(20, 3, "coco", 2000.0, 0.0, 800.0, 600.0),
            win(30, 4, "coco", 0.0, 0.0, 800.0, 600.0),
            // Identical owner/title, but not a process of this application.
            win(40, 5, "coco", 0.0, 0.0, 800.0, 600.0),
            win(30, 6, "", 100.0, 100.0, 400.0, 300.0),
        ];
        let mut offscreen = win(30, 7, "another Space", 0.0, 0.0, 800.0, 600.0);
        offscreen.onscreen = false;
        wins.push(offscreen);
        sanitize(&mut wins, &Config::default());
        let scope = AppScope {
            identity: AppIdentity::Bundle("app.coco.editor".into()),
            pids: vec![10, 20, 30],
        };
        let display = (0.0, 0.0, 1920.0, 1080.0);
        let items = scope_and_annotate(wins, Mode::App, Some(&display), Some(&scope), 9999);
        assert_eq!(items.iter().map(|w| w.id).collect::<Vec<_>>(), vec![1, 2, 4]);
        assert_eq!(items.iter().map(|w| w.pid).collect::<Vec<_>>(), vec![10, 20, 30]);
        assert_eq!(items.iter().map(|w| w.n_same_pid).collect::<Vec<_>>(), vec![1, 2, 1]);
    }

    #[test]
    fn app_mode_without_bundle_keeps_only_same_pid_windows() {
        let wins = vec![
            win(10, 1, "editor", 0.0, 0.0, 800.0, 600.0),
            win(10, 2, "editor", 10.0, 10.0, 800.0, 600.0),
            win(20, 3, "editor", 20.0, 20.0, 800.0, 600.0),
        ];
        let scope = AppScope { identity: AppIdentity::Process(10), pids: vec![10] };
        let items = scope_and_annotate(wins, Mode::App, None, Some(&scope), 9999);
        assert_eq!(items.iter().map(|w| w.id).collect::<Vec<_>>(), vec![1, 2]);
    }

    #[test]
    fn app_mode_missing_scope_or_own_process_returns_empty() {
        let wins = vec![win(10, 1, "winflow", 0.0, 0.0, 800.0, 600.0)];
        assert!(scope_and_annotate(wins.clone(), Mode::App, None, None, 9999).is_empty());
        let scope = AppScope { identity: AppIdentity::Process(10), pids: vec![10] };
        assert!(scope_and_annotate(wins, Mode::App, None, Some(&scope), 10).is_empty());
    }
}
