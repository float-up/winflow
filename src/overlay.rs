//! The overlay UI, owned exclusively by the main thread.
//!
//! The overlay is a borderless, transparent NSWindow above all normal windows.
//! Rendering happens by composing one NSImage per frame (bottom-left coords)
//! and setting it on an NSImageView. All keyboard handling lives in the global
//! event tap (see state.rs); this module handles mouse events via a local
//! event monitor and executes commands dispatched from background threads.
//! The local monitor only swallows mouse events while the overlay is visible;
//! otherwise it passes them through so other UI (e.g. the settings panel)
//! stays fully clickable.
//!
//! Selection is unified: keyboard nav, the scroll wheel and mouse hover all
//! move the same `Core::selection`, so the blue box follows the mouse just
//! like the keyboard (no animation — it jumps to the hovered thumbnail).

use crate::capture::ThumbCache;
use crate::config::Config;
use crate::layout;
use crate::state::{Core, Item, MainCmd, Mode, ShowData};
use crate::{ffi, util, windows};
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, AnyThread, ClassType, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSBackingStoreType, NSBezierPath, NSColor, NSCompositingOperation, NSEvent,
    NSEventMask, NSEventType, NSFont, NSGraphicsContext, NSImage, NSImageView, NSImageScaling,
    NSScreen, NSWindow, NSWindowStyleMask,
};
use objc2_foundation::{NSAttributedString, NSDictionary, NSObject, NSObjectProtocol, NSPoint, NSRect, NSString, NSSize};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;

/// Main-thread-only UI state. The pointer fields are explicitly marked as
/// main-thread-owned; `with_app` is only called from the main run loop.
pub struct AppInner {
    shared: Arc<Mutex<Core>>,
    thumbs: Arc<RwLock<ThumbCache>>,
    cfg: Config,
    /// Retained NSWindow* (lazily created).
    panel: ffi::MainThreadPtr,
    /// Retained NSImageView* (content view of `panel`).
    image_view: ffi::MainThreadPtr,
    selection_view: ffi::MainThreadPtr,
    content_dirty: bool,
    icons: HashMap<i32, ffi::MainThreadPtr>,
    labels: HashMap<u32, (String, i64, String)>,
    compose_count: u64,
    ax_cards: Vec<ffi::MainThreadPtr>,
    ax_signature: Vec<(u32, String, i64, i64, i64, i64)>,
    /// Retained local event monitor.
    _monitor: ffi::MainThreadPtr,
    /// window id -> (thumb gen, retained NSImage*).
    thumb_ns: HashMap<u32, (u64, ffi::MainThreadPtr)>,
    /// App pid that was frontmost right before the overlay opened.
    prev_app_pid: Option<i32>,
    /// Application identity captured before the overlay takes focus.
    app_scope: Option<windows::AppScope>,
    /// Focused window id on the overlay's display (resolved by AX, with CG
    /// order as fallback), used to sync `active` for multi-window apps.
    front_window: Option<u32>,
    /// Last `windows::collect` result, reused by `quick_switch` for rapid A↔B
    /// toggling on the same display/mode/application membership.
    collect_cache: Option<CollectCache>,
    initialized: bool,
    warned_screen: bool,
    warned_ax: bool,
    scroll_acc: f64,
    last_redraw: Instant,
    /// When we last activated a window ourselves (quick-switch lag guard).
    last_activate: Option<Instant>,
    /// Monotonic token for delayed exact-window focus retries. A newer switch
    /// invalidates retries queued by an older one.
    activation_gen: u64,
    /// Coalesced thumbnail redraw pending (set by ThumbUpdated).
    thumb_dirty: bool,
    /// Last thumbnail-cache GC time.
    last_gc: Instant,
    /// Last desktop-change fingerprint of the overlay's display.
    last_fingerprint: Instant,
    /// Display the overlay is scoped to (CGDirectDisplayID of the display
    /// where the hotkey was pressed; 0 = not yet resolved).
    display_id: u32,
    /// Fingerprint of the display's visible windows (for desktop-change
    /// detection while the overlay is visible).
    last_window_ids: Vec<u32>,
    show_gen: u64,
    pending_show: Option<(Mode, bool)>,
    suspension: crate::lifecycle::Suspension,
    transition: Option<crate::lifecycle::StableSet>,
    environment_check: bool,
    transition_selection: Option<u32>,
}

/// Cached result of a `windows::collect` call (see `COLLECT_CACHE_TTL`).
struct CollectCache {
    mode: Mode,
    display_id: u32,
    app_scope: Option<windows::AppScope>,
    items: Vec<Item>,
    at: Instant,
}

static APP: OnceLock<Mutex<AppInner>> = OnceLock::new();

/// Lock-free mirrors of runtime-adjustable settings, readable from any
/// thread (e.g. the settings panel) WITHOUT taking the APP mutex (which is
/// not reentrant and may already be held by the command processor).
static SHARED: OnceLock<Arc<Mutex<Core>>> = OnceLock::new();
static CAPTURE_INTERVAL_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(crate::config::DEFAULT_CAPTURE_INTERVAL_SECS * 1000);
static QUICK_DELAY_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(crate::config::DEFAULT_QUICK_DELAY_MS);

/// After we activate a window ourselves, trust our stored pair (instead of the
/// frontmost query) for this long. `activateWithOptions` is asynchronous, so
/// `frontmost_pid` can lag briefly and would otherwise make a rapid second tap
/// a no-op.
const ACTIVATE_GRACE: std::time::Duration = std::time::Duration::from_millis(200);

/// How long a cached quick-switch window list stays reusable. Rapid A↔B
/// toggling re-collects (CGWindowList + sanitize) on every tap otherwise; within
/// this window the list is reused after checking focus and app membership.
const COLLECT_CACHE_TTL: std::time::Duration = std::time::Duration::from_millis(300);

/// How often to re-fingerprint the overlay display's visible windows to detect
/// a desktop change while the overlay is up. The old per-tick (150ms) check
/// re-enumerated + string-parsed the whole CG window list on every tick.
const FINGERPRINT_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

pub fn init_app(cfg: Config, shared: Arc<Mutex<Core>>, thumbs: Arc<RwLock<ThumbCache>>) {
    {
        let ms = cfg.capture_interval.as_millis().max(200) as u64;
        let qd = cfg.quick_delay.as_millis().clamp(50, 2000) as u64;
        let mut core = shared.lock().unwrap();
        core.capture_interval_ms = ms;
        core.quick_delay_ms = qd;
    }
    CAPTURE_INTERVAL_MS.store(
        cfg.capture_interval.as_millis().max(200) as u64,
        std::sync::atomic::Ordering::Relaxed,
    );
    QUICK_DELAY_MS.store(
        cfg.quick_delay.as_millis().clamp(50, 2000) as u64,
        std::sync::atomic::Ordering::Relaxed,
    );
    let _ = SHARED.set(shared.clone());
    let _ = APP.set(Mutex::new(AppInner {
        shared,
        thumbs,
        cfg,
        panel: ffi::MainThreadPtr(std::ptr::null_mut()),
        image_view: ffi::MainThreadPtr(std::ptr::null_mut()),
        selection_view: ffi::MainThreadPtr(std::ptr::null_mut()),
        content_dirty: true,
        icons: HashMap::new(),
        labels: HashMap::new(),
        compose_count: 0,
        ax_cards: Vec::new(),
        ax_signature: Vec::new(),
        _monitor: ffi::MainThreadPtr(std::ptr::null_mut()),
        thumb_ns: HashMap::new(),
        prev_app_pid: None,
        app_scope: None,
        front_window: None,
        collect_cache: None,
        initialized: false,
        warned_screen: false,
        warned_ax: false,
        scroll_acc: 0.0,
        last_redraw: Instant::now() - std::time::Duration::from_secs(1),
        last_activate: None,
        activation_gen: 0,
        thumb_dirty: false,
        last_gc: Instant::now(),
        last_fingerprint: Instant::now(),
        display_id: 0,
        last_window_ids: Vec::new(),
        show_gen: 0,
        pending_show: None,
        suspension: crate::lifecycle::Suspension::default(),
        transition: None,
        environment_check: false,
        transition_selection: None,
    }));
}

/// Run `f` on the main thread with exclusive access to the overlay state.
fn with_app<R>(f: impl FnOnce(&mut AppInner) -> R) -> R {
    let app = APP.get().expect("winflow overlay not initialized");
    // A transient panic (e.g. bad selector during development) must not
    // permanently poison the lock and brick the app.
    let mut g = app.lock().unwrap_or_else(|e| e.into_inner());
    f(&mut g)
}

pub fn handle_cmd(cmd: MainCmd) {
    with_app(|a| a.handle_cmd(cmd));
}

