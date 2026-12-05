//! Shared state (Core) plus the global event-tap / tick / dispatch plumbing.
//!
//! Threading model:
//! - `Core` is behind a Mutex, touched by the event-tap thread, capture threads
//!   and the main thread. It contains no AppKit objects, so it is Send.
//! - All UI work (panel, rendering, activation) happens on the main thread.
//!   Background threads only mutate `Core` and dispatch `MainCmd` to the main
//!   queue via a CFRunLoopTimer.

use crate::ffi;
use crate::layout::{self, Dir};
use crate::util;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Condvar};
use std::sync::atomic::{AtomicU64, Ordering};

/// Invalidates delayed focus repair after subsequent keyboard/pointer intent.
pub static INPUT_GEN: AtomicU64 = AtomicU64::new(0);
static QUICK_WAKE: Condvar = Condvar::new();
static TICK_THREAD: std::sync::OnceLock<std::thread::Thread> = std::sync::OnceLock::new();

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// Every active window on the current Space (one entry per window).
    Space,
    /// Subset of Space: all windows of the frontmost app.
    App,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub id: u32,
    pub pid: i32,
    pub owner: String,
    pub title: String,
    /// width/height, clamped to a sane range for layout.
    pub aspect: f64,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    /// Number of windows with the same PID across all on-screen displays.
    /// `1` lets `activate_item` skip the AX raise/focus round trips entirely.
    pub n_same_pid: usize,
}

/// Fixed hotkeys — they deliberately override the system shortcuts:
/// `⌘Tab` (space switcher) and `⌘\`` (current-app switcher). The HID-level
/// event tap swallows the keydowns so the system switcher never appears.
pub const HOTKEY_SPACE: Hotkey =
    Hotkey { mods: ffi::KCG_EVENT_FLAG_COMMAND, keycode: ffi::KVK_TAB };
pub const HOTKEY_APP: Hotkey =
    Hotkey { mods: ffi::KCG_EVENT_FLAG_COMMAND, keycode: ffi::KVK_ANSI_GRAVE };

/// Maximum number of quick-entry tags (`⌘⇧1` / `⌘⇧2` / `⌘⇧3`).
pub const MAX_TAGS: usize = 3;
/// Max gap between the two `p` presses that toggles a tag (double-tap).
pub const DOUBLE_P_MS: u64 = 400;