/// Quick-tap judgment delay in whole milliseconds (for the panel). Lock-free.
pub fn current_quick_delay() -> u64 {
    QUICK_DELAY_MS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Runtime-adjustable quick-tap judgment delay (ms), 50–2000. Applies
/// immediately (used by the event tap on the next hotkey press).
pub fn set_quick_delay(ms: u64) {
    let ms = ms.clamp(50, 2000);
    QUICK_DELAY_MS.store(ms, std::sync::atomic::Ordering::Relaxed);
    if let Some(shared) = SHARED.get() {
        if let Ok(mut core) = shared.lock() {
            core.quick_delay_ms = ms;
        }
    }
    util::log(&format!("quick-tap delay -> {}ms", ms));
}

/// Current thumbnail capture interval in whole seconds (for the panel).
/// Lock-free; safe to call from the main thread even while the command
/// processor holds the APP mutex.
pub fn current_capture_interval() -> u64 {
    CAPTURE_INTERVAL_MS.load(std::sync::atomic::Ordering::Relaxed) / 1000
}

/// Runtime-adjustable thumbnail capture interval (seconds). Called from the
/// settings panel on the main thread; applies immediately.
pub fn set_capture_interval(secs: u64) {
    let ms = secs.clamp(1, 3600) * 1000;
    CAPTURE_INTERVAL_MS.store(ms, std::sync::atomic::Ordering::Relaxed);
    if let Some(shared) = SHARED.get() {
        if let Ok(mut core) = shared.lock() {
            core.capture_interval_ms = ms;
        }
    }
    crate::capture::wake();
    util::log(&format!("thumbnail capture interval -> {}s", ms / 1000));
}

/// MainThreadMarker for the main thread (all UI code runs there).
fn mtm() -> MainThreadMarker {
    unsafe { MainThreadMarker::new_unchecked() }
}

impl AppInner {
    fn handle_cmd(&mut self, cmd: MainCmd) {
        match cmd {
            MainCmd::Show(m, require_cmd_held) => self.show(m, require_cmd_held),
            MainCmd::ShowReady(d) => self.finish_show(d),
            MainCmd::Redraw => self.redraw(),
            MainCmd::ActivateWindow(id) => {
                let idx = { let c=self.shared.lock().unwrap(); if c.visible { c.items.iter().position(|it| it.id == id) } else { None } };
                if let Some(idx) = idx { self.activate(idx); } else { self.hide(false); }
            }
            MainCmd::ShowInteraction(mode, generation) => {
                let valid = { let c = self.shared.lock().unwrap(); c.interaction_gen == generation && c.quick_pending && c.cmd_held };
                if valid { self.show(mode, true); }
            }
            MainCmd::Refocus(item, gen, input_gen) => {
                if self.activation_gen == gen && crate::state::INPUT_GEN.load(std::sync::atomic::Ordering::Relaxed) == input_gen {
                    windows::refocus_item(&item);
                }
            }
            MainCmd::QuickSwitch(m, nav) => self.quick_switch(m, nav),
            MainCmd::Hide => self.hide(true),
            MainCmd::CancelInteraction(generation) => {
                let current=self.shared.lock().unwrap().interaction_gen;
                if current==generation { self.hide(true); }
            }
            MainCmd::ThumbUpdated(id) => {
                if let Some((_, p)) = self.thumb_ns.remove(&id) {
                    unsafe { ffi::cf_release(p.get() as *const c_void) };
                }
                // Don't recompose here: a burst of thumbnails would trigger N
                // full redraws. Coalesce into the next tick.
                let displayed = { let c=self.shared.lock().unwrap(); c.visible && c.items.iter().enumerate().any(|(i,it)| it.id==id && c.layout.as_ref().is_some_and(|l|l.card_visible(i))) };
                self.thumb_dirty |= displayed;
                self.content_dirty |= displayed;
            }
            MainCmd::ToggleTag(id) => self.toggle_tag(id),
            MainCmd::ActivateTag(n) => self.activate_tag(n),
            MainCmd::TagHint(s) => {
                self.set_hint(s);
                self.redraw();
            }
            MainCmd::OpenPanel => crate::menubar::open_panel_for_test(),
            MainCmd::PermDialog => crate::permissions::prompt_for_test(),
            MainCmd::Tick => self.tick(),
            MainCmd::Lifecycle(event) => self.lifecycle(event),
            MainCmd::Quit => {
                unsafe {
                    let app = NSApplication::sharedApplication(mtm());
                    let _: () = msg_send![&app, terminate: None::<&NSObject>];
                }
            }
        }
    }

    // ---------- show / hide ----------

    fn show(&mut self, mode: Mode, require_cmd_held: bool) {
        if self.suspension.paused() { return; }
        if require_cmd_held && !self.shared.lock().unwrap().cmd_held { return; }
        self.show_gen = self.show_gen.wrapping_add(1);
        self.pending_show = Some((mode, require_cmd_held));
        // An idle Space notification may arrive just before the hotkey; do
        // not collect from the animation's first transient window snapshot.
        if self.environment_check && self.transition.is_none() {
            self.display_id = windows::focus_snapshot().and_then(|f| f.display_id)
                .unwrap_or_else(|| unsafe { ffi::cursor_display() });
            self.begin_transition();
        }
        if self.transition.is_some() { return; }
        let show_gen = self.show_gen;
        let interaction_gen = self.shared.lock().unwrap().interaction_gen;
        self.ensure_panel();
        self.warn_permissions();
        // The overlay re-collects the window set below; drop any stale
        // quick-switch cache so a later quick tap re-enumerates fresh.
        self.collect_cache = None;
        // Scope the switcher to the display containing the currently focused
        // window. Mouse position is only a fallback when no focused window can
        // be resolved (e.g. Finder's bare desktop). This keeps keyboard intent
        // stable when the pointer drifts onto another monitor.
        let focus = if self.shared.lock().unwrap().visible {
            self.prev_app_pid.map(|pid| windows::FocusSnapshot { pid, window_id: self.front_window, display_id: Some(self.display_id) })
        } else { windows::focus_snapshot() };
        let front_pid = focus.map(|f| f.pid);
        let focused_window = focus.and_then(|f| f.window_id);
        self.display_id = focus
            .and_then(|f| f.display_id)
            .unwrap_or_else(|| unsafe { ffi::cursor_display() });
        let display_id = self.display_id;
        self.prev_app_pid = front_pid;
        self.app_scope = if mode == Mode::App {
            front_pid.and_then(|pid| windows::AppScope::for_pid(pid, mtm()))
        } else {
            None
        };
        {
            let mut core = self.shared.lock().unwrap();
            core.mode = mode;
            core.mru = match mode {
                Mode::Space => core.mru_space.clone(),
                Mode::App => core.mru_app.clone(),
            };
        }

        // The expensive part — CGWindowList enumeration + sanitize — runs on a
        // background thread so the main run loop isn't blocked while the
        // overlay is being prepared. The result comes back as `ShowReady`.
        // App membership is resolved on the main thread; the worker receives
        // only Rust data and touches CG/CoreFoundation.
        let cfg = self.cfg.clone();
        let prev_app_pid = self.prev_app_pid;
        let app_scope = self.app_scope.clone();
        let our_pid = std::process::id();
        std::thread::spawn(move || {
            let dbounds = unsafe { ffi::display_bounds(display_id) };
            let (items, last_window_ids) = dbounds.map(|b| windows::collect_snapshot(
                &cfg, mode, our_pid, &b, app_scope.as_ref())).unwrap_or_default();
            let front_window = focused_window
                .filter(|id| items.iter().any(|i| i.id == *id))
                .or_else(|| {
                    prev_app_pid
                        .and_then(|p| items.iter().find(|i| i.pid == p).map(|i| i.id))
                });
            crate::state::dispatch_main(MainCmd::ShowReady(ShowData {
                show_gen,
                interaction_gen,
                mode,
                display_id,
                items,
                front_window,
                last_window_ids,
                require_cmd_held,
            }));
        });
    }

    /// Finish showing the overlay once the background collect has returned.
    fn finish_show(&mut self, data: ShowData) {
        {
            let core = self.shared.lock().unwrap();
            // If this show required ⌘ to stay held and it's no longer held, a
            // release already dispatched QuickSwitch/Hide while the collect was
            // in flight — drop the result so the overlay doesn't pop up after
            // the user let go. Similarly drop a result whose mode no longer
            // matches (a newer show re-targeted the switcher meanwhile).
            if !accept_show(self.show_gen, data.show_gen, core.interaction_gen, data.interaction_gen)
                || self.transition.is_some() || self.suspension.paused()
                || (data.require_cmd_held && !core.cmd_held) || core.mode != data.mode {
                return;
            }
        }
        self.pending_show = None;
        // Collection and fingerprint must describe the same settled desktop.
        let current = unsafe { ffi::display_bounds(data.display_id) }
            .map(windows::display_window_ids).unwrap_or_default();
        if current != data.last_window_ids {
            self.pending_show = Some((data.mode, data.require_cmd_held));
            self.begin_transition();
            return;
        }
        self.display_id = data.display_id;
        self.front_window = data.front_window;
        self.last_window_ids = data.last_window_ids;
        let hits = {
            let cache = self.thumbs.read().unwrap();
            data.items.iter().filter(|it| cache.get(&it.id).is_some_and(|th| th.pid == it.pid)).count()
        };
        util::log(&format!("overlay show windows={} cache_hits={hits} generation={}", data.items.len(), self.show_gen));
        {
            let mut core = self.shared.lock().unwrap();
            core.items = data.items;
            // Merge the current display's windows into the warm set instead of
            // replacing it (same logic as collect_items — see the note there
            // about not scoping `tracked` to one display).
            let mut ids: HashSet<u32> = core.tracked.iter().copied().collect();
            ids.extend(core.items.iter().map(|i| i.id));
            core.tracked = ids.into_iter().collect();
            core.refresh_all = true;
        }
        let sel_id = {
            let mut core = self.shared.lock().unwrap();
            // Sync with whatever is currently focused (external switches
            // count too): the frontmost window becomes the active one, the
            // previously active becomes `prev` (the first/selected item when
            // the overlay opens). `self.front_window` is the exact AX-focused
            // window captured before winflow takes focus, so multi-window apps
            // such as VSCode sync to the correct display/window.
            let f_id = self.front_window;
            if let Some(f) = f_id {
                if core.active != Some(f) {
                    // The window we are leaving becomes the toggle's previous
                    // half and the first/selected item next time the overlay
                    // opens.
                    core.prev = core.active;
                    core.active = Some(f);
                }
                touch_mru(&mut core.mru, f);
            }
            // Selection target: the window we switched FROM; fall back to the
            // second-most-recent MRU entry; finally to the active window.
            core.prev
                .filter(|id| core.items.iter().any(|i| i.id == *id))
                .or_else(|| {
                    core.mru
                        .get(1)
                        .filter(|id| core.items.iter().any(|i| i.id == **id))
                        .copied()
                })
                .or(core.active)
        };
        // Order: [prev] [active] [mru rest] [others by CG order].
        self.layout_items(sel_id);
        {
            let mut core = self.shared.lock().unwrap();
            if data.require_cmd_held && (!core.cmd_held || core.interaction_gen != data.interaction_gen) {
                return;
            }
            core.selection = 0;
            let pending = std::mem::take(&mut core.pending_nav);
            for dir in pending { core.nav_dir(dir); }
            core.hover = None;
            core.visible = true;
            core.cancelled = false;
            // The overlay is up: end the quick-tap window (the overlay is
            // dismissed by releasing ⌘; see the event-tap flags handler).
            core.quick_pending = false;
            core.quick_show_dispatched = false;
        }
        self.redraw();
        unsafe {
            let win = &*(self.panel.get() as *const NSWindow);
            let _: () = msg_send![&*win, makeKeyAndOrderFront: None::<&NSObject>];
            let app = NSApplication::sharedApplication(mtm());
            let _: () = msg_send![&app, activateIgnoringOtherApps: true];
        }
    }

    /// Re-query windows and store them in `core.items` (raw CG order) plus
    /// bookkeeping (frontmost window, fingerprint, tracked, refresh flag).
    /// Ordering/layout is done separately by `layout_items`.
    fn collect_items(&mut self) -> bool {
        let mode = self.shared.lock().unwrap().mode;
        // Keep the display chosen when the overlay opened. The fallback path
        // is only for an uninitialized/dev-triggered recollect.
        let display = if self.display_id != 0 {
            self.display_id
        } else {
            windows::focus_snapshot()
                .and_then(|f| f.display_id)
                .unwrap_or_else(|| unsafe { ffi::cursor_display() })
        };
        self.display_id = display;
        let dbounds = unsafe { ffi::display_bounds(display) };
        if let Some(scope) = &mut self.app_scope { scope.refresh(mtm()); }
        let Some(bounds) = dbounds else { return false };
        let (items, fingerprint) = windows::collect_snapshot(&self.cfg, mode,
            std::process::id(), &bounds, self.app_scope.as_ref());
        let after = windows::display_window_ids(bounds);
        if fingerprint != after { return false; }
        // The freshly collected list is in CG order (front-to-back); capture
        // the frontmost window of the front app BEFORE any MRU reorder.
        self.front_window = self
            .prev_app_pid
            .and_then(|p| items.iter().find(|i| i.pid == p).map(|i| i.id));
        // Remember the visible-window fingerprint for desktop-change detection.
        self.last_window_ids = after;
        let mut core = self.shared.lock().unwrap();
        core.items = items;
        // Merge the current display into the warm set; capture resyncs all
        // displays. Cache lifetime is independent of this visibility set.
        let mut ids: HashSet<u32> = core.tracked.iter().copied().collect();
        ids.extend(core.items.iter().map(|i| i.id));
        core.tracked = ids.into_iter().collect();
        core.refresh_all = true;
        true
    }

    /// Order `core.items` (selection/active/MRU) and rebuild layout rects.
    fn layout_items(&mut self, sel: Option<u32>) {
        self.content_dirty = true;
        let (sw, sh) = self.screen_size();
        let mut core = self.shared.lock().unwrap();
        let mru = core.mru.clone();
        let active = core.active;
        order_items(&mut core.items, &mru, sel, active);
        core.layout = Some(layout::compute(&core.items, sw, sh, &self.cfg));
        core.selection = core.selection.min(core.items.len().saturating_sub(1));
    }

    fn hide(&mut self, restore: bool) {
        self.show_gen = self.show_gen.wrapping_add(1);
        self.pending_show = None;
        self.transition_selection = None;
        let restore = restore && self.transition.is_none() && !self.suspension.paused();
        let was_visible = {
            let mut core = self.shared.lock().unwrap();
            // A completed older quick switch must not erase a newly pressed hotkey.
            if restore || !core.quick_pending {
                core.cancelled = true;
                core.quick_pending = false;
                core.quick_show_dispatched = false;
                core.pending_nav.clear();
            }
            if !core.visible { return; }
            core.visible = false;
            core.hover = None;
            persist_mru(&mut core);
            true
        };
        if !was_visible {
            return;
        }
        self.scroll_acc = 0.0;
        self.content_dirty = true;
        if self.initialized {
            unsafe {
                let win = &*(self.panel.get() as *const NSWindow);
                let _: () = msg_send![&*win, orderOut: None::<&NSObject>];
                let view=&*(self.image_view.get() as *const NSImageView);
                let _: () = msg_send![view, setImage: None::<&NSImage>];
            }
        }
        if restore {
            if let Some(pid) = self.prev_app_pid.take() {
                let original = { let c=self.shared.lock().unwrap(); c.items.iter().find(|it| Some(it.id)==self.front_window && it.pid==pid).cloned() };
                if let Some(item)=original { windows::activate_item(&item); }
                else if let Some(app) = windows::running_app(pid) {
                    unsafe { let _: bool = msg_send![&app, activateWithOptions: 2u64]; }
                }
            }
        } else {
            self.prev_app_pid = None;
        }
    }

    fn activate(&mut self, idx: usize) {
        let item = {
            let core = self.shared.lock().unwrap();
            core.items.get(idx).cloned()
        };
        let Some(item) = item else {
            self.hide(false);
            return;
        };
        // Never activate a card from the previous Space during a transition.
        let present = unsafe { ffi::display_bounds(self.display_id) }
            .map(windows::display_window_ids).is_some_and(|ids| ids.contains(&item.id));
        if self.suspension.paused() || !present {
            self.hide(false);
            return;
        }
        self.activate_item(item);
    }

    /// Activate a window (by item) and update the two-window toggle state.
    fn activate_item(&mut self, item: Item) {
        let input_gen = crate::state::INPUT_GEN.load(std::sync::atomic::Ordering::Relaxed);
        if !windows::activate_item(&item) {
            self.set_hint("无法激活该窗口，请稍后重试".into());
            let held = self.shared.lock().unwrap().cmd_held;
            if held { self.redraw(); } else { self.hide(true); }
            return;
        }
        {
            let mut core = self.shared.lock().unwrap();
            let active = core.active;
            // The window we are switching FROM becomes the toggle's previous
            // half. A no-op switch (target == current active) must not
            // overwrite `prev` with the active window itself, otherwise the
            // next quick tap would toggle to the same window.
            if active != Some(item.id) {
                core.prev = active;
                core.active = Some(item.id);
            }
            touch_mru(&mut core.mru, item.id);
            persist_mru(&mut core);
        }
        self.last_activate = Some(Instant::now());
        self.activation_gen = self.activation_gen.wrapping_add(1);
        let gen = self.activation_gen;


        // VSCode/Electron may asynchronously restore its previously focused
        // window just after the app comes front, overwriting the exact AX target
        // (often with a window on another display). Reassert after activation
        // settles. The main-thread handler checks both `gen` and frontmost PID,
        // so retries cannot steal focus back after a newer/external switch.
        if item.n_same_pid > 1 && windows::ax_available() {
            let retry = item.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(50));
                crate::state::dispatch_main(MainCmd::Refocus(retry.clone(), gen, input_gen));
                std::thread::sleep(std::time::Duration::from_millis(100));
                crate::state::dispatch_main(MainCmd::Refocus(retry, gen, input_gen));
            });
        }
        self.hide(false);
    }

    /// Quick-tap: switch straight to the previously focused window, no overlay.
    ///
    /// Maintains a strict two-window toggle (`active` ↔ `prev`) that tracks the
    /// REAL currently focused window: external switches move the pair forward
    /// to `[newly focused, previous focused]`. A short grace period after our
    /// own activation guards against the asynchronous `activateWithOptions`
    /// (the frontmost query lags briefly and would otherwise be misread as an
    /// external switch).
    fn quick_switch(&mut self, mode: Mode, nav: Vec<layout::Dir>) {
        self.show_gen = self.show_gen.wrapping_add(1);
        self.pending_show = None;
        if self.suspension.paused() { return; }
        if self.transition.is_some() || self.environment_check { self.collect_cache = None; }
        let focus = if self.shared.lock().unwrap().visible {
            self.prev_app_pid.map(|pid| windows::FocusSnapshot { pid, window_id: self.front_window, display_id: Some(self.display_id) })
        } else { windows::focus_snapshot() };
        let front_pid = focus.map(|f| f.pid);
        let app_scope = if mode == Mode::App {
            front_pid.and_then(|pid| windows::AppScope::for_pid(pid, mtm()))
        } else {
            None
        };
        let display = focus
            .and_then(|f| f.display_id)
            .unwrap_or_else(|| unsafe { ffi::cursor_display() });
        self.display_id=display;
        // Reuse a recent collect for the same display/mode/app membership so a rapid A↔B
        // toggle doesn't re-enumerate + sanitize the full CG window list on
        // every tap. Stale caches fall back to a fresh collect.
        let cache_hit = self.collect_cache.as_ref().is_some_and(|c| {
            c.mode == mode
                && c.display_id == display
                && c.app_scope == app_scope
                && c.at.elapsed() < COLLECT_CACHE_TTL
        });
        let mut items = if cache_hit {
            self.collect_cache.as_ref().unwrap().items.clone()
        } else {
            let dbounds = unsafe { ffi::display_bounds(display) };
            let items = windows::collect(
                &self.cfg,
                mode,
                std::process::id(),
                dbounds.as_ref(),
                app_scope.as_ref(),
            );
            self.collect_cache = Some(CollectCache {
                mode,
                display_id: display,
                app_scope,
                items: items.clone(),
                at: Instant::now(),
            });
            items
        };
        // Validate cached targets even if a workspace notification was delayed.
        let current_ids = unsafe { ffi::display_bounds(display) }
            .map(windows::display_window_ids).unwrap_or_default();
        items.retain(|it| current_ids.contains(&it.id));
        if items.is_empty() {
            util::log("quick switch: no windows");
            return;
        }
        let present = |id: u32| items.iter().any(|i| i.id == id);

        let (active, prev) = {
            let core = self.shared.lock().unwrap();
            (core.active, core.prev)
        };
        let recent = self
            .last_activate
            .is_some_and(|t| t.elapsed() < ACTIVATE_GRACE);

        let front = focus
            .and_then(|f| f.window_id)
            .filter(|id| present(*id))
            .or_else(|| {
                front_pid.and_then(|p| items.iter().find(|i| i.pid == p).map(|i| i.id))
            })
            .or_else(|| items.first().map(|i| i.id));

        // Currently focused window: trust our own recent activation; otherwise
        // follow the real frontmost window so external switches are picked up.
        let current = if recent {
            active.filter(|a| present(*a)).or(front)
        } else {
            front.or(active)
        }
        .unwrap_or(items[0].id);

        // The window that was focused before `current`.
        let prev = if active != Some(current) { active } else { prev };

        // Record the pair and align mode/MRU before activating; `activate_item`
        // then flips it to (active = target, prev = current).
        {
            let mut core = self.shared.lock().unwrap();
            core.mode = mode;
            core.mru = match mode {
                Mode::Space => core.mru_space.clone(),
                Mode::App => core.mru_app.clone(),
            };
            core.active = Some(current);
            core.prev = prev;
            touch_mru(&mut core.mru, current);
        }

        let target_id = toggle_target(&items, current, prev);
        let Some(target_id) = target_id else {
            util::log("quick switch: no other window to switch to");
            return;
        };
        let Some(target) = items.iter().find(|i| i.id == target_id).cloned() else {
            return;
        };

        // Logging disabled for performance.
        // util::log(&format!(
        //     "quick switch -> [{}] {} (mode={:?} active={:?} front={:?} recent={} current={} prev={:?})",
        //     target.pid, target.owner, mode, active, front, recent, current, prev
        // ));
        let target = if nav.is_empty() { target } else {
            let mru = self.shared.lock().unwrap().mru.clone();
            order_items(&mut items, &mru, Some(target.id), Some(current));
            let (sw, sh) = self.screen_size();
            let grid = layout::compute(&items, sw, sh, &self.cfg);
            let mut index = 0;
            for dir in nav { index = grid.nav(index, dir, true); }
            items[index].clone()
        };
        self.activate_item(target);
    }

    // ---------- tags (quick entries) ----------

    /// Keep operational feedback in diagnostics, without overlay footer text.
    fn set_hint(&mut self, text: String) {
        self.content_dirty = true;
        util::log(&text);
    }

    /// Double-`p` on the selected window: add its quick-entry tag, or remove
    /// it when already tagged. Slots are never compacted; a new tag takes the
    /// lowest free slot (free = empty, or its window closed), and the limit
    /// (MAX_TAGS) shows a hint instead of adding.
    fn toggle_tag(&mut self, window_id: u32) {
        // Query liveness BEFORE taking the Core lock: the CGWindowList call is
        // comparatively slow, so keep the lock hold short.
        let alive = windows::window_ids_all();
        let mut core = self.shared.lock().unwrap();

        // Already tagged → remove (toggle).
        if let Some(slot) = core.tags.iter().position(|t| *t == Some(window_id)) {
            core.tags[slot] = None;
            let n = slot + 1;
            drop(core);
            self.set_hint(format!("已移除标签 {}", n));
            self.redraw();
            return;
        }

        match crate::state::free_tag_slot(&core.tags, |w| alive.contains(&w)) {
            Some(slot) => {
                core.tags[slot] = Some(window_id);
                let n = slot + 1;
                drop(core);
                self.set_hint(format!("已添加标签 {}（⌘⇧{} 快速切换）", n, n));
            }
            None => {
                drop(core);
                self.set_hint(format!("标签已达上限（最多 {} 个）", crate::state::MAX_TAGS));
            }
        }
        self.redraw();
    }

    /// `⌘⇧1/2/3`: switch straight to the tagged window (any display, current
    /// Spaces). Frees a slot when its window has closed; a window that merely
    /// lives on another Space is out of scope (CGWindowList is on-screen
    /// only) and gets a hint instead.
    fn activate_tag(&mut self, n: usize) {
        let id = {
            let core = self.shared.lock().unwrap();
            core.tags.get(n - 1).copied().flatten()
        };
        let Some(id) = id else {
            self.set_hint(format!("标签 {} 未设置（⌘⇧{}）", n, n));
            self.redraw();
            return;
        };
        // Global on-screen set across all displays (current Spaces).
        let items = windows::collect(&self.cfg, Mode::Space, std::process::id(), None, None);
        if let Some(item) = items.iter().find(|i| i.id == id).cloned() {
            self.activate_item(item);
            return;
        }
        // Not visible on any display: the window either closed or is parked
        // on another Space. Free the slot only when it is truly gone.
        let alive = windows::window_ids_all().contains(&id);
        if !alive {
            let mut core = self.shared.lock().unwrap();
            if core.tags.get(n - 1) == Some(&Some(id)) {
                core.tags[n - 1] = None;
            }
        }
        self.set_hint(if alive {
            format!("标签 {}：窗口不在当前桌面", n)
        } else {
            format!("标签 {}：窗口已关闭，已清除该标签", n)
        });
        self.redraw();
    }

    // ---------- rendering ----------

    fn redraw(&mut self) {
        let (items, layout, selection, visible) = {
            let mut core = self.shared.lock().unwrap();
            let selection = core.selection;
            if let Some(l) = &mut core.layout {
                if l.ensure_visible(selection) { self.content_dirty = true; }
            }
            (
                core.items.clone(),
                core.layout.clone(),
                core.selection,
                core.visible,
            )
        };
        if !visible {
            return;
        }
        let Some(layout) = layout else { return };

        let (w,h) = (layout.total_w, layout.total_h);
        if self.content_dirty {
            let (img, _) = self.compose(&items, &layout, usize::MAX);
            dump_image_once(&img, w, h);
            unsafe {
                let iv = &*(self.image_view.get() as *const NSImageView);
                let _: () = msg_send![iv, setImage: &*img];
            }
            self.rebuild_accessibility(&items, &layout);
            self.content_dirty = false;
        }
        self.update_selection(&items, &layout, selection);
        crate::capture::wake();
        unsafe {
            let win = &*(self.panel.get() as *const NSWindow);
            let cur: NSRect = msg_send![&*win, frame];
            let (fx, fy, fw, fh) = self.target_screen_frame();
            let x = fx + (fw - w) / 2.0;
            let y = fy + (fh - h) / 2.0;
            let want = NSRect::new(NSPoint::new(x, y), NSSize::new(w, h));
            // Recenter whenever the size OR the on-screen position no longer
            // matches the target display. The size-only check let the panel
            // stay on the display of a previous show whenever two shows
            // produced the same layout size (equal-width displays + same row
            // count), so the overlay appeared on the startup desktop instead
            // of the focused window's display. (The panel is not user-draggable,
            // so recentering on every mismatch is always safe.)
            let size_changed =
                (cur.size.width - w).abs() > 0.5 || (cur.size.height - h).abs() > 0.5;
            let pos_changed = (cur.origin.x - x).abs() > 0.5 || (cur.origin.y - y).abs() > 0.5;
            if size_changed || pos_changed {
                let _: () = msg_send![&*win, setFrame: want, display: true];
            }
        }
    }

    /// Compose the whole grid into one NSImage (bottom-left coordinates).
    fn compose(
        &mut self,
        items: &[Item],
        layout: &layout::Layout,
        selection: usize,
    ) -> (Retained<NSImage>, (f64, f64)) {
        self.compose_count += 1;
        let w = layout.total_w;
        let h = layout.total_h;
        // Tag slots (window id -> tag number), copied out of the shared Core.
        let tags = self.shared.lock().unwrap().tags;

        // Build / refresh cached NSImage thumbnails (converted from CGImage).
        // Retain a short CG snapshot under the cache lock; AppKit conversion
        // and drawing happen after releasing it.
        let snapshots = {
            let mut thumbs = self.thumbs.write().unwrap();
            let now = Instant::now();
            items.iter().enumerate().map(|(i,it)| {
                if !layout.card_visible(i) { return None; }
                let th = thumbs.get_mut(&it.id).filter(|th| th.pid == it.pid)?;
                th.used = now;
                unsafe { ffi::CFRetain(th.image.0); }
                Some((th.gen, BorrowedImage(th.image.0)))
            }).collect::<Vec<_>>()
        };
        let mut ns_ptrs = Vec::with_capacity(items.len());
        for (it, snapshot) in items.iter().zip(snapshots) {
            if let Some((gen, cg)) = snapshot {
                if self.thumb_ns.get(&it.id).is_none_or(|(g,_)| *g != gen) {
                    let ns = build_ns_image(cg.0);
                    if let Some((_, old)) = self.thumb_ns.insert(it.id, (gen, ffi::MainThreadPtr(Retained::into_raw(ns).cast()))) {
                        unsafe { ffi::cf_release(old.get()); }
                    }
                }
                ns_ptrs.push(self.thumb_ns.get(&it.id).map(|(_,p)| p.get() as *const c_void));
            } else { ns_ptrs.push(None); }
        }
        for (i,it) in items.iter().enumerate() {
            if layout.card_visible(i) && !self.icons.contains_key(&it.pid) {
                if let Some(app) = windows::running_app(it.pid) {
                    let icon: Option<Retained<NSImage>> = unsafe { msg_send![&app, icon] };
                    if let Some(icon) = icon { self.icons.insert(it.pid, ffi::MainThreadPtr(Retained::into_raw(icon).cast())); }
                }
            }
        }
        let ids: HashSet<_> = items.iter().map(|it| it.id).collect();
        self.labels.retain(|id,_|ids.contains(id));
        let pids: HashSet<_> = items.iter().map(|it| it.pid).collect();
        self.icons.retain(|pid,p| {
            if pids.contains(pid) { true } else { unsafe { ffi::cf_release(p.get()); } false }
        });

        let img: Retained<NSImage> =
            unsafe { msg_send![NSImage::alloc(), initWithSize: NSSize::new(w, h)] };
        unsafe {
            let _: () = msg_send![&*img, lockFocus];

            // High-quality interpolation when drawing thumbnails (avoids
            // softening when the layout shrinks a thumbnail below 1:1).
            let gc = NSGraphicsContext::currentContext();
            if let Some(g) = gc {
                let _: () = msg_send![&g, setImageInterpolation: 3u64]; // NSImageInterpolationHigh
            }

            // background
            let bg = NSColor::colorWithCalibratedWhite_alpha(0.13, 0.94);
            let _: () = msg_send![&bg, setFill];
            let full = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w, h));
            let path: Retained<NSBezierPath> = msg_send![
                NSBezierPath::class(),
                bezierPathWithRoundedRect: full,
                xRadius: 18.0,
                yRadius: 18.0
            ];
            let _: () = msg_send![&path, fill];

            if items.is_empty() {
                let t = util::ns_string(if self.transition.is_some() { "正在更新窗口…" } else { "当前桌面没有可切换窗口" });
                let font = NSFont::boldSystemFontOfSize(14.0);
                let col = NSColor::colorWithCalibratedWhite_alpha(0.8, 1.0);
                let attrs = dict2(&*font_key(), &*font, &*color_key(), &*col);
                let at: Retained<NSAttributedString> = msg_send![
                    NSAttributedString::alloc(),
                    initWithString: &*t,
                    attributes: &*attrs
                ];
                let sz: NSSize = msg_send![&*at, size];
                let _: () = msg_send![
                    &*at,
                    drawAtPoint: NSPoint::new((w - sz.width) / 2.0, (h - sz.height) / 2.0)
                ];
            }

            for (i, item) in items.iter().enumerate() {
                if !layout.card_visible(i) { continue; }
                let r = &layout.rects[i];
                let is_sel = i == selection;

                // One card per window: thumbnail on top, title below, treated
                // as a single unit (the selection ring wraps both).
                let card = NSRect::new(
                    NSPoint::new(r.thumb.x, r.label.y),
                    NSSize::new(r.thumb.w, r.thumb.h + r.label.h),
                );
                let card_path: Retained<NSBezierPath> = msg_send![
                    NSBezierPath::class(),
                    bezierPathWithRoundedRect: card,
                    xRadius: 12.0,
                    yRadius: 12.0
                ];

                // Card background (lighter than the overlay so each window pops).
                let card_bg = NSColor::colorWithCalibratedWhite_alpha(0.24, 0.95);
                let _: () = msg_send![&card_bg, setFill];
                let _: () = msg_send![&card_path, fill];

                // Thumbnail area: a dark "screen" well with the window image,
                // clipped to the card's rounded corners.
                let trect = NSRect::new(
                    NSPoint::new(r.thumb.x, r.thumb.y),
                    NSSize::new(r.thumb.w, r.thumb.h),
                );
                if let Some(g) = NSGraphicsContext::currentContext() {
                    let _: () = msg_send![&g, saveGraphicsState];
                }
                let _: () = msg_send![&card_path, addClip];

                let well = NSColor::colorWithCalibratedWhite_alpha(0.09, 0.9);
                let _: () = msg_send![&well, setFill];
                let _: () = msg_send![NSBezierPath::class(), fillRect: trect];

                // window thumbnail (aspect-fit)
                if let Some(p) = ns_ptrs[i] {
                    let ns = &*(p as *const NSImage);
                    let sz: NSSize = msg_send![ns, size];
                    if sz.width > 1.0 && sz.height > 1.0 {
                        let scale = (r.thumb.w / sz.width).min(r.thumb.h / sz.height);
                        let dw = sz.width * scale;
                        let dh = sz.height * scale;
                        let drect = NSRect::new(
                            NSPoint::new(
                                r.thumb.x + (r.thumb.w - dw) / 2.0,
                                r.thumb.y + (r.thumb.h - dh) / 2.0,
                            ),
                            NSSize::new(dw, dh),
                        );
                        let _: () = msg_send![
                            ns,
                            drawInRect: drect,
                            fromRect: NSRect::ZERO,
                            operation: NSCompositingOperation::SourceOver,
                            fraction: 1.0
                        ];
                    }
                } else {
                    let text = util::ns_string("预览暂不可用");
                    let font = NSFont::systemFontOfSize(12.0);
                    let color = NSColor::colorWithCalibratedWhite_alpha(0.7, 1.0);
                    let attrs = dict2(&*font_key(), &*font, &*color_key(), &*color);
                    let label: Retained<NSAttributedString> = msg_send![NSAttributedString::alloc(),
                        initWithString: &*text, attributes: &*attrs];
                    let size: NSSize = msg_send![&*label, size];
                    let _: () = msg_send![&*label, drawAtPoint: NSPoint::new(
                        r.thumb.x + (r.thumb.w - size.width) / 2.0,
                        r.thumb.y + (r.thumb.h - size.height) / 2.0)];
                }

                if let Some(g) = NSGraphicsContext::currentContext() {
                    let _: () = msg_send![&g, restoreGraphicsState];
                }

                // Subtle card outline.
                let border = NSColor::colorWithCalibratedWhite_alpha(0.55, 0.22);
                let _: () = msg_send![&border, setStroke];
                let _: () = msg_send![&card_path, setLineWidth: 1.0];
                let _: () = msg_send![&card_path, stroke];

                if let Some(icon) = self.icons.get(&item.pid) {
                    let icon = &*(icon.get() as *const NSImage);
                    let _: () = msg_send![icon, drawInRect: NSRect::new(NSPoint::new(r.label.x+6.0, r.label.y+4.0), NSSize::new(16.0,16.0)),
                        fromRect: NSRect::ZERO, operation: NSCompositingOperation::SourceOver, fraction: 1.0];
                }
                let mut text_rect = *r;
                text_rect.label.x += 22.0;
                text_rect.label.w -= 22.0;
                let title=if item.title.is_empty() { &item.owner } else { &item.title };
                let width=(text_rect.label.w-16.0).max(0.0) as i64;
                let cached=self.labels.entry(item.id).or_insert_with(||(String::new(),-1,String::new()));
                if cached.0 != *title || cached.1 != width {
                    let font=NSFont::boldSystemFontOfSize(13.0);
                    let color=NSColor::whiteColor();
                    *cached=(title.clone(),width,fit_label_middle(title,width as f64,&font,&color));
                }
                draw_label(&cached.2, &text_rect, is_sel);

                // Tag badge: a numbered amber pill at the thumbnail's top-right
                // corner. Purely a visual mark — tags never affect ordering,
                // layout or selection.
                if let Some(tag_n) = tags.iter().position(|t| *t == Some(item.id)).map(|i| i + 1) {
                    let bw = 20.0;
                    let bh = 18.0;
                    let bx = r.thumb.x + r.thumb.w - bw - 6.0;
                    let by = r.thumb.y + r.thumb.h - bh - 6.0;
                    let bpath: Retained<NSBezierPath> = msg_send![
                        NSBezierPath::class(),
                        bezierPathWithRoundedRect: NSRect::new(NSPoint::new(bx, by), NSSize::new(bw, bh)),
                        xRadius: 5.0,
                        yRadius: 5.0
                    ];
                    let bcol = NSColor::colorWithSRGBRed_green_blue_alpha(0.95, 0.62, 0.05, 0.95);
                    let _: () = msg_send![&bcol, setFill];
                    let _: () = msg_send![&bpath, fill];
                    let num = util::ns_string(&format!("{}", tag_n));
                    let font = NSFont::boldSystemFontOfSize(12.0);
                    let wcol = NSColor::whiteColor();
                    let attrs = dict2(&*font_key(), &*font, &*color_key(), &*wcol);
                    let at: Retained<NSAttributedString> = msg_send![
                        NSAttributedString::alloc(),
                        initWithString: &*num,
                        attributes: &*attrs
                    ];
                    let sz: NSSize = msg_send![&*at, size];
                    let _: () = msg_send![&*at, drawAtPoint: NSPoint::new(
                        bx + (bw - sz.width) / 2.0,
                        by + (bh - sz.height) / 2.0
                    )];
                }
            }

            let _: () = msg_send![&*img, unlockFocus];
        }
        (img, (w, h))
    }

    fn rebuild_accessibility(&mut self, items: &[Item], layout: &layout::Layout) {
        let signature=items.iter().zip(&layout.rects).map(|(it,r)| (it.id,format!("{} — {}",it.owner,it.title),r.label.x as i64,r.label.y as i64,r.thumb.w as i64,r.thumb.h as i64)).collect::<Vec<_>>();
        if signature == self.ax_signature { return; }
        self.ax_signature=signature;
        unsafe {
            for p in self.ax_cards.drain(..) {
                let obj = &*(p.get() as *const AnyObject);
                let _: () = msg_send![obj, removeFromSuperview];
                ffi::cf_release(p.get());
            }
            let parent = &*(self.image_view.get() as *const NSImageView);
            let _: () = msg_send![parent, setAccessibilityElement: false];
            for (i,it) in items.iter().enumerate() {
                let r = &layout.rects[i];
                let button = objc2_app_kit::NSButton::new(mtm());
                let _: () = msg_send![&button, setFrame: NSRect::new(NSPoint::new(r.label.x,r.label.y), NSSize::new(r.thumb.w,r.thumb.h+r.label.h))];
                let _: () = msg_send![&button, setTransparent: true];
                let _: () = msg_send![&button, setTag: it.id as isize];
                let label = util::ns_string(&format!("{} — {}",it.owner,it.title));
                let _: () = msg_send![&button, setAccessibilityLabel: &*label];
                let _: () = msg_send![&button, setToolTip: &*label];
                let _: () = msg_send![&button, setTarget: accessibility_target()];
                let _: () = msg_send![&button, setAction: objc2::sel!(chooseWindow:)];
                let _: () = msg_send![parent, addSubview: &*button];
                self.ax_cards.push(ffi::MainThreadPtr(Retained::into_raw(button).cast()));
            }
        }
    }

    fn update_selection(&mut self, items: &[Item], layout: &layout::Layout, selection: usize) {
        unsafe {
            let ring = &*(self.selection_view.get() as *const AnyObject);
            let selected = items.get(selection);
            let _: () = msg_send![ring, setHidden: selected.is_none()];
            if let Some(r) = layout.rects.get(selection) {
                let _: () = msg_send![ring, setFrame: NSRect::new(NSPoint::new(r.label.x,r.label.y), NSSize::new(r.thumb.w,r.thumb.h+r.label.h))];
            }
            for p in &self.ax_cards {
                let button = &*(p.get() as *const AnyObject);
                let id: isize = msg_send![button, tag];
                let value = if selected.is_some_and(|it| it.id as isize == id) { "已选中" } else { "" };
                let _: () = msg_send![button, setAccessibilityValue: &*util::ns_string(value)];
            }
        }
    }

    // ---------- mouse ----------

    fn handle_mouse(&mut self, event: &NSEvent) {
        let visible = self.shared.lock().unwrap().visible;
        if !visible {
            return;
        }
        let window: Option<Retained<NSWindow>> = unsafe { msg_send![event, window] };
        if window.as_ref().is_none_or(|w| Retained::as_ptr(w).cast::<c_void>() != self.panel.get()) { return; }
        match event.r#type() {
            NSEventType::LeftMouseDown | NSEventType::RightMouseDown => {
                let p = event.locationInWindow();
                let hit = {
                    let core = self.shared.lock().unwrap();
                    core.layout.as_ref().and_then(|l| l.hit(p.x, p.y))
                };
                match hit {
                    Some(i) => self.activate(i),
                    None => self.hide(true),
                }
            }
            NSEventType::MouseMoved => {
                let p = event.locationInWindow();
                let mut changed = false;
                {
                    let mut core = self.shared.lock().unwrap();
                    let hit = core.layout.as_ref().and_then(|l| l.hit(p.x, p.y));
                    if core.hover != hit || hit.is_some_and(|i| core.selection != i) {
                        core.hover = hit;
                        // Hovering a thumbnail moves the selection, exactly
                        // like keyboard navigation: the blue box follows the
                        // mouse immediately, and release/click
                        // acts on the hovered window.
                        if let Some(i) = hit {
                            core.selection = i;
                        }
                        changed = true;
                    }
                }
                if changed {
                    self.redraw();
                }
            }
            NSEventType::ScrollWheel => {
                self.scroll_acc += event.scrollingDeltaY();
                if self.scroll_acc.abs() >= 15.0 {
                    let forward = self.scroll_acc > 0.0;
                    {
                        let mut core = self.shared.lock().unwrap();
                        if forward {
                            core.nav_prev();
                        } else {
                            core.nav_next();
                        }
                    }
                    self.scroll_acc = 0.0;
                    self.redraw();
                }
            }
            _ => {}
        }
    }

    fn refresh_visible_windows(&mut self) -> bool {
        let (old, old_layout, selected, mode) = {
            let c=self.shared.lock().unwrap();
            (c.items.clone(),c.layout.clone(),c.items.get(c.selection).map(|it|it.id),c.mode)
        };
        let Some(bounds)= (unsafe {ffi::display_bounds(self.display_id)}) else {return false};
        if let Some(scope)=&mut self.app_scope {scope.refresh(mtm());}
        let (mut items,ids)=windows::collect_snapshot(&self.cfg,mode,std::process::id(),&bounds,self.app_scope.as_ref());
        if ids != windows::display_window_ids(bounds) { return false; }
        let ranks:HashMap<_,_>=old.iter().enumerate().map(|(i,it)|(it.id,i)).collect();
        items.sort_by_key(|it| ranks.get(&it.id).copied().unwrap_or(usize::MAX));
        let layout=old_layout.map(|l|l.reconcile(&old,&items));
        {
            let mut c=self.shared.lock().unwrap();
            c.selection=selected.and_then(|id|items.iter().position(|it|it.id==id)).unwrap_or(c.selection.min(items.len().saturating_sub(1)));
            c.items=items; c.layout=layout; c.hover=None; c.refresh_all=true;
        }
        self.last_window_ids=ids;
        self.content_dirty=true;
        self.redraw();
        true
    }

    // ---------- periodic tick ----------

    fn tick(&mut self) {
        let visible = { self.shared.lock().unwrap().visible };
        if !self.suspension.paused() && (visible || self.environment_check || self.transition.is_some()) {
            let interval = if self.transition.is_some() { std::time::Duration::from_millis(100) }
                else { FINGERPRINT_INTERVAL };
            if self.last_fingerprint.elapsed() >= interval {
                self.last_fingerprint = Instant::now();
                if self.display_id == 0 {
                    self.display_id = windows::focus_snapshot().and_then(|f| f.display_id)
                        .unwrap_or_else(|| unsafe { ffi::cursor_display() });
                }
                if let Some(b) = unsafe { ffi::display_bounds(self.display_id) } {
                    let ids = windows::display_window_ids(b);
                    let space_notification = self.environment_check;
                    self.environment_check = false;
                    if ids != self.last_window_ids && self.transition.is_none() {
                        let overlap = ids.iter().any(|id| self.last_window_ids.contains(id));
                        if visible && !space_notification && overlap && self.refresh_visible_windows() { return; }
                        self.begin_transition();
                    }
                    let settled = self.transition.as_mut().is_some_and(|t| t.observe(&ids, Instant::now()));
                    if settled {
                        self.transition = None;
                        self.last_window_ids = ids;
                        if visible {
                            if !self.collect_items() {
                                self.begin_transition();
                                return;
                            }
                            let selected = self.transition_selection.take();
                            self.layout_items(selected);
                            self.thumb_dirty = true;
                        } else if let Some((mode, require)) = self.pending_show.take() {
                            if !require || self.shared.lock().unwrap().cmd_held {
                                self.show(mode, require);
                            }
                        }
                        util::log("desktop window set settled");
                    }
                }
            }
        }
        // Coalesced thumbnail redraw: many ThumbUpdated commands may arrive in
        // one burst (e.g. first show), so recompose once per tick instead of
        // once per thumbnail.
        if self.thumb_dirty {
            self.thumb_dirty = false;
            self.redraw();
        }
        // Only NSImage wrappers belong to main. Pixel cache lifetime is
        // managed by capture's TTL/byte-budget policy, independently of Space.
        if self.last_gc.elapsed() >= std::time::Duration::from_secs(1) {
            self.last_gc = Instant::now();
            let (cached, displayed) = {
                let core = self.shared.lock().unwrap();
                let displayed: HashSet<_> = if core.visible {
                    core.items.iter().map(|i| i.id).collect()
                } else { HashSet::new() };
                drop(core);
                let cache = self.thumbs.read().unwrap();
                (cache.keys().copied().collect::<HashSet<_>>(), displayed)
            };
            self.thumb_ns.retain(|id, (_, p)| {
                let keep = cached.contains(id) && displayed.contains(id);
                if !keep { unsafe { ffi::cf_release(p.get() as *const c_void) }; }
                keep
            });
        }
    }

    fn begin_transition(&mut self) {
        self.content_dirty = true;
        self.show_gen = self.show_gen.wrapping_add(1);
        self.collect_cache = None;
        self.transition = Some(crate::lifecycle::StableSet::new(Instant::now()));
        self.thumbs.write().unwrap().invalidate(self.suspension.paused());
        {
            let mut core = self.shared.lock().unwrap();
            core.refresh_all = true;
            if core.visible {
                if self.transition_selection.is_none() {
                    self.transition_selection = core.items.get(core.selection).map(|i| i.id);
                }
                // Keep panel geometry stable but remove cross-Space targets.
                core.items.clear();
                if let Some(layout) = &mut core.layout {
                    layout.rows.clear();
                    layout.rects.clear();
                }
                core.selection = 0;
                core.hover = None;
            }
        }
        crate::capture::wake();
        self.redraw();
    }

    fn lifecycle(&mut self, event: crate::lifecycle::Event) {
        util::log(&format!("workspace lifecycle: {event:?}"));
        self.collect_cache = None;
        if matches!(event, crate::lifecycle::Event::Space) {
            // Notification is global. Check this display before changing its
            // list; the capture scheduler resyncs all monitors independently.
            self.environment_check = true;
            self.thumbs.write().unwrap().invalidate(self.suspension.paused());
            self.shared.lock().unwrap().refresh_all = true;
            crate::capture::wake();
            // Any collection in progress is untrusted, even in the same mode.
            self.show_gen = self.show_gen.wrapping_add(1);
            if self.pending_show.is_some() { self.begin_transition(); }
            return;
        }
        if !self.suspension.update(event) { return; }
        let paused = self.suspension.paused();
        self.activation_gen = self.activation_gen.wrapping_add(1);
        self.begin_transition();
        if paused {
            // Cancel this interaction rather than accidentally activating its
            // selection on wake due to a delayed Command-release notification.
            self.hide(false);
            let mut core = self.shared.lock().unwrap();
            core.quick_pending = false;
            core.quick_show_dispatched = false;
            core.cmd_held = false;
            core.interaction_gen = core.interaction_gen.wrapping_add(1);
        } else {
            self.environment_check = true;
            // Release cached AppKit representations; keep last good CGImages.
            for (_, (_, p)) in self.thumb_ns.drain() {
                unsafe { ffi::cf_release(p.get() as *const c_void) };
            }
        }
    }

    // ---------- setup ----------

    fn ensure_panel(&mut self) {
        if self.initialized {
            return;
        }
        unsafe {
            let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(200.0, 200.0));
            let win: Retained<NSWindow> = msg_send![
                NSWindow::alloc(mtm()),
                initWithContentRect: rect,
                styleMask: NSWindowStyleMask::Borderless,
                backing: NSBackingStoreType::Buffered,
                defer: false
            ];
            let clear = NSColor::clearColor();
            let _: () = msg_send![&win, setBackgroundColor: &*clear];
            let _: () = msg_send![&win, setOpaque: false];
            let _: () = msg_send![&win, setHasShadow: false];
            // Above normal windows + menus, below the screen saver.
            let _: () = msg_send![&win, setLevel: ffi::NSPOPUP_MENU_LEVEL];
            // Join all Spaces so the overlay is reachable everywhere.
            let _: () = msg_send![&win, setCollectionBehavior: ffi::NS_COLLECTION_BEHAVIOR];
            let _: () = msg_send![&win, setAcceptsMouseMovedEvents: true];
            let _: () = msg_send![&win, setReleasedWhenClosed: false];
            let _: () = msg_send![&win, setIgnoresMouseEvents: false];

            let iv: Retained<NSImageView> = msg_send![NSImageView::alloc(mtm()), initWithFrame: rect];
            let _: () = msg_send![&iv, setImageScaling: NSImageScaling::ScaleNone];
            let _: () = msg_send![&win, setContentView: &*iv];

            // Separate native ring: navigation does not re-rasterize cards.
            let ring: objc2::rc::Allocated<AnyObject> = msg_send![objc2::runtime::AnyClass::get(c"NSBox").unwrap(), alloc];
            let ring: Retained<AnyObject> = msg_send![ring, initWithFrame: NSRect::ZERO];
            let _: () = msg_send![&ring, setBoxType: 4usize]; // NSBoxCustom
            let _: () = msg_send![&ring, setTitlePosition: 0usize];
            let _: () = msg_send![&ring, setBorderType: 1usize];
            let _: () = msg_send![&ring, setBorderWidth: 3.0f64];
            let _: () = msg_send![&ring, setCornerRadius: 12.0f64];
            let _: () = msg_send![&ring, setFillColor: &*NSColor::clearColor()];
            let _: () = msg_send![&ring, setBorderColor: &*NSColor::keyboardFocusIndicatorColor()];
            let _: () = msg_send![&ring, setAccessibilityElement: false];
            let _: () = msg_send![&iv, addSubview: &*ring];
            self.selection_view = ffi::MainThreadPtr(Retained::into_raw(ring).cast());
            // Local monitor: mouse events only (keys are handled by the tap).
            // Only swallow events while the overlay is visible; otherwise pass
            // them through so other app UI (e.g. the settings panel) stays
            // fully clickable.
            let mask = NSEventMask::LeftMouseDown
                | NSEventMask::LeftMouseUp
                | NSEventMask::RightMouseDown
                | NSEventMask::RightMouseUp
                | NSEventMask::MouseMoved
                | NSEventMask::ScrollWheel;
            let shared = self.shared.clone();
            let blk: RcBlock<dyn Fn(std::ptr::NonNull<NSEvent>) -> *mut NSEvent> =
                RcBlock::new(move |event: std::ptr::NonNull<NSEvent>| -> *mut NSEvent {
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let visible = shared.lock().unwrap_or_else(|e| e.into_inner()).visible;
                    if !visible {
                        return event.as_ptr();
                    }
                    let e: &NSEvent = event.as_ref();
                    with_app(|a| a.handle_mouse(e));
                    std::ptr::null_mut() // swallow: the overlay handles the mouse
                    }));
                    outcome.unwrap_or(std::ptr::null_mut())
                });
            let mon: Option<Retained<AnyObject>> = msg_send![
                NSEvent::class(),
                addLocalMonitorForEventsMatchingMask: mask,
                handler: &*blk
            ];

            self.panel = ffi::MainThreadPtr(Retained::into_raw(win) as *mut c_void);
            self.image_view = ffi::MainThreadPtr(Retained::into_raw(iv) as *mut c_void);
            if let Some(m) = mon {
                self._monitor = ffi::MainThreadPtr(Retained::into_raw(m) as *mut c_void);
            }
            self.initialized = true;
        }
    }

    fn warn_permissions(&mut self) {
        // The startup dialog (permissions::prompt_if_missing) is the proactive
        // prompt; here we only re-log in case permissions were revoked later.
        if !self.warned_screen {
            self.warned_screen = true;
            if !unsafe { ffi::screen_capture_access() } {
                util::log("Screen Recording permission missing — thumbnails will be empty.");
            }
        }
        if !self.warned_ax {
            self.warned_ax = true;
            if !windows::ax_available() {
                util::log("Accessibility permission missing — ⌘Tab/⌘` interception disabled.");
            }
        }
    }

    /// Size of the display the overlay is scoped to (points).
    fn screen_size(&self) -> (f64, f64) {
        let (_, _, w, h) = self.target_screen_frame();
        (w, h)
    }

    /// AppKit frame of the target display (bottom-left origin). Falls back to
    /// the main screen when the display can't be resolved.
    fn target_screen_frame(&self) -> (f64, f64, f64, f64) {
        let scr = self.screen_for_display().or_else(|| NSScreen::mainScreen(mtm()));
        match scr {
            Some(s) => {
                let f: NSRect = unsafe { msg_send![&s, frame] };
                (f.origin.x, f.origin.y, f.size.width, f.size.height)
            }
            None => (0.0, 0.0, 1440.0, 900.0),
        }
    }

    /// Find the NSScreen whose display id matches `self.display_id`.
    fn screen_for_display(&self) -> Option<Retained<NSScreen>> {
        if self.display_id == 0 {
            return None;
        }
        unsafe {
            let screens = NSScreen::screens(mtm());
            for s in screens.iter() {
                let desc: Retained<NSDictionary<NSObject, NSObject>> =
                    msg_send![&s, deviceDescription];
                let key = util::ns_string("NSScreenNumber");
                let num: Option<Retained<NSObject>> = msg_send![&desc, objectForKey: &*key];
                if let Some(n) = num {
                    let v: u32 = msg_send![&n, unsignedIntValue];
                    if v == self.display_id {
                        return Some(Retained::clone(&s));
                    }
                }
            }
        }
        None
    }
}

/// Offscreen AppKit smoke check with synthetic windows; never installs a tap,
/// captures another app, orders a window front, or changes focus.
#[cfg(debug_assertions)]
pub fn render_smoke(path: &std::path::Path) {
    let _app = NSApplication::sharedApplication(mtm());
    let cfg=Config::default();
    let shared=Arc::new(Mutex::new(Core::new(true)));
    init_app(cfg.clone(),shared.clone(),Arc::new(RwLock::new(ThumbCache::new())));
    {
        let mut c=shared.lock().unwrap();
        c.items=(1..=6).map(|id| Item { id,pid:std::process::id() as i32,owner:"winflow".into(),
            title:format!("项目 {id} — 长标题窗口识别测试 — workspace"),aspect:1.6,
            x:0.0,y:0.0,w:800.0,h:500.0,n_same_pid:6 }).collect();
        c.layout=Some(layout::compute(&c.items,1280.0,800.0,&cfg));
        c.visible=true;
    }
    with_app(|a| {
        a.ensure_panel();
        a.redraw();
        a.shared.lock().unwrap().selection=3;
        a.redraw();
        assert_eq!(a.compose_count,1,"selection must reuse the rasterized cards");
        let started=Instant::now();
        for index in 0..120 {a.shared.lock().unwrap().selection=index%6;a.redraw();}
        assert_eq!(a.compose_count,1);
        println!("120 selection updates: {:?}; grid compositions: {}",started.elapsed(),a.compose_count);
        a.shared.lock().unwrap().selection=3;a.redraw();
        assert_eq!(a.ax_cards.len(),6);
        // Exercise the retained CGImage -> NSImage path with generated pixels.
        unsafe {
            let space=ffi::CGColorSpaceCreateDeviceRGB();
            let ctx=ffi::CGBitmapContextCreate(std::ptr::null_mut(),320,200,8,320*4,space,1 | (4<<12));
            assert!(!ctx.is_null());
            let bytes=std::slice::from_raw_parts_mut(ffi::CGBitmapContextGetData(ctx).cast::<u8>(),320*200*4);
            for (i,pixel) in bytes.chunks_exact_mut(4).enumerate() {
                pixel.copy_from_slice(&[(i%320) as u8,((i/320)%200) as u8,100,255]);
            }
            let image=ffi::CGBitmapContextCreateImage(ctx);
            assert!(!image.is_null());
            ffi::CGContextRelease(ctx);ffi::CGColorSpaceRelease(space);
            let now=Instant::now();
            a.thumbs.write().unwrap().insert(4,crate::capture::Thumb{image:ffi::CgImage(image),at:now,used:now,gen:1,epoch:0,bytes:320*200*4,pid:std::process::id() as i32,resolution:200});
        }
        a.content_dirty=true;a.redraw();
        assert!(a.thumb_ns.contains_key(&4));
        unsafe {
            let view=&*(a.image_view.get() as *const NSImageView);
            let bounds:NSRect=msg_send![view,bounds];
            let rep:Retained<objc2_app_kit::NSBitmapImageRep>=msg_send![view,bitmapImageRepForCachingDisplayInRect:bounds];
            let _:()=msg_send![view,cacheDisplayInRect:bounds,toBitmapImageRep:&*rep];
            let properties=NSDictionary::<NSObject,NSObject>::new();
            let data:Retained<objc2_foundation::NSData>=msg_send![&rep,representationUsingType:4usize,properties:&*properties];
            let ok:bool=msg_send![&data,writeToFile:&*util::ns_string(&path.to_string_lossy()),atomically:true];
            assert!(ok);
            let first=&*(a.ax_cards[0].get() as *const AnyObject);
            let label:Retained<NSString>=msg_send![first,accessibilityLabel];
            assert!(label.to_string().contains("项目 1"));
        }
        a.shared.lock().unwrap().visible=false;
    });
}