/// Lowest free tag slot (0-based, = tag number − 1): a slot is free when it
/// is empty or when its window is no longer alive (per `alive`). Returns
/// `None` when all slots are taken by live windows. Slots are NEVER
/// compacted — when a tagged window closes, tags 2/3 don't shift down to
/// fill the gap; a new tag simply takes the lowest free slot (so after tag 1
/// closes, the next tag added becomes 1 again).
pub fn free_tag_slot<F: Fn(u32) -> bool>(tags: &[Option<u32>; MAX_TAGS], alive: F) -> Option<usize> {
    tags.iter()
        .position(|t| match t {
            None => true,
            Some(id) => !alive(*id),
        })
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hotkey {
    /// Required modifier mask (KCG_EVENT_FLAG_* bits).
    pub mods: u64,
    /// Keycode (HIToolbox virtual keycode).
    pub keycode: u16,
}

pub struct Core {
    pub visible: bool,
    pub mode: Mode,
    pub selection: usize,
    pub hover: Option<usize>,
    pub items: Vec<Item>,
    pub layout: Option<layout::Layout>,
    /// MRU for the active mode; front = most recently activated window.
    pub mru: VecDeque<u32>,
    pub mru_space: VecDeque<u32>,
    pub mru_app: VecDeque<u32>,
    /// Globally active window id (synced from the frontmost window on show,
    /// updated on every activation).
    pub active: Option<u32>,
    /// The window we are switching FROM (the "previous" half of the quick
    /// switch toggle; also used as the first/selected item when the overlay
    /// opens).
    pub prev: Option<u32>,
    /// Quick-tap state: hotkey pressed, overlay not shown yet.
    pub quick_pending: bool,
    /// Show already dispatched (overlay is loading); used to keep repeated
    /// hotkey presses from re-arming the quick window while it loads.
    pub quick_show_dispatched: bool,
    pub quick_deadline: std::time::Instant,
    pub quick_mode: Mode,
    pub pending_nav: Vec<Dir>,
    pub cancelled: bool,
    /// Quick-tap judgment delay (ms), runtime-adjustable.
    pub quick_delay_ms: u64,
    /// Whether the hotkey modifier (⌘) is currently held. Written by the
    /// event-tap thread on every flags change; the quick-tap timer uses it so
    /// the overlay is only shown while ⌘ is still down.
    pub cmd_held: bool,
    /// Invalidates async results across release/re-press, even in same mode.
    pub interaction_gen: u64,
    /// Quick-entry tags (⌘⇧1/2/3). Index 0..2 = tag numbers 1..3; each slot
    /// holds the tagged window id or None when free. Never compacted: when a
    /// tagged window closes its slot stays empty (other tags don't shift),
    /// and a new tag takes the lowest free slot (see `free_tag_slot`).
    pub tags: [Option<u32>; MAX_TAGS],
    /// Visible windows to prewarm; cache retention is separately TTL/budgeted.
    pub tracked: Vec<u32>,
    /// Request immediate visibility resync. Missing/stale images and retry
    /// deadlines are checked every scheduler pass; recovery uses cache epoch.
    pub refresh_all: bool,
    pub wrap: bool,
    /// Thumbnail capture interval in milliseconds (runtime-adjustable).
    pub capture_interval_ms: u64,
}

impl Core {
    pub fn new(wrap: bool) -> Self {
        Core {
            visible: false,
            mode: Mode::Space,
            selection: 0,
            hover: None,
            items: Vec::new(),
            layout: None,
            mru: VecDeque::new(),
            mru_space: VecDeque::new(),
            mru_app: VecDeque::new(),
            active: None,
            prev: None,
            quick_pending: false,
            quick_show_dispatched: false,
            quick_deadline: std::time::Instant::now(),
            quick_mode: Mode::Space,
            pending_nav: Vec::new(),
            cancelled: false,
            quick_delay_ms: crate::config::DEFAULT_QUICK_DELAY_MS,
            tracked: Vec::new(),
            refresh_all: false,
            wrap,
            capture_interval_ms: crate::config::DEFAULT_CAPTURE_INTERVAL_SECS * 1000,
            cmd_held: false,
            interaction_gen: 0,
            tags: [None, None, None],
        }
    }

    /// Tag number (1..=MAX_TAGS) bound to `window_id`, if any.
    pub fn tag_of(&self, window_id: u32) -> Option<usize> {
        self.tags
            .iter()
            .position(|t| *t == Some(window_id))
            .map(|i| i + 1)
    }

    pub fn nav_next(&mut self) {
        if self.items.is_empty() {
            self.selection = 0;
            return;
        }
        self.selection = (self.selection + 1) % self.items.len();
    }

    pub fn nav_prev(&mut self) {
        if self.items.is_empty() {
            self.selection = 0;
            return;
        }
        self.selection = (self.selection + self.items.len() - 1) % self.items.len();
    }

    pub fn nav_dir(&mut self, dir: Dir) {
        if self.items.is_empty() {
            return;
        }
        if let Some(l) = &self.layout {
            self.selection = l.nav(self.selection, dir, self.wrap);
        } else {
            match dir {
                Dir::Next => self.nav_next(),
                Dir::Prev => self.nav_prev(),
                _ => {}
            }
        }
    }
}

/// Commands dispatched to the main thread.
pub enum MainCmd {
    /// Show the overlay for `mode`. The bool is `require_cmd_held`: when true
    /// (hotkey paths) a ⌘ release during the async collect aborts the show.
    Show(Mode, bool),
    /// A background window-collect finished; carry its result back to the main
    /// thread to finish showing the overlay (see `overlay::finish_show`).
    ShowReady(ShowData),
    Redraw,
    ActivateWindow(u32),
    ShowInteraction(Mode, u64),
    /// Reassert an exact multi-window AX target after app activation settles.
    /// The generation prevents a delayed retry from overriding a newer switch.
    Refocus(Item, u64, u64),
    /// Quick-tap: switch straight to the previous window without the overlay.
    QuickSwitch(Mode, Vec<Dir>),
    Hide,
    CancelInteraction(u64),
    ThumbUpdated(u32),
    /// Double-`p` on the selected window: add/remove its tag (quick entry).
    ToggleTag(u32),
    /// `⌘⇧1/2/3`: switch straight to the tagged window (arg = tag number).
    ActivateTag(usize),
    /// Transient hint text shown in the overlay (tag feedback / cue).
    TagHint(String),
    OpenPanel,
    PermDialog,
    Tick,
    Lifecycle(crate::lifecycle::Event),
    Quit,
}

/// Result of a background `windows::collect` for the overlay show path.
pub struct ShowData {
    pub show_gen: u64,
    pub interaction_gen: u64,
    pub mode: Mode,
    pub display_id: u32,
    pub items: Vec<Item>,
    pub front_window: Option<u32>,
    pub last_window_ids: Vec<u32>,
    /// Whether showing requires ⌘ to still be held (false for the `--show` dev
    /// aid). When true, a release during the async collect aborts the show.
    pub require_cmd_held: bool,
}

// ---------- main-thread command delivery ----------
//
// Background threads push `MainCmd` into a mutex queue. A CFRunLoopTimer
// installed on the main run loop drains it; `dispatch_main` re-arms that timer
// to fire immediately (and wakes the run loop) so commands are processed with
// ~0 latency instead of waiting for the next periodic fire. The 100ms interval
// is a 10Hz backstop; work is dispatched immediately during interaction.
// (A CFRunLoopSource was tried first, but on macOS 26 a version-0 source
// created via FFI spuriously fired at `CFRunLoopAddSource`; the timer is
// deterministic and costs ~nothing when the queue is empty.)

static CMD_QUEUE: std::sync::OnceLock<Mutex<Vec<MainCmd>>> = std::sync::OnceLock::new();
/// The main-thread drain timer, kept so `dispatch_main` can re-arm it to fire
/// immediately from background threads (see `dispatch_main`).
static CMD_TIMER: std::sync::OnceLock<ffi::ProcessPtr> = std::sync::OnceLock::new();

/// Must be called on the main thread before background threads start.
pub fn init_cmd_timer() {
    let ctx = ffi::CFRunLoopTimerContext {
        version: 0,
        info: std::ptr::null_mut(),
        retain: None,
        release: None,
        copy_description: None,
    };
    let timer = unsafe {
        ffi::CFRunLoopTimerCreate(
            std::ptr::null(),
            0.02, // fire soon after startup
            0.1,  // backstop interval: `dispatch_main` re-arms the timer to fire
                  // immediately on every push, so this only catches a missed
                  // wake; the 100ms backstop remains active even while idle.
            0,
            0,
            Some(process_cmds),
            &ctx,
        )
    };
    let _ = CMD_TIMER.set(ffi::ProcessPtr(timer));
    unsafe {
        ffi::CFRunLoopAddTimer(ffi::CFRunLoopGetMain(), timer, ffi::kCFRunLoopCommonModes);
    }
}

pub fn dispatch_main(cmd: MainCmd) {
    if matches!(&cmd, MainCmd::Show(_,_) | MainCmd::ShowInteraction(_,_) | MainCmd::ShowReady(_) | MainCmd::Lifecycle(_)) {
        if let Some(thread)=TICK_THREAD.get() { thread.unpark(); }
    }
    {
        let q = CMD_QUEUE.get_or_init(|| Mutex::new(Vec::new()));
        let mut q = q.lock().unwrap_or_else(|e| e.into_inner());
        // Coalesce only adjacent idempotent work; never reorder input/actions.
        if matches!((&cmd, q.last()), (MainCmd::Redraw, Some(MainCmd::Redraw))
            | (MainCmd::Tick, Some(MainCmd::Tick))) { return; }
        q.push(cmd);
    }
    // Re-arm the drain timer to fire NOW and wake the main run loop, so
    // hotkey/activate/redraw commands are processed with ~0 latency instead of
    // waiting for the next scheduled 100ms fire. Both CF functions are
    // thread-safe; the timer only wakes when a command is actually queued.
    if let Some(t) = CMD_TIMER.get() {
        unsafe {
            ffi::CFRunLoopTimerSetNextFireDate(
                t.get() as ffi::CFRunLoopTimerRef,
                ffi::CFAbsoluteTimeGetCurrent(),
            );
            ffi::CFRunLoopWakeUp(ffi::CFRunLoopGetMain());
        }
    }
}

unsafe extern "C" fn process_cmds(_timer: ffi::CFRunLoopTimerRef, _info: *mut std::ffi::c_void) {
    // FFI callbacks must not unwind: catch panics (e.g. msg_send selector
    // validation) so a bug never aborts the whole process.
    let r = std::panic::catch_unwind(|| {
        let cmds = {
            let q = CMD_QUEUE.get_or_init(|| Mutex::new(Vec::new()));
            let mut q = q.lock().unwrap();
            std::mem::take(&mut *q)
        };
        for cmd in cmds {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| crate::overlay::handle_cmd(cmd))).is_err() {
                crate::util::log("main-thread command failed; continuing remaining commands");
            }
        }
    });
    if let Err(e) = r {
        let msg = if let Some(s) = e.downcast_ref::<&str>() { (*s).to_string() } else if let Some(s) = e.downcast_ref::<String>() { s.clone() } else { "unknown panic".to_string() };
        crate::util::log(&format!("main-thread command panicked: {}", msg));
    }
}