struct BorrowedImage(ffi::CGImageRef);
impl Drop for BorrowedImage { fn drop(&mut self) { unsafe { ffi::cf_release(self.0); } } }

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "WinflowAccessibilityTarget"]
    struct AccessibilityTarget;
    unsafe impl NSObjectProtocol for AccessibilityTarget {}
    impl AccessibilityTarget {
        #[unsafe(method(chooseWindow:))]
        fn choose_window(&self, sender: &AnyObject) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let id: isize = unsafe { msg_send![sender, tag] };
                crate::state::dispatch_main(MainCmd::ActivateWindow(id as u32));
            }));
        }
    }
);
fn accessibility_target() -> &'static AccessibilityTarget {
    static TARGET: OnceLock<ffi::ProcessPtr> = OnceLock::new();
    let p = TARGET.get_or_init(|| {
        let target: Retained<AccessibilityTarget> = unsafe { msg_send![AccessibilityTarget::alloc(), init] };
        ffi::ProcessPtr(Retained::into_raw(target).cast())
    });
    unsafe { &*(p.get() as *const AccessibilityTarget) }
}

fn fit_label_middle(s: &str, max_w: f64, font: &NSFont, color: &NSColor) -> String {
    if text_width(s,font,color) <= max_w { return s.into(); }
    let chars: Vec<_> = s.chars().collect();
    let (mut lo,mut hi) = (0,chars.len());
    let make = |n: usize| {
        let front = (n+1)/2;
        format!("{}…{}", chars[..front].iter().collect::<String>(), chars[chars.len()-(n-front)..].iter().collect::<String>())
    };
    while lo < hi { let mid = (lo+hi+1)/2; if text_width(&make(mid),font,color) <= max_w { lo=mid; } else { hi=mid-1; } }
    make(lo)
}

// ---------- helpers ----------

fn persist_mru(core: &mut Core) {
    match core.mode {
        Mode::Space => core.mru_space = core.mru.clone(),
        Mode::App => core.mru_app = core.mru.clone(),
    }
}

/// Move `id` to the front of the MRU deque.
fn touch_mru(mru: &mut std::collections::VecDeque<u32>, id: u32) {
    if let Some(pos) = mru.iter().position(|x| *x == id) {
        mru.remove(pos);
    }
    mru.push_front(id);
}

/// Pick the window a quick tap should toggle to. Given the current window and
/// the stored previous window, return the previous window if it is still a
/// valid, different item; otherwise the first window in the list that is not
/// the current one (the user's default "previous").
fn toggle_target(items: &[Item], current: u32, prev: Option<u32>) -> Option<u32> {
    let present = |id: u32| items.iter().any(|i| i.id == id);
    prev.filter(|p| *p != current && present(*p))
        .or_else(|| items.iter().find(|i| i.id != current).map(|i| i.id))
}

/// Order items as: [sel] [active] [mru rest] [others by original (CG) order].
/// `sel` is the window that should be selected (0) when the overlay opens.
fn order_items(
    items: &mut [Item],
    mru: &std::collections::VecDeque<u32>,
    sel: Option<u32>,
    active: Option<u32>,
) {
    let mut rank: HashMap<u32, usize> = HashMap::new();
    let mut next = 0usize;
    if let Some(s) = sel {
        rank.insert(s, next);
        next += 1;
    }
    if let Some(a) = active {
        if Some(a) != sel {
            rank.insert(a, next);
            next += 1;
        }
    }
    for id in mru.iter() {
        if !rank.contains_key(id) {
            rank.insert(*id, next);
            next += 1;
        }
    }
    items.sort_by_key(|it| rank.get(&it.id).copied().unwrap_or(usize::MAX));
}