// ---------- event tap ----------

struct TapCtx {
    shared: Arc<Mutex<Core>>,
    /// Owned by the tap thread for the process lifetime.
    port: ffi::CFMachPortRef,
    recovery_pending: bool,
    swallowed_switch_keys: [bool; 2],
    /// Currently held hotkey modifiers (alt|cmd|ctrl|shift).
    mods_down: u64,
    /// Timestamp of the last `p` keydown while the overlay was visible; a
    /// second `p` within `DOUBLE_P_MS` toggles a tag on the selected window.
    last_p_press: Option<std::time::Instant>,
}

/// Create and service the tap on its owning thread. The watchdog shares this
/// run loop; it never touches AppKit or adds a polling thread.
pub fn start_tap(shared: Arc<Mutex<Core>>) {
    std::thread::spawn(move || {
        let mut ctx = Box::new(TapCtx {
            shared,
            port: std::ptr::null(),
            mods_down: 0,
            last_p_press: None,
            recovery_pending: true,
            swallowed_switch_keys: [false; 2],
        });
        let mask = (1u64 << ffi::KCG_EVENT_KEY_DOWN)
            | (1u64 << ffi::KCG_EVENT_KEY_UP)
            | (1u64 << ffi::KCG_EVENT_FLAGS_CHANGED)
            | (1u64 << 1) | (1u64 << 3) | (1u64 << 25);
        let info = (&mut *ctx as *mut TapCtx).cast();
        let mut attempts = 0;
        let (port, source, timer) = loop {
            let port = unsafe {
                ffi::CGEventTapCreate(
                    ffi::KCG_HID_EVENT_TAP, ffi::KCG_HEAD_INSERT_EVENT_TAP,
                    ffi::KCG_EVENT_TAP_OPTION_DEFAULT, mask, tap_callback, info,
                )
            };
            let source = if port.is_null() { std::ptr::null() } else {
                unsafe { ffi::CFMachPortCreateRunLoopSource(std::ptr::null(), port, 0) }
            };
            let timer_ctx = ffi::CFRunLoopTimerContext {
                version: 0, info, retain: None, release: None, copy_description: None,
            };
            let timer = unsafe {
                ffi::CFRunLoopTimerCreate(
                    std::ptr::null(), ffi::CFAbsoluteTimeGetCurrent() + 0.5,
                    0.5, 0, 0, Some(tap_watchdog), &timer_ctx,
                )
            };
            if !port.is_null() && !source.is_null() && !timer.is_null() {
                break (port, source, timer);
            }
            unsafe {
                ffi::cf_release(timer);
                ffi::cf_release(source);
                ffi::cf_release(port);
            }
            if attempts % 15 == 0 {
                util::log("event tap setup failed; retrying (check Accessibility permission)");
            }
            attempts += 1;
            std::thread::sleep(std::time::Duration::from_secs(2));
        };
        ctx.port = port;
        unsafe {
            let rl = ffi::CFRunLoopGetCurrent();
            ffi::CFRunLoopAddSource(rl, source, ffi::kCFRunLoopCommonModes);
            ffi::CFRunLoopAddTimer(rl, timer, ffi::kCFRunLoopCommonModes);
            ffi::CGEventTapEnable(port, true);
        }
        ctx.reconcile_modifiers();
        util::log("HID event tap enabled; recovery watchdog active");
        loop {
            unsafe { ffi::CFRunLoopRun() };
            util::log("event tap run loop returned unexpectedly; restarting");
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    });
}

fn is_switch_key(keycode: u16) -> Option<usize> {
    match keycode {
        ffi::KVK_TAB => Some(0),
        ffi::KVK_ANSI_GRAVE => Some(1),
        _ => None,
    }
}

fn is_reserved_hotkey(keycode: u16, flags: u64) -> bool {
    let mods = flags & MOD_MASK;
    (keycode == ffi::KVK_TAB
        && (mods == ffi::KCG_EVENT_FLAG_COMMAND
            || mods == ffi::KCG_EVENT_FLAG_COMMAND | ffi::KCG_EVENT_FLAG_SHIFT))
        || (keycode == ffi::KVK_ANSI_GRAVE && mods == ffi::KCG_EVENT_FLAG_COMMAND)
}

/// Even if handling fails, an owned shortcut must not reach the system UI.
fn guard_tap(fallback: bool, f: impl FnOnce() -> bool) -> bool {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(swallow) => swallow || fallback,
        Err(_) => {
            util::log("event tap handler panicked; reserved shortcut remains intercepted");
            fallback
        }
    }
}