/// Dev aid: write the composed overlay to a PNG when WINFLOW_RENDER_OUT is set.
fn dump_image_once(img: &NSImage, w: f64, h: f64) {
    use std::sync::OnceLock;
    static DONE: OnceLock<bool> = OnceLock::new();
    let Some(path) = std::env::var("WINFLOW_RENDER_OUT").ok() else { return };
    if DONE.set(true).is_err() {
        return;
    }
    unsafe {
        // NSBitmapImageRep from the NSImage's TIFF representation.
        let tiff: Option<Retained<objc2_foundation::NSData>> =
            msg_send![img, TIFFRepresentation];
        let rep: Option<Retained<objc2_app_kit::NSBitmapImageRep>> =
            msg_send![objc2_app_kit::NSBitmapImageRep::class(), imageRepWithData: tiff.as_deref().unwrap()];
        let png: Option<Retained<objc2_foundation::NSData>> =
            msg_send![rep.as_deref().unwrap(), representationUsingType: 4u64, properties: None::<&NSDictionary<NSObject, NSObject>>];
        if let Some(p) = png {
            let ns = util::ns_string(&path);
            let ok: bool = msg_send![&p, writeToFile: &*ns, atomically: true];
            util::log(&format!("rendered overlay {}x{} -> {} ({})", w, h, path, ok));
        }
    }
}

/// Highest backing scale factor across all screens (>= 1.0). Thumbnails are
/// captured at this scale so they display 1:1 (crisp) instead of being
/// upscaled by the renderer.
pub fn screen_scale() -> f64 {
    static SCALE: OnceLock<f64> = OnceLock::new();
    *SCALE.get_or_init(|| {
        let mut best = 1.0f64;
        unsafe {
            let screens = NSScreen::screens(mtm());
            for s in screens.iter() {
                let f: f64 = msg_send![&s, backingScaleFactor];
                if f > best {
                    best = f;
                }
            }
        }
        best.max(1.0)
    })
}

fn build_ns_image(cg: ffi::CGImageRef) -> Retained<NSImage> {
    unsafe {
        let (pw, ph) = ffi::cg_image_size(cg);
        let scale = screen_scale();
        let sz = NSSize::new(pw as f64 / scale, ph as f64 / scale);
        // Borrowed reference: `initWithCGImage:size:` retains the CGImage
        // (verified empirically: retain count 2→3), and the Thumb cache keeps
        // its own +1. Never transfer ownership here — that caused a double
        // release (Thumb + snapshot rep both thought they owned the +1).
        let cg_ref = &*(cg as *const objc2_core_graphics::CGImage);
        objc2_app_kit::NSImage::initWithCGImage_size(NSImage::alloc(), cg_ref, sz)
    }
}