unsafe extern "C" fn tap_callback(
    _proxy: ffi::CGEventTapProxy,
    event_type: ffi::CGEventType,
    event: ffi::CGEventRef,
    refcon: *mut std::ffi::c_void,
) -> ffi::CGEventRef {
    if refcon.is_null() { return event; }
    // Out-of-band notifications may have no CGEvent. Handle them before any
    // CGEventGet* call, and re-enable before attempting to acquire Core.
    let mut fallback = false;
    let swallow = guard_tap(false, || {
        let ctx = &mut *(refcon as *mut TapCtx);
        if event_type == ffi::KCG_EVENT_TAP_DISABLED_BY_TIMEOUT
            || event_type == ffi::KCG_EVENT_TAP_DISABLED_BY_USER_INPUT
        {
            ctx.reenable(if event_type == ffi::KCG_EVENT_TAP_DISABLED_BY_TIMEOUT {
                "timeout"
            } else { "user-input notification" });
            return false;
        }
        if event.is_null() { return false; }
        if matches!(event_type, 1 | 3 | 25) {
            INPUT_GEN.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        if event_type == ffi::KCG_EVENT_KEY_DOWN { INPUT_GEN.fetch_add(1, Ordering::Relaxed); }
        let keycode = ffi::CGEventGetIntegerValueField(event, ffi::KCG_KEYBOARD_EVENT_KEYCODE) as u16;
        let flags = ffi::CGEventGetFlags(event);
        if event_type == ffi::KCG_EVENT_KEY_DOWN && is_reserved_hotkey(keycode, flags) {
            fallback = true;
            if let Some(i) = is_switch_key(keycode) { ctx.swallowed_switch_keys[i] = true; }
        }
        if event_type == ffi::KCG_EVENT_KEY_UP {
            if let Some(i) = is_switch_key(keycode) {
                return std::mem::take(&mut ctx.swallowed_switch_keys[i]);
            }
        }
        let started = std::time::Instant::now();
        let mut completed = false;
        let result = guard_tap(fallback, || {
            let result = ctx.handle(event_type, keycode, flags);
            completed = true;
            result
        });
        if !completed { ctx.recovery_pending = true; }
        let elapsed = started.elapsed();
        if elapsed >= std::time::Duration::from_millis(20) {
            util::log(&format!("slow event tap callback: {}ms", elapsed.as_millis()));
        }
        result
    });
    if swallow || fallback { std::ptr::null_mut() } else { event }
}

unsafe extern "C" fn tap_watchdog(_timer: ffi::CFRunLoopTimerRef, info: *mut std::ffi::c_void) {
    guard_tap(false, || {
        if info.is_null() { return false; }
        let ctx = &mut *(info as *mut TapCtx);
        if !ffi::CGEventTapIsEnabled(ctx.port) {
            ctx.reenable("watchdog detected disabled tap");
        } else if ctx.recovery_pending {
            ctx.reconcile_modifiers();
        }
        false
    });
}

const MOD_MASK: u64 = ffi::KCG_EVENT_FLAG_ALTERNATE
    | ffi::KCG_EVENT_FLAG_COMMAND
    | ffi::KCG_EVENT_FLAG_CONTROL
    | ffi::KCG_EVENT_FLAG_SHIFT;

impl TapCtx {
    fn reenable(&mut self, reason: &str) {
        unsafe { ffi::CGEventTapEnable(self.port, true) };
        self.recovery_pending = true;
        self.last_p_press = None;
        util::log(&format!("event tap recovery: {reason}; enabled={}", unsafe {
            ffi::CGEventTapIsEnabled(self.port)
        }));
        self.reconcile_modifiers();
    }

    fn reconcile_modifiers(&mut self) {
        // Do not stall recovery behind a busy Core. The watchdog retries.
        let shared = self.shared.clone();
        let mut core = match shared.try_lock() {
            Ok(core) => core,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return,
        };
        let flags = unsafe { ffi::CGEventSourceFlagsState(ffi::KCG_EVENT_SOURCE_STATE_HID_SYSTEM) };
        let mut cmds = Vec::new();
        self.sync_modifiers(&mut core, flags, &mut cmds);
        self.recovery_pending = false;
        drop(core);
        for cmd in cmds { dispatch_main(cmd); }
    }

    fn sync_modifiers(&mut self, core: &mut Core, flags: u64, cmds: &mut Vec<MainCmd>) {
        let had_cmd = self.mods_down & ffi::KCG_EVENT_FLAG_COMMAND != 0 || core.cmd_held;
        self.mods_down = flags & MOD_MASK;
        core.cmd_held = self.mods_down & ffi::KCG_EVENT_FLAG_COMMAND != 0;
        if !core.cmd_held && (had_cmd || core.quick_pending || core.quick_show_dispatched) {
            core.interaction_gen = core.interaction_gen.wrapping_add(1);
            let quick = core.quick_pending;
            core.quick_pending = false;
            core.quick_show_dispatched = false;
            if core.cancelled {
                cmds.push(MainCmd::CancelInteraction(core.interaction_gen));
            } else if quick {
                cmds.push(MainCmd::QuickSwitch(core.quick_mode, std::mem::take(&mut core.pending_nav)));
            } else if core.visible {
                if let Some(it) = core.items.get(core.selection) { cmds.push(MainCmd::ActivateWindow(it.id)); } else { cmds.push(MainCmd::CancelInteraction(core.interaction_gen)); }
            }
        }
    }

    fn handle(&mut self, event_type: u32, keycode: u16, flags: u64) -> bool {
        if !matches!(event_type, ffi::KCG_EVENT_FLAGS_CHANGED | ffi::KCG_EVENT_KEY_DOWN) {
            return false;
        }
        let shared = self.shared.clone();
        let mut core = shared.lock().unwrap_or_else(|e| e.into_inner());
        let mut cmds = Vec::new();
        let swallow = match event_type {
            ffi::KCG_EVENT_FLAGS_CHANGED => {
                self.sync_modifiers(&mut core, flags, &mut cmds);
                false
            }
            ffi::KCG_EVENT_KEY_DOWN => {
                // Repair a missed Command-down after startup/tap recovery.
                if flags & ffi::KCG_EVENT_FLAG_COMMAND != 0 {
                    self.sync_modifiers(&mut core, flags, &mut cmds);
                }
                self.on_key_down(&mut core, keycode, flags, &mut cmds)
            }
            _ => false,
        };
        drop(core);
        QUICK_WAKE.notify_one();
        // CF timer wakeups and the command-queue lock are outside Core.
        for cmd in cmds { dispatch_main(cmd); }
        swallow
    }

    fn on_key_down(&mut self, core: &mut Core, keycode: u16, flags: u64, cmds: &mut Vec<MainCmd>) -> bool {
        let mods = flags & MOD_MASK;
        let h1 = HOTKEY_SPACE;
        let h2 = HOTKEY_APP;

        // A pending interaction owns cancellation/navigation before its first frame.
        if keycode == ffi::KVK_ESCAPE && (core.visible || core.quick_pending || core.quick_show_dispatched) {
            core.quick_pending = false;
            core.quick_show_dispatched = false;
            core.pending_nav.clear();
            core.cancelled = true;
            core.interaction_gen = core.interaction_gen.wrapping_add(1);
            cmds.push(MainCmd::CancelInteraction(core.interaction_gen));
            return true;
        }
        if (mods == h1.mods || mods == h1.mods | ffi::KCG_EVENT_FLAG_SHIFT) && keycode == h1.keycode {
            let dir = if mods & ffi::KCG_EVENT_FLAG_SHIFT != 0 { Dir::Prev } else { Dir::Next };
            if core.visible && core.mode == Mode::Space {
                core.nav_dir(dir);
                cmds.push(MainCmd::Redraw);
            } else { arm_quick(core, Mode::Space, dir); }
            return true;
        }
        if mods == h2.mods && keycode == h2.keycode {
            if core.visible && core.mode == Mode::App {
                core.nav_next();
                cmds.push(MainCmd::Redraw);
            } else { arm_quick(core, Mode::App, Dir::Next); }
            return true;
        }
        if core.quick_pending && !core.visible {
            if keycode == ffi::KVK_RETURN {
                core.quick_pending=false; core.quick_show_dispatched=false; core.cancelled=true;
                core.interaction_gen=core.interaction_gen.wrapping_add(1);
                cmds.push(MainCmd::QuickSwitch(core.quick_mode,std::mem::take(&mut core.pending_nav)));
                return true;
            }
            let dir = match keycode {
                ffi::KVK_ANSI_H | ffi::KVK_LEFT_ARROW => Some(Dir::Left),
                ffi::KVK_ANSI_L | ffi::KVK_RIGHT_ARROW => Some(Dir::Right),
                ffi::KVK_ANSI_K | ffi::KVK_UP_ARROW => Some(Dir::Up),
                ffi::KVK_ANSI_J | ffi::KVK_DOWN_ARROW => Some(Dir::Down),
                _ => None,
            };
            if let Some(dir) = dir { push_pending(core, dir); return true; }
        }

        // Tag quick-switch hotkeys ⌘⇧1/2/3: jump straight to a tagged window
        // from anywhere (overlay open or not). CGEvent flags don't distinguish
        // left/right Shift, so either shift key works.
        if mods == (ffi::KCG_EVENT_FLAG_COMMAND | ffi::KCG_EVENT_FLAG_SHIFT)
            && matches!(keycode, ffi::KVK_ANSI_1 | ffi::KVK_ANSI_2 | ffi::KVK_ANSI_3)
        {
            let n = match keycode {
                ffi::KVK_ANSI_1 => 1,
                ffi::KVK_ANSI_2 => 2,
                _ => 3,
            };
            // A tag hotkey is an explicit switch request: cancel any pending
            // quick-tap judgment (armed by a prior ⌘Tab/⌘` press) so neither
            // the overlay nor a follow-up QuickSwitch fires on ⌘ release.
            core.quick_pending = false;
            core.quick_show_dispatched = false;
            core.pending_nav.clear();
            core.interaction_gen = core.interaction_gen.wrapping_add(1);
            cmds.push(MainCmd::ActivateTag(n));
            return true;
        }

        if core.visible {
            if mods & (ffi::KCG_EVENT_FLAG_CONTROL | ffi::KCG_EVENT_FLAG_ALTERNATE)
                == (ffi::KCG_EVENT_FLAG_CONTROL | ffi::KCG_EVENT_FLAG_ALTERNATE) { return false; }
            let mut changed = false;
            match keycode {
                ffi::KVK_TAB => {
                    if mods & ffi::KCG_EVENT_FLAG_SHIFT != 0 {
                        core.nav_prev();
                    } else {
                        core.nav_next();
                    }
                    changed = true;
                }
                ffi::KVK_ESCAPE => {
                    cmds.push(MainCmd::CancelInteraction(core.interaction_gen));
                    return true;
                }
                ffi::KVK_RETURN => {
                    core.cancelled = true;
                    if let Some(it) = core.items.get(core.selection) { cmds.push(MainCmd::ActivateWindow(it.id)); }
                    return true;
                }
                ffi::KVK_ANSI_H | ffi::KVK_LEFT_ARROW => {
                    core.nav_dir(Dir::Left);
                    changed = true;
                }
                ffi::KVK_ANSI_L | ffi::KVK_RIGHT_ARROW => {
                    core.nav_dir(Dir::Right);
                    changed = true;
                }
                ffi::KVK_ANSI_K | ffi::KVK_UP_ARROW => {
                    core.nav_dir(Dir::Up);
                    changed = true;
                }
                ffi::KVK_ANSI_J | ffi::KVK_DOWN_ARROW => {
                    core.nav_dir(Dir::Down);
                    changed = true;
                }
                // Double-`p` toggles a quick-entry tag on the selected window.
                // First press only arms + shows a hint; the second press
                // (within DOUBLE_P_MS) dispatches the toggle. Both presses are
                // swallowed like every other key while the overlay is up.
                ffi::KVK_ANSI_P => {
                    let now = std::time::Instant::now();
                    let is_double = self
                        .last_p_press
                        .is_some_and(|t| now.duration_since(t) <= std::time::Duration::from_millis(DOUBLE_P_MS));
                    if is_double {
                        self.last_p_press = None;
                        if let Some(it) = core.items.get(core.selection) {
                            cmds.push(MainCmd::ToggleTag(it.id));
                        }
                    } else {
                        self.last_p_press = Some(now);
                        cmds.push(MainCmd::TagHint(
                            format!("再按一次 P 添加/移除标签（⌘⇧1-{} 快速切换）", MAX_TAGS),
                        ));
                    }
                }
                _ => {}
            }
            if changed {
                cmds.push(MainCmd::Redraw);
            }
            // Swallow every key while the overlay is up so it never reaches
            // the application underneath.
            return true;
        }

        false
    }
}

/// Arm the quick-tap judgment window: the overlay is NOT shown immediately;
/// a timer thread shows it after `quick_delay_ms` if the hotkey modifier is
/// still held, and a fast release instead triggers `QuickSwitch`.
fn push_pending(core: &mut Core, dir: Dir) {
    // Bound key-repeat memory while an application/window server is stalled.
    if core.pending_nav.len() < 256 { core.pending_nav.push(dir); }
}

fn arm_quick(core: &mut Core, mode: Mode, dir: Dir) {
    if core.quick_pending && core.quick_mode == mode {
        push_pending(core, dir);
        return;
    }
    core.cancelled = false;
    core.quick_pending = true;
    core.quick_show_dispatched = false;
    core.pending_nav.clear();
    // Forward opening selects prev (index zero); reverse opens one before it.
    if dir == Dir::Prev { push_pending(core, dir); }
    core.interaction_gen = core.interaction_gen.wrapping_add(1);
    core.quick_mode = mode;
    core.quick_deadline = std::time::Instant::now() + std::time::Duration::from_millis(core.quick_delay_ms);
}

/// Sleep until a hotkey arms a deadline. The event tap notifies after releasing Core.
pub fn start_quick_timer(shared: Arc<Mutex<Core>>) {
    std::thread::spawn(move || {
        let mut core = shared.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if !core.quick_pending || core.quick_show_dispatched || !core.cmd_held {
                core = QUICK_WAKE.wait(core).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            let remaining = core.quick_deadline.saturating_duration_since(std::time::Instant::now());
            if !remaining.is_zero() {
                core = QUICK_WAKE.wait_timeout(core, remaining).unwrap_or_else(|e| e.into_inner()).0;
                continue;
            }
            core.quick_show_dispatched = true;
            let (mode, generation) = (core.quick_mode, core.interaction_gen);
            drop(core);
            dispatch_main(MainCmd::ShowInteraction(mode, generation));
            core = shared.lock().unwrap_or_else(|e| e.into_inner());
        }
    });
}

// ---------- periodic tick ----------

pub fn start_tick(shared: Arc<Mutex<Core>>) {
    std::thread::spawn(move || {
        let _=TICK_THREAD.set(std::thread::current());
        loop {
        let busy = { let c = shared.lock().unwrap_or_else(|e| e.into_inner()); c.visible || c.quick_pending };
        std::thread::park_timeout(std::time::Duration::from_millis(if busy { 100 } else { 500 }));
        util::flush_logs();
        dispatch_main(MainCmd::Tick);
        }
    });
}

#[cfg(test)]
mod tag_tests {
    use super::*;

    #[test]
    fn tags_fill_in_order() {
        // First three adds take slots 1, 2, 3; the 4th is refused.
        // (`alive` returns true when the tagged window is still alive.)
        let mut tags = [None, None, None];
        assert_eq!(free_tag_slot(&tags, |_| true), Some(0));
        tags[0] = Some(1);
        assert_eq!(free_tag_slot(&tags, |_| true), Some(1));
        tags[1] = Some(2);
        assert_eq!(free_tag_slot(&tags, |_| true), Some(2));
        tags[2] = Some(3);
        assert_eq!(free_tag_slot(&tags, |_| true), None);
    }

    #[test]
    fn closed_window_frees_lowest_slot_without_compaction() {
        // Tag 1's window (id 1) closed: slot 0 becomes free even though
        // slots 1 and 2 still hold live windows — tags 2/3 do NOT shift.
        let tags = [Some(1), Some(2), Some(3)];
        assert_eq!(free_tag_slot(&tags, |id| id != 1), Some(0));
        // Tag 2's window closed instead: lowest free slot is 1.
        let tags = [Some(1), Some(2), Some(3)];
        assert_eq!(free_tag_slot(&tags, |id| id != 2), Some(1));
    }

    #[test]
    fn all_slots_live_means_full() {
        let tags = [Some(1), Some(2), Some(3)];
        assert_eq!(free_tag_slot(&tags, |_| true), None);
    }

    #[test]
    fn tag_of_returns_one_based_number() {
        let mut core = Core::new(true);
        assert_eq!(core.tag_of(7), None);
        core.tags[0] = Some(7);
        core.tags[2] = Some(9);
        assert_eq!(core.tag_of(7), Some(1));
        assert_eq!(core.tag_of(9), Some(3));
        assert_eq!(core.tag_of(42), None);
    }
}

#[cfg(test)]
mod tap_tests {
    use super::*;

    fn context() -> TapCtx {
        TapCtx {
            shared: Arc::new(Mutex::new(Core::new(true))),
            port: std::ptr::null(), mods_down: 0, last_p_press: None,
            recovery_pending: false, swallowed_switch_keys: [false; 2],
        }
    }

    #[test]
    fn loading_preserves_navigation_and_escape_cancels_release() {
        let mut ctx=context(); let mut c=Core::new(true); let mut cmds=Vec::new();
        c.cmd_held=true;
        ctx.on_key_down(&mut c,ffi::KVK_TAB,ffi::KCG_EVENT_FLAG_COMMAND,&mut cmds);
        let deadline=c.quick_deadline;
        c.quick_show_dispatched=true;
        ctx.on_key_down(&mut c,ffi::KVK_TAB,ffi::KCG_EVENT_FLAG_COMMAND,&mut cmds);
        ctx.on_key_down(&mut c,ffi::KVK_LEFT_ARROW,ffi::KCG_EVENT_FLAG_COMMAND,&mut cmds);
        assert_eq!(c.pending_nav,vec![Dir::Next,Dir::Left]);
        assert_eq!(c.quick_deadline,deadline);
        assert!(ctx.on_key_down(&mut c,ffi::KVK_ESCAPE,ffi::KCG_EVENT_FLAG_COMMAND,&mut cmds));
        ctx.sync_modifiers(&mut c,0,&mut cmds);
        assert!(!c.quick_pending && c.pending_nav.is_empty());
        assert!(cmds.iter().all(|c|matches!(c,MainCmd::CancelInteraction(_))));
    }

    #[test]
    fn reverse_open_and_quick_release_keep_direction() {
        let mut ctx=context(); let mut c=Core::new(true); let mut cmds=Vec::new();
        c.cmd_held=true;
        ctx.on_key_down(&mut c,ffi::KVK_TAB,ffi::KCG_EVENT_FLAG_COMMAND|ffi::KCG_EVENT_FLAG_SHIFT,&mut cmds);
        ctx.sync_modifiers(&mut c,0,&mut cmds);
        assert!(matches!(&cmds[0],MainCmd::QuickSwitch(Mode::Space,nav) if nav==&vec![Dir::Prev]));
    }

    #[test]
    fn escape_then_release_before_main_drain_never_activates() {
        let mut ctx=context(); let mut c=Core::new(true); let mut cmds=Vec::new();
        c.visible=true; c.cmd_held=true;
        ctx.on_key_down(&mut c,ffi::KVK_ESCAPE,ffi::KCG_EVENT_FLAG_COMMAND,&mut cmds);
        ctx.sync_modifiers(&mut c,0,&mut cmds);
        assert!(cmds.iter().all(|cmd|matches!(cmd,MainCmd::CancelInteraction(_))));
    }

    #[test]
    fn missed_command_down_is_repaired_and_repeat_does_not_rearm() {
        let mut ctx = context();
        assert!(ctx.handle(ffi::KCG_EVENT_KEY_DOWN, ffi::KVK_TAB, ffi::KCG_EVENT_FLAG_COMMAND));
        let deadline = {
            let core = ctx.shared.lock().unwrap();
            assert!(core.cmd_held && core.quick_pending);
            assert_eq!(core.quick_mode, Mode::Space);
            core.quick_deadline
        };
        assert!(ctx.handle(ffi::KCG_EVENT_KEY_DOWN, ffi::KVK_TAB, ffi::KCG_EVENT_FLAG_COMMAND));
        assert_eq!(ctx.shared.lock().unwrap().quick_deadline, deadline);
    }

    #[test]
    fn recovery_after_missed_release_quick_switches_once() {
        let mut ctx = context();
        let mut core = Core::new(true);
        core.cmd_held = true;
        core.quick_pending = true;
        core.quick_show_dispatched = true;
        core.quick_mode = Mode::App;
        let mut cmds = Vec::new();
        ctx.sync_modifiers(&mut core, 0, &mut cmds);
        assert!(matches!(cmds.as_slice(), [MainCmd::QuickSwitch(Mode::App, _)]));
        assert!(!core.cmd_held && !core.quick_pending && !core.quick_show_dispatched);
        cmds.clear();
        ctx.sync_modifiers(&mut core, 0, &mut cmds);
        assert!(cmds.is_empty());
    }

    #[test]
    fn recovery_keeps_held_overlay_and_activates_selection_on_release_once() {
        let mut ctx = context();
        let mut core = Core::new(true);
        core.visible = true;
        core.selection = 2;
        core.items = (0..3).map(|id| Item {id,pid:1,owner:String::new(),title:String::new(),aspect:1.0,x:0.0,y:0.0,w:100.0,h:100.0,n_same_pid:1}).collect();
        let mut cmds = Vec::new();
        ctx.sync_modifiers(&mut core, ffi::KCG_EVENT_FLAG_COMMAND, &mut cmds);
        assert!(core.cmd_held && core.visible && cmds.is_empty());
        ctx.sync_modifiers(&mut core, 0, &mut cmds);
        assert!(matches!(cmds.as_slice(), [MainCmd::ActivateWindow(2)]));
        // Main-thread activation might not have run yet. Do not enqueue twice.
        cmds.clear();
        ctx.sync_modifiers(&mut core, 0, &mut cmds);
        assert!(cmds.is_empty());
    }

    #[test]
    fn recovery_does_not_wait_for_core_lock() {
        let mut ctx = context();
        ctx.recovery_pending = true;
        let shared = ctx.shared.clone();
        let _busy = shared.lock().unwrap();
        ctx.reconcile_modifiers(); // would deadlock if recovery used lock()
        assert!(ctx.recovery_pending);
    }

    #[test]
    fn callback_panic_preserves_only_reserved_shortcuts() {
        for key in [ffi::KVK_TAB, ffi::KVK_ANSI_GRAVE] {
            let reserved = is_reserved_hotkey(key, ffi::KCG_EVENT_FLAG_COMMAND);
            assert!(guard_tap(reserved, || panic!("simulated handler failure")));
        }
        assert!(is_reserved_hotkey(ffi::KVK_TAB, ffi::KCG_EVENT_FLAG_COMMAND | ffi::KCG_EVENT_FLAG_SHIFT));
        assert!(!guard_tap(is_reserved_hotkey(ffi::KVK_ANSI_A, ffi::KCG_EVENT_FLAG_COMMAND), || panic!("ordinary key")));
        assert!(!is_reserved_hotkey(ffi::KVK_TAB, ffi::KCG_EVENT_FLAG_COMMAND | ffi::KCG_EVENT_FLAG_ALTERNATE));
    }

    #[test]
    fn callback_swallows_owned_keyup_even_after_command_release() {
        let mut ctx = context();
        ctx.swallowed_switch_keys[0] = true;
        let event = unsafe { ffi::CGEventCreateKeyboardEvent(std::ptr::null(), ffi::KVK_TAB, false) };
        assert!(!event.is_null());
        unsafe {
            ffi::CGEventSetFlags(event, 0);
            let info = (&mut ctx as *mut TapCtx).cast();
            assert!(tap_callback(std::ptr::null(), ffi::KCG_EVENT_KEY_UP, event, info).is_null());
            assert_eq!(tap_callback(std::ptr::null(), ffi::KCG_EVENT_KEY_UP, event, info), event);
            ffi::cf_release(event);
        }
    }

    #[test]
    #[ignore = "requires macOS event-listening permission; creates a temporary listen-only tap"]
    fn live_disabled_notifications_reenable_tap_with_null_event() {
        let mut ctx = context();
        let info = (&mut ctx as *mut TapCtx).cast();
        unsafe {
            // Listen-only: this test cannot swallow the user's actual keys.
            let port = ffi::CGEventTapCreate(
                ffi::KCG_HID_EVENT_TAP, ffi::KCG_HEAD_INSERT_EVENT_TAP, 1,
                1u64 << ffi::KCG_EVENT_KEY_DOWN, tap_callback, info,
            );
            assert!(!port.is_null(), "event-listening permission required");
            ctx.port = port;
            for kind in [ffi::KCG_EVENT_TAP_DISABLED_BY_TIMEOUT, ffi::KCG_EVENT_TAP_DISABLED_BY_USER_INPUT] {
                ffi::CGEventTapEnable(port, false);
                assert!(!ffi::CGEventTapIsEnabled(port));
                tap_callback(std::ptr::null(), kind, std::ptr::null_mut(), info);
                assert!(ffi::CGEventTapIsEnabled(port));
            }
            ffi::CGEventTapEnable(port, false);
            tap_watchdog(std::ptr::null(), info);
            assert!(ffi::CGEventTapIsEnabled(port));
            ffi::CFMachPortInvalidate(port);
            ffi::cf_release(port);
        }
    }
}