fn font_key() -> &'static NSString {
    static KEY: OnceLock<ffi::ProcessPtr> = OnceLock::new();
    let p = KEY.get_or_init(|| {
        ffi::ProcessPtr(Retained::into_raw(util::ns_string("NSFont")) as *const c_void)
    });
    unsafe { &*(p.get() as *const NSString) }
}

fn color_key() -> &'static NSString {
    static KEY: OnceLock<ffi::ProcessPtr> = OnceLock::new();
    let p = KEY.get_or_init(|| {
        ffi::ProcessPtr(Retained::into_raw(util::ns_string("NSColor")) as *const c_void)
    });
    unsafe { &*(p.get() as *const NSString) }
}

/// NSDictionary with two object/key pairs.
fn dict2(
    k1: &NSObject,
    v1: &NSObject,
    k2: &NSObject,
    v2: &NSObject,
) -> Retained<NSDictionary<NSObject, NSObject>> {
    unsafe {
        let keys = [
            k1 as *const NSObject as *const AnyObject,
            k2 as *const NSObject as *const AnyObject,
        ];
        let vals = [
            v1 as *const NSObject as *const AnyObject,
            v2 as *const NSObject as *const AnyObject,
        ];
        msg_send![
            NSDictionary::<NSObject, NSObject>::class(),
            dictionaryWithObjects: vals.as_ptr(),
            forKeys: keys.as_ptr(),
            count: 2usize
        ]
    }
}

fn draw_label(title: &str, r: &layout::ItemRect, is_sel: bool) {
    unsafe {
        // Subtle divider between the thumbnail and the title.
        let div = NSColor::colorWithCalibratedWhite_alpha(0.9, 0.14);
        let _: () = msg_send![&div, setFill];
        let div_rect = NSRect::new(
            NSPoint::new(r.label.x + 8.0, r.label.y + r.label.h - 1.0),
            NSSize::new(r.label.w - 16.0, 1.0),
        );
        let _: () = msg_send![NSBezierPath::class(), fillRect: div_rect];

        let font = NSFont::boldSystemFontOfSize(13.0);
        let col = NSColor::colorWithCalibratedWhite_alpha(if is_sel { 0.90 } else { 0.80 }, 1.0);
        // Labels are measured/cached with a middle ellipsis by the compositor.
        let ns = util::ns_string(title);
        let attrs = dict2(&*font_key(), &*font, &*color_key(), &*col);
        let at: Retained<NSAttributedString> = msg_send![
            NSAttributedString::alloc(),
            initWithString: &*ns,
            attributes: &*attrs
        ];
        let sz: NSSize = msg_send![&*at, size];
        let x = r.label.x + (r.label.w - sz.width) / 2.0;
        let y = r.label.y + (r.label.h - sz.height) / 2.0;
        let _: () = msg_send![&*at, drawAtPoint: NSPoint::new(x, y)];
    }
}

/// Rendered width of `s` with the given font/color (measured directly via
/// NSString `sizeWithAttributes:`, avoiding an NSAttributedString allocation
/// on every measurement — `fit_label` measures repeatedly during its binary
/// search).
fn text_width(s: &str, font: &NSFont, color: &NSColor) -> f64 {
    unsafe {
        let ns = util::ns_string(s);
        let attrs = dict2(&*font_key(), font, &*color_key(), color);
        let sz: NSSize = msg_send![&*ns, sizeWithAttributes: &*attrs];
        sz.width
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_set_get_roundtrip() {
        // Exercise the exact functions the settings-panel OK button calls.
        set_capture_interval(25);
        assert_eq!(current_capture_interval(), 25);
        set_capture_interval(1);
        assert_eq!(current_capture_interval(), 1);
        // out-of-range clamps
        set_capture_interval(0);
        assert_eq!(current_capture_interval(), 1);
        set_capture_interval(99999);
        assert_eq!(current_capture_interval(), 3600);
    }
}

#[cfg(test)]
mod order_tests {
    use super::*;
    use crate::state::Item;
    use std::collections::VecDeque;

    fn item(id: u32) -> Item {
        Item { id, pid: 1, owner: "o".into(), title: "t".into(), aspect: 1.0, x: 0.0, y: 0.0, w: 100.0, h: 100.0, n_same_pid: 1 }
    }

    fn ids(items: &[Item]) -> Vec<u32> {
        items.iter().map(|i| i.id).collect()
    }

    #[test]
    fn order_after_a_to_b() {
        // After switching A→B: prev=A(sel), active=B, mru=[B,A,C,D]
        // CG order was [C,A,B,D]; result must be [A,B,C,D] (A selected).
        let mut items = vec![item(3), item(1), item(2), item(4)];
        let mut mru = VecDeque::new();
        for id in [2, 1, 3, 4] {
            mru.push_back(id);
        }
        order_items(&mut items, &mru, Some(1), Some(2));
        assert_eq!(ids(&items), vec![1, 2, 3, 4]);
    }

    #[test]
    fn order_after_b_to_a_toggle() {
        // Toggle back B→A: prev=B(sel), active=A, mru=[A,B,C,D] → [B,A,C,D]
        let mut items = vec![item(1), item(2), item(3), item(4)];
        let mut mru = VecDeque::new();
        for id in [1, 2, 3, 4] {
            mru.push_back(id);
        }
        order_items(&mut items, &mru, Some(2), Some(1));
        assert_eq!(ids(&items), vec![2, 1, 3, 4]);
    }

    #[test]
    fn order_external_switch() {
        // Externally switched to D: prev=C(sel), active=D, mru=[D,C,A,B]
        let mut items = vec![item(1), item(2), item(3), item(4)];
        let mut mru = VecDeque::new();
        for id in [4, 3, 1, 2] {
            mru.push_back(id);
        }
        order_items(&mut items, &mru, Some(3), Some(4));
        assert_eq!(ids(&items), vec![3, 4, 1, 2]);
    }

    #[test]
    fn order_first_show() {
        // First ever show: sel=active=F → F first, rest by CG order.
        let mut items = vec![item(1), item(2), item(3)];
        order_items(&mut items, &VecDeque::new(), Some(1), Some(1));
        assert_eq!(ids(&items), vec![1, 2, 3]);
    }

    #[test]
    fn touch_mru_moves_to_front() {
        let mut mru: VecDeque<u32> = [1, 2, 3].into_iter().collect();
        touch_mru(&mut mru, 2);
        assert_eq!(mru.iter().copied().collect::<Vec<_>>(), vec![2, 1, 3]);
        touch_mru(&mut mru, 2); // already front: unchanged
        assert_eq!(mru.iter().copied().collect::<Vec<_>>(), vec![2, 1, 3]);
    }

    #[test]
    fn toggle_target_prefers_prev() {
        let items = vec![item(1), item(2), item(3)];
        assert_eq!(toggle_target(&items, 1, Some(2)), Some(2));
    }

    #[test]
    fn toggle_target_skips_prev_equal_current() {
        let items = vec![item(1), item(2), item(3)];
        // prev == current: fall back to the first other window.
        assert_eq!(toggle_target(&items, 1, Some(1)), Some(2));
    }

    #[test]
    fn toggle_target_defaults_to_first_other_window() {
        let items = vec![item(1), item(2), item(3)];
        assert_eq!(toggle_target(&items, 1, None), Some(2));
        // stale prev (not in items) is treated the same as no prev.
        assert_eq!(toggle_target(&items, 1, Some(99)), Some(2));
        // current is the first item: skip to the second.
        assert_eq!(toggle_target(&items, 2, None), Some(1));
    }

    #[test]
    fn toggle_target_none_for_single_window() {
        let items = vec![item(1)];
        assert_eq!(toggle_target(&items, 1, None), None);
    }
}

fn accept_show(current: u64, result: u64, interaction: u64, result_interaction: u64) -> bool {
    current == result && interaction == result_interaction
}

#[cfg(test)]
mod generation_tests {
    use super::accept_show;
    #[test]
    fn obsolete_show_cannot_reappear_after_release_or_new_desktop() {
        assert!(accept_show(4, 4, 2, 2));
        assert!(!accept_show(5, 4, 2, 2));
        assert!(!accept_show(4, 4, 3, 2));
    }
}
