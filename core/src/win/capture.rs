//! Keyboard and mouse capture on Windows, on a thread of its own:
//!
//! - A low-level keyboard hook sees and swallows every key, including
//!   Alt+Tab, the Windows key and Alt+F4 (not Ctrl+Alt+Del or Win+L, which
//!   Windows keeps). Keys are identified by scan code, so the layout doesn't
//!   matter.
//! - A low-level mouse hook swallows the mouse so nothing on the PC reacts;
//!   the pointer stays put, hidden over a 1-pixel window of ours.
//! - Movement comes from Raw Input (the mouse's own counts) in raw mode, or
//!   from the hook (Windows-accelerated) otherwise.
//!
//! Capture ends on the release chord, when our window loses the foreground,
//! or when `stop` is called.
//!
//! The user must always get the mouse back, so nothing here may depend on
//! everything else being healthy:
//!
//! - The hooks only queue what they see; a second thread hands it to the
//!   session. Windows silently drops a hook that takes too long (about
//!   300 ms), and then neither the mouse nor the release chord gets through.
//! - The hooks are put back every second, in case Windows dropped them.
//! - Each thread watches the other. If one stops making progress, the mouse
//!   and keyboard are given back, and the log says where it was.
//! - `stop` waits only so long: the app's UI thread calls it.

use std::cell::RefCell;
use std::mem::size_of;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, Once, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONEAREST};
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_HIGHEST, THREAD_PRIORITY_TIME_CRITICAL,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_NUMLOCK, VK_PAUSE, VK_RBUTTON};
use windows_sys::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, MOUSE_VIRTUAL_DESKTOP,
    RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RIDEV_INPUTSINK, RIDEV_REMOVE, RID_INPUT, RIM_TYPEMOUSE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::input::{KeyResult, MouseButton};
use crate::keymap::scancode_to_hid;
use crate::session::MisterSession;

/// Where to capture.
#[derive(Debug, Clone, Copy)]
pub struct CaptureTarget {
    /// The app's top-level window; capture ends when it isn't in front.
    pub window: isize,
    /// The video area in screen pixels; the hidden pointer sits at its centre.
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    /// Raw Input movement instead of Windows-accelerated movement.
    pub raw_mouse: bool,
}

/// How long either thread may go without progress before capture is ended.
const STALLED: Duration = Duration::from_secs(2);
/// How long `stop` waits for the capture thread to let go by itself.
const STOP_WAIT: Duration = Duration::from_millis(500);
/// How often the hooks are put back.
const REHOOK: Duration = Duration::from_secs(1);

/// What the capture thread is doing, for the log if it gets stuck.
const DOING: [&str; 6] = ["waiting for input", "keyboard hook", "mouse hook", "raw input", "timer", "letting go"];
const WAITING: u8 = 0;
const KEYBOARD: u8 = 1;
const MOUSE: u8 = 2;
const RAW_INPUT: u8 = 3;
const TIMER: u8 = 4;
const LETTING_GO: u8 = 5;

/// Milliseconds since the first call.
fn now_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// One capture, as every thread involved sees it.
struct Shared {
    thread_id: AtomicU32,
    keyboard: AtomicIsize,
    mouse: AtomicIsize,
    /// When the capture thread last did something, and what.
    alive_ms: AtomicU64,
    doing: AtomicU8,
    /// Inputs queued by the hooks and handed to the session.
    queued: AtomicU64,
    handled: AtomicU64,
    /// The longest an input waited before the session had taken it.
    slowest_us: AtomicU64,
    /// Over, by itself or by force: nothing may hook or clip any more.
    ended: AtomicBool,
    on_end: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    finished: Mutex<bool>,
    finished_changed: Condvar,
}

impl Shared {
    fn new(on_end: Box<dyn FnOnce() + Send>) -> Arc<Self> {
        Arc::new(Self {
            thread_id: AtomicU32::new(0),
            keyboard: AtomicIsize::new(0),
            mouse: AtomicIsize::new(0),
            alive_ms: AtomicU64::new(now_ms()),
            doing: AtomicU8::new(WAITING),
            queued: AtomicU64::new(0),
            handled: AtomicU64::new(0),
            slowest_us: AtomicU64::new(0),
            ended: AtomicBool::new(false),
            on_end: Mutex::new(Some(on_end)),
            finished: Mutex::new(false),
            finished_changed: Condvar::new(),
        })
    }

    fn progress(&self, doing: u8) {
        self.doing.store(doing, Ordering::Relaxed);
        self.alive_ms.store(now_ms(), Ordering::Relaxed);
    }

    fn doing(&self) -> &'static str {
        DOING[self.doing.load(Ordering::Relaxed) as usize]
    }

    fn stalled(&self) -> bool {
        now_ms().saturating_sub(self.alive_ms.load(Ordering::Relaxed)) > STALLED.as_millis() as u64
    }

    fn ended(&self) -> bool {
        self.ended.load(Ordering::SeqCst)
    }

    /// Ask the capture thread to end.
    fn quit(&self) {
        // SAFETY: harmless if the thread has exited.
        unsafe { PostThreadMessageW(self.thread_id.load(Ordering::Relaxed), WM_QUIT, 0, 0) };
    }

    /// Give the keyboard and mouse back, from any thread. False if that was
    /// done before.
    fn let_go(&self) -> bool {
        if self.ended.swap(true, Ordering::SeqCst) {
            return false;
        }
        unhook(self.keyboard.swap(0, Ordering::SeqCst));
        unhook(self.mouse.swap(0, Ordering::SeqCst));
        // SAFETY: null lifts the clip.
        unsafe { ClipCursor(std::ptr::null()) };
        true
    }

    /// Tell whoever started the capture that it's over (once).
    fn finish(&self) {
        let on_end = self.on_end.lock().unwrap().take();
        if let Some(f) = on_end {
            f();
        }
        *self.finished.lock().unwrap() = true;
        self.finished_changed.notify_all();
    }

    fn force_end(&self, why: &str) {
        if self.let_go() {
            crate::log(&format!("capture: released by force: {why}"));
            self.finish();
        }
        self.quit();
    }
}

fn unhook(hook: isize) {
    if hook != 0 {
        // SAFETY: a hook this module installed; fails harmlessly if Windows
        // has dropped it.
        unsafe { UnhookWindowsHookEx(hook as HHOOK) };
    }
}

pub struct WinCapture {
    shared: Arc<Shared>,
}

impl WinCapture {
    /// Start capturing into `session`. `on_end` runs once, on whichever
    /// thread ended it, after the keyboard and mouse are released; not if
    /// this returns an error.
    pub fn start(
        target: CaptureTarget,
        session: Arc<MisterSession>,
        on_end: Box<dyn FnOnce() + Send>,
    ) -> Result<Self, String> {
        let shared = Shared::new(on_end);
        let (tx, rx) = mpsc::channel();
        let forward_shared = shared.clone();
        thread::Builder::new()
            .name("win-capture-input".into())
            .spawn(move || forward(rx, session, forward_shared))
            .map_err(|e| e.to_string())?;
        let (ready_tx, ready_rx) = mpsc::channel();
        let run_shared = shared.clone();
        thread::Builder::new()
            .name("win-capture".into())
            .spawn(move || run(target, run_shared, tx, ready_tx))
            .map_err(|e| e.to_string())?;
        match ready_rx.recv_timeout(STALLED) {
            Ok(Ok(())) => Ok(Self { shared }),
            Ok(Err(e)) => Err(e),
            Err(_) => {
                shared.on_end.lock().unwrap().take();
                shared.force_end("it didn't start");
                Err("capture didn't start".into())
            }
        }
    }

    /// End capture. Everything is released when this returns, by force if
    /// the capture thread doesn't do it in time.
    pub fn stop(self) {
        self.shutdown();
    }

    pub fn is_running(&self) -> bool {
        !self.shared.ended()
    }

    fn shutdown(&self) {
        if self.shared.ended() {
            return;
        }
        self.shared.quit();
        let finished = self.shared.finished.lock().unwrap();
        let (finished, _) = self.shared.finished_changed.wait_timeout_while(finished, STOP_WAIT, |f| !*f).unwrap();
        let done = *finished;
        drop(finished);
        if !done {
            self.shared.force_end(&format!("asked to stop, still busy ({})", self.shared.doing()));
        }
    }
}

impl Drop for WinCapture {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// What the hooks saw.
#[derive(Debug, Clone, Copy)]
enum Input {
    Key(u16, bool),
    Button(MouseButton, bool),
    Move(f64, f64),
}

/// How movement went during one capture, for the log.
#[derive(Default)]
struct MoveStats {
    moves: u64,
    /// Largest single move, in pixels either way.
    largest: i32,
    /// Moves seen while the pointer wasn't at the centre, and the furthest.
    off_center: u64,
    furthest: i32,
}

impl MoveStats {
    fn add(&mut self, moved: (i32, i32), off: (i32, i32)) {
        self.moves += 1;
        self.largest = self.largest.max(moved.0.abs()).max(moved.1.abs());
        if off != (0, 0) {
            self.off_center += 1;
            self.furthest = self.furthest.max(off.0.abs()).max(off.1.abs());
        }
    }
}

/// Hands the hooks' input to the session, and watches the capture thread.
fn forward(rx: Receiver<(Instant, Input)>, session: Arc<MisterSession>, shared: Arc<Shared>) {
    // SAFETY: this thread's own priority. On a PC busy compiling, input
    // still has to get through.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
    loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok((seen, input)) => {
                match input {
                    Input::Key(usage, down) => {
                        if session.key_event(usage, down) == KeyResult::ExitCapture {
                            shared.quit();
                        }
                    }
                    Input::Button(button, down) => session.mouse_button(button, down),
                    Input::Move(dx, dy) => session.mouse_move(dx, dy),
                }
                shared.slowest_us.fetch_max(seen.elapsed().as_micros() as u64, Ordering::Relaxed);
                shared.handled.fetch_add(1, Ordering::Relaxed);
            }
            Err(RecvTimeoutError::Timeout) => {}
            // The capture thread is done, and all its input delivered.
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if shared.ended() {
            break;
        }
        if shared.stalled() {
            shared.force_end(&format!("the capture thread is stuck ({})", shared.doing()));
            break;
        }
    }
    // Last, so no key press still queued stays held on the MiSTer.
    session.release_all();
}

/// State the hook and window procedures reach (they run on this thread).
struct Ctx {
    shared: Arc<Shared>,
    tx: Sender<(Instant, Input)>,
    stats: MoveStats,
    target: CaptureTarget,
    module: HINSTANCE,
    hooked: Instant,
    /// How much the session had taken when it last made progress.
    handled: (u64, Instant),
    /// Keys and buttons (virtual keys) already down when capture started.
    /// Windows saw them go down, so it must see them come up, or it thinks
    /// they're held: the click or Ctrl+Shift+K that started the capture.
    held_before: HeldBefore,
    center: POINT,
    /// Display scaling where the pointer sits (2.0 at 200%). Accelerated
    /// movement is divided by it, so it's in points like on macOS and the
    /// guest pointer moves as far as the Windows one would.
    pixels_per_point: f64,
    /// A Left Ctrl press held back to see if it's AltGr's fake Ctrl
    /// (same timestamp as the Right Alt that follows): (time, scan).
    pending_ctrl: Option<u32>,
    /// Last absolute raw position (tablets, remote desktop).
    last_absolute: Option<(i32, i32)>,
}

impl Ctx {
    fn send(&self, input: Input) {
        self.shared.queued.fetch_add(1, Ordering::Relaxed);
        let _ = self.tx.send((Instant::now(), input));
    }

    /// Input is waiting, but the session hasn't taken any for a while.
    fn session_stuck(&mut self) -> bool {
        let handled = self.shared.handled.load(Ordering::Relaxed);
        if handled != self.handled.0 || handled == self.shared.queued.load(Ordering::Relaxed) {
            self.handled = (handled, Instant::now());
        }
        self.handled.1.elapsed() > STALLED
    }
}

struct HeldBefore([bool; 256]);

impl HeldBefore {
    fn now() -> Self {
        // SAFETY: a plain query. The top bit: down now.
        Self(std::array::from_fn(|vk| unsafe { GetAsyncKeyState(vk as i32) } < 0))
    }

    /// Whether Windows should see this event: the release of something held
    /// since before capture (once).
    fn let_through(&mut self, vk: u32, down: bool) -> bool {
        match self.0.get_mut(vk as usize) {
            Some(held) if !down => std::mem::take(held),
            _ => false,
        }
    }

    /// Whether this press is only the auto-repeat of a key held since before
    /// capture. The MiSTer must not get it: its release goes to Windows, so
    /// the key would stay down on the MiSTer.
    fn repeats(&self, vk: u32, down: bool) -> bool {
        down && self.0.get(vk as usize).is_some_and(|held| *held)
    }
}

thread_local! {
    static CTX: RefCell<Option<Ctx>> = const { RefCell::new(None) };
}

const TIMER_FOCUS: usize = 1;
const CLASS_NAME: &[u16] = &utf16z::<19>("MiSTerKVMS.Capture");

const fn utf16z<const N: usize>(s: &str) -> [u16; N] {
    let bytes = s.as_bytes();
    let mut out = [0u16; N];
    let mut i = 0;
    while i < bytes.len() {
        out[i] = bytes[i] as u16;
        i += 1;
    }
    out
}

/// Install both hooks, then remove the ones before (so no input slips by).
fn hook(shared: &Shared, module: HINSTANCE) -> bool {
    // SAFETY: the procedures live as long as the process.
    let (keyboard, mouse) = unsafe {
        (
            SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), module, 0) as isize,
            SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), module, 0) as isize,
        )
    };
    if keyboard == 0 || mouse == 0 {
        unhook(keyboard);
        unhook(mouse);
        return false;
    }
    unhook(shared.keyboard.swap(keyboard, Ordering::SeqCst));
    unhook(shared.mouse.swap(mouse, Ordering::SeqCst));
    if shared.ended() {
        // Released by force meanwhile, perhaps before these were stored.
        unhook(shared.keyboard.swap(0, Ordering::SeqCst));
        unhook(shared.mouse.swap(0, Ordering::SeqCst));
        return false;
    }
    true
}

fn run(target: CaptureTarget, shared: Arc<Shared>, tx: Sender<(Instant, Input)>, ready: Sender<Result<(), String>>) {
    // SAFETY: Win32 calls on this thread with valid arguments; the hooks and
    // window are removed before the thread exits.
    unsafe {
        shared.thread_id.store(GetCurrentThreadId(), Ordering::Relaxed);
        // The hooks do next to nothing, but Windows drops them if they're
        // late, e.g. with every core busy compiling.
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
        let module = GetModuleHandleW(null_mut());
        static REGISTER: Once = Once::new();
        REGISTER.call_once(|| {
            let class = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(window_proc),
                hInstance: module,
                lpszClassName: CLASS_NAME.as_ptr(),
                // No class cursor: the pointer is hidden over this window.
                hCursor: null_mut(),
                ..Default::default()
            };
            RegisterClassExW(&class);
        });

        let mut original = POINT::default();
        GetCursorPos(&mut original);
        let center = POINT { x: target.x + target.width / 2, y: target.y + target.height / 2 };

        // A 1-pixel window under the pointer: it hides the pointer and
        // receives Raw Input. Never activated, so focus stays with the app.
        // Not owned by the app's window: that would join this thread's input
        // queue to the UI thread's, and either could then hold up the other.
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_LAYERED,
            CLASS_NAME.as_ptr(),
            null_mut(),
            WS_POPUP,
            center.x,
            center.y,
            1,
            1,
            null_mut(),
            null_mut(),
            module,
            null_mut(),
        );
        if hwnd.is_null() {
            shared.ended.store(true, Ordering::SeqCst);
            let _ = ready.send(Err("could not create the capture window".into()));
            return;
        }
        SetLayeredWindowAttributes(hwnd, 0, 1, LWA_ALPHA);
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);

        CTX.with(|c| {
            *c.borrow_mut() = Some(Ctx {
                shared: shared.clone(),
                tx,
                stats: MoveStats::default(),
                target,
                module,
                hooked: Instant::now(),
                handled: (0, Instant::now()),
                held_before: HeldBefore([false; 256]),
                center,
                pixels_per_point: pixels_per_point(center),
                pending_ctrl: None,
                last_absolute: None,
            })
        });

        if !hook(&shared, module) {
            shared.ended.store(true, Ordering::SeqCst);
            DestroyWindow(hwnd);
            CTX.with(|c| c.borrow_mut().take());
            let _ = ready.send(Err("could not install the keyboard/mouse hooks".into()));
            return;
        }
        // With the hooks in place (they only run once this thread waits for
        // messages), so a release just now isn't missed.
        with_ctx(|ctx| ctx.held_before = HeldBefore::now());
        let raw = target.raw_mouse && register_raw_mouse(hwnd, false);

        SetCursorPos(center.x, center.y);
        clip(center);
        if shared.ended() {
            // Given up on while starting: don't leave the clip on.
            ClipCursor(std::ptr::null());
        }
        SetCursor(null_mut());
        SetTimer(hwnd, TIMER_FOCUS, 100, None);
        crate::log(&format!(
            "capture: start (raw mouse {}, display scale {:.2})",
            if raw { "on" } else { "off" },
            pixels_per_point(center)
        ));
        shared.progress(WAITING);
        let _ = ready.send(Ok(()));

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        shared.progress(LETTING_GO);
        // False: released by force already, and maybe captured again since,
        // so leave the pointer alone.
        let ours = shared.let_go();
        if ours {
            SetCursorPos(original.x, original.y);
        }
        if raw && ours {
            register_raw_mouse(null_mut(), true);
        }
        // Before the rest, so the app hears of it whatever happens there.
        let moves = with_ctx(|ctx| {
            let s = &ctx.stats;
            format!("{} moves, largest {} px, {} off centre by up to {} px", s.moves, s.largest, s.off_center, s.furthest)
        });
        crate::log(&format!(
            "capture: end ({}; slowest input {:.1} ms)",
            moves.unwrap_or_default(),
            shared.slowest_us.load(Ordering::Relaxed) as f64 / 1000.0
        ));
        shared.finish();
        KillTimer(hwnd, TIMER_FOCUS);
        DestroyWindow(hwnd);
        // Drops the sender: `forward` delivers what's left, then releases
        // everything on the MiSTer.
        let ctx = CTX.with(|c| c.borrow_mut().take());
        drop(ctx);
    }
}

/// Display scaling of the monitor at `at` (1.0 = 100%).
fn pixels_per_point(at: POINT) -> f64 {
    let (mut x, mut y) = (96u32, 96u32);
    // SAFETY: plain queries with out-parameters.
    let ok = unsafe { GetDpiForMonitor(MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST), MDT_EFFECTIVE_DPI, &mut x, &mut y) };
    if ok < 0 || x == 0 {
        1.0
    } else {
        x as f64 / 96.0
    }
}

unsafe fn register_raw_mouse(hwnd: HWND, remove: bool) -> bool {
    let device = RAWINPUTDEVICE {
        usUsagePage: 0x01, // generic desktop
        usUsage: 0x02,     // mouse
        dwFlags: if remove { RIDEV_REMOVE } else { RIDEV_INPUTSINK },
        hwndTarget: hwnd,
    };
    unsafe { RegisterRawInputDevices(&device, 1, size_of::<RAWINPUTDEVICE>() as u32) != 0 }
}

unsafe fn clip(center: POINT) {
    let rect = RECT { left: center.x, top: center.y, right: center.x + 1, bottom: center.y + 1 };
    unsafe { ClipCursor(&rect) };
}

/// `with_ctx` for a hook: whether to swallow the event. Notes what the thread
/// is doing. Lets everything through once capture has ended.
fn hooked(doing: u8, f: impl FnOnce(&mut Ctx) -> bool) -> bool {
    with_ctx(|ctx| {
        if ctx.shared.ended() {
            return false;
        }
        ctx.shared.progress(doing);
        let swallow = f(ctx);
        ctx.shared.progress(WAITING);
        swallow
    })
    .unwrap_or(false)
}

fn with_ctx<R>(f: impl FnOnce(&mut Ctx) -> R) -> Option<R> {
    // Not borrow_mut: if Windows ever calls a hook while this thread is
    // already in here, that must not take the app down.
    CTX.with(|c| c.try_borrow_mut().ok()?.as_mut().map(f))
}

fn end_capture() {
    // SAFETY: ends this thread's message loop.
    unsafe { PostQuitMessage(0) };
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lparam points at a KBDLLHOOKSTRUCT.
        let k = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        let down = matches!(wparam as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
        if hooked(KEYBOARD, |ctx| key(ctx, k, down)) {
            return 1; // swallowed: Windows and other apps don't see it
        }
    }
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

/// Whether to swallow it.
fn key(ctx: &mut Ctx, k: &KBDLLHOOKSTRUCT, down: bool) -> bool {
    if ctx.held_before.let_through(k.vkCode, down) {
        return false;
    }
    if ctx.held_before.repeats(k.vkCode, down) {
        return true;
    }
    let extended = k.flags & LLKHF_EXTENDED != 0;
    // AltGr on non-US layouts: Windows adds a Left Ctrl press before Right
    // Alt, marked with scan code 0x21D, or else with the same timestamp.
    if k.scanCode & 0x200 != 0 {
        return true;
    }
    let is_left_ctrl = k.scanCode == 0x1D && !extended;
    if let Some(time) = ctx.pending_ctrl.take() {
        let is_altgr = k.scanCode == 0x38 && extended && down && k.time == time;
        if !is_altgr {
            ctx.send(Input::Key(0xE0, true));
        }
    }
    if is_left_ctrl && down && k.flags & LLKHF_INJECTED == 0 {
        ctx.pending_ctrl = Some(k.time);
        return true;
    }
    let usage = match k.vkCode as u16 {
        VK_PAUSE => Some(0x48),
        VK_NUMLOCK => Some(0x53),
        _ => scancode_to_hid(k.scanCode as u16, extended),
    };
    if let Some(usage) = usage {
        ctx.send(Input::Key(usage, down));
    }
    true
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lparam points at an MSLLHOOKSTRUCT.
        let m = unsafe { &*(lparam as *const MSLLHOOKSTRUCT) };
        if hooked(MOUSE, |ctx| mouse(ctx, wparam as u32, m)) {
            return 1;
        }
    }
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

/// Whether to swallow it.
fn mouse(ctx: &mut Ctx, msg: u32, m: &MSLLHOOKSTRUCT) -> bool {
    let released = match msg {
        WM_LBUTTONUP => Some(VK_LBUTTON),
        WM_RBUTTONUP => Some(VK_RBUTTON),
        WM_MBUTTONUP => Some(VK_MBUTTON),
        _ => None,
    };
    if released.is_some_and(|vk| ctx.held_before.let_through(vk as u32, false)) {
        return false;
    }
    if ctx.pending_ctrl.take().is_some() {
        ctx.send(Input::Key(0xE0, true));
    }
    let button = |b, down| ctx.send(Input::Button(b, down));
    match msg {
        WM_MOUSEMOVE if !ctx.target.raw_mouse => {
            // The pointer doesn't move (we swallow the event), so where it
            // would have gone, from where it is, is the accelerated movement.
            // It should be at the centre, but if it ever isn't, measuring
            // from there would add the same false step to every move.
            let mut at = ctx.center;
            // SAFETY: a plain query; `at` is unchanged if it fails.
            unsafe { GetCursorPos(&mut at) };
            let (dx, dy) = (m.pt.x - at.x, m.pt.y - at.y);
            ctx.stats.add((dx, dy), (at.x - ctx.center.x, at.y - ctx.center.y));
            if dx != 0 || dy != 0 {
                let scale = ctx.pixels_per_point;
                ctx.send(Input::Move(dx as f64 / scale, dy as f64 / scale));
            }
        }
        WM_LBUTTONDOWN => button(MouseButton::Left, true),
        WM_LBUTTONUP => button(MouseButton::Left, false),
        WM_RBUTTONDOWN => button(MouseButton::Right, true),
        WM_RBUTTONUP => button(MouseButton::Right, false),
        WM_MBUTTONDOWN => button(MouseButton::Middle, true),
        WM_MBUTTONUP => button(MouseButton::Middle, false),
        _ => {} // wheel, X buttons: mrext has no command for them yet
    }
    true
}

/// Every 100 ms; false: capture is over.
unsafe fn tick(ctx: &mut Ctx, hwnd: HWND) -> bool {
    if ctx.shared.ended() {
        return false;
    }
    ctx.shared.progress(TIMER);
    if ctx.session_stuck() {
        crate::log("capture: the session takes no input; letting go");
        return false;
    }
    let fg = unsafe { GetForegroundWindow() };
    let root = unsafe { GetAncestor(fg, GA_ROOT) };
    if root != ctx.target.window as HWND && fg != hwnd {
        return false;
    }
    if ctx.hooked.elapsed() >= REHOOK {
        ctx.hooked = Instant::now();
        if !hook(&ctx.shared, ctx.module) {
            crate::log("capture: could not put the hooks back; letting go");
            return false;
        }
    }
    // Windows drops the clip on some focus changes; put it back. Only with
    // the hooks in place: a clip alone is a mouse that can't move.
    unsafe { clip(ctx.center) };
    if ctx.shared.ended() {
        // Released by force just now: don't leave the clip on.
        unsafe { ClipCursor(std::ptr::null()) };
        return false;
    }
    ctx.shared.progress(WAITING);
    true
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_INPUT => {
            // SAFETY: lparam is the HRAWINPUT for this message.
            unsafe { raw_input(lparam as HRAWINPUT) };
            0
        }
        WM_TIMER if wparam == TIMER_FOCUS => {
            if with_ctx(|ctx| unsafe { tick(ctx, hwnd) }) == Some(false) {
                end_capture();
            }
            0
        }
        WM_SETCURSOR => {
            unsafe { SetCursor(null_mut()) };
            1
        }
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe fn raw_input(handle: HRAWINPUT) {
    let mut data = RAWINPUT::default();
    let mut size = size_of::<RAWINPUT>() as u32;
    let read = unsafe {
        GetRawInputData(handle, RID_INPUT, (&mut data as *mut RAWINPUT).cast(), &mut size, size_of::<RAWINPUTHEADER>() as u32)
    };
    if read == u32::MAX || data.header.dwType != RIM_TYPEMOUSE {
        return;
    }
    // SAFETY: dwType says this is mouse data.
    let m = unsafe { data.data.mouse };
    with_ctx(|ctx| {
        ctx.shared.progress(RAW_INPUT);
        let (dx, dy) = if m.usFlags & MOUSE_MOVE_ABSOLUTE != 0 {
            // Tablets and remote desktop report positions (0..65535 across
            // the screen or the virtual desktop); turn them into movement.
            let (w, h) = unsafe {
                if m.usFlags & MOUSE_VIRTUAL_DESKTOP != 0 {
                    (GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN))
                } else {
                    (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN))
                }
            };
            let at = (m.lLastX * w / 65535, m.lLastY * h / 65535);
            let delta = ctx.last_absolute.map_or((0, 0), |(x, y)| (at.0 - x, at.1 - y));
            ctx.last_absolute = Some(at);
            // Screen pixels, like the accelerated path.
            (delta.0 as f64 / ctx.pixels_per_point, delta.1 as f64 / ctx.pixels_per_point)
        } else {
            // The mouse's own counts, unscaled (as on macOS).
            (m.lLastX as f64, m.lLastY as f64)
        };
        if dx != 0.0 || dy != 0.0 {
            ctx.send(Input::Move(dx, dy));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::hid;
    use crate::session::{ConnectionState, SessionObserver};
    use std::sync::atomic::AtomicUsize;

    struct Quiet;
    impl SessionObserver for Quiet {
        fn on_state(&self, _: ConnectionState) {}
        fn on_status(&self, _: String, _: String) {}
    }

    /// No hooks or clip here: the tests must not touch the PC's own input.
    fn shared() -> (Arc<Shared>, Arc<AtomicUsize>) {
        let ends = Arc::new(AtomicUsize::new(0));
        let count = ends.clone();
        let shared = Shared::new(Box::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
        }));
        (shared, ends)
    }

    #[test]
    fn a_stuck_capture_thread_is_released_once() {
        let (shared, ends) = shared();
        let (tx, rx) = mpsc::channel();
        let started = Instant::now();
        // Nothing ever reports progress; `tx` stays open, as it would.
        forward(rx, MisterSession::demo(Arc::new(Quiet)), shared.clone());
        assert!(started.elapsed() >= STALLED && started.elapsed() < STALLED * 3);
        assert!(shared.ended());
        shared.force_end("again");
        assert_eq!(ends.load(Ordering::SeqCst), 1);
        drop(tx);
    }

    #[test]
    fn stop_does_not_wait_for_a_stuck_thread() {
        let (shared, ends) = shared();
        let started = Instant::now();
        WinCapture { shared }.stop();
        assert!(started.elapsed() < STOP_WAIT * 4);
        assert_eq!(ends.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_key_held_since_before_capture_never_reaches_the_mister() {
        let mut held = HeldBefore(std::array::from_fn(|vk| vk == 0x4B));
        assert!(held.repeats(0x4B, true) && !held.let_through(0x4B, true));
        assert!(!held.repeats(0x4B, false) && held.let_through(0x4B, false));
        // Pressed again: an ordinary key.
        assert!(!held.repeats(0x4B, true) && !held.let_through(0x4B, false));
        assert!(!held.repeats(0x41, true) && !held.let_through(0x41, false));
    }

    #[test]
    fn keys_still_queued_at_the_end_are_released() {
        let (shared, _) = shared();
        let session = MisterSession::demo(Arc::new(Quiet));
        let (tx, rx) = mpsc::channel();
        tx.send((Instant::now(), Input::Key(hid::ESCAPE, true))).unwrap();
        drop(tx);
        forward(rx, session.clone(), shared.clone());
        assert_eq!(shared.handled.load(Ordering::Relaxed), 1);
        // Released: pressing it again is a new press, not a repeat.
        assert_eq!(session.key_event(hid::ESCAPE, true), KeyResult::Forwarded);
    }

    /// The real hooks, for about two seconds: takes the PC's mouse and
    /// keyboard, so only by hand, and only when nobody is using them.
    /// `cargo test -p kvms-core real_hooks -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn real_hooks_come_back_after_windows_drops_them() {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{mouse_event, MOUSEEVENTF_MOVE};
        let window = unsafe { GetAncestor(GetForegroundWindow(), GA_ROOT) } as isize;
        let mut before = POINT::default();
        unsafe { GetCursorPos(&mut before) };
        let target = CaptureTarget { window, x: before.x - 50, y: before.y - 50, width: 100, height: 100, raw_mouse: false };
        let ends = Arc::new(AtomicUsize::new(0));
        let count = ends.clone();
        let session = MisterSession::demo(Arc::new(Quiet));
        let capture = WinCapture::start(target, session, Box::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
        }))
        .unwrap();
        let shared = capture.shared.clone();
        let nudge = || {
            let handled = shared.handled.load(Ordering::SeqCst);
            unsafe { mouse_event(MOUSEEVENTF_MOVE, 5, 5, 0, 0) };
            thread::sleep(Duration::from_millis(100));
            shared.handled.load(Ordering::SeqCst) > handled
        };
        let at_first = nudge();
        // As when Windows drops a slow hook: it's gone, and nobody is told.
        unsafe { UnhookWindowsHookEx(shared.mouse.load(Ordering::SeqCst) as HHOOK) };
        let dropped = !nudge();
        thread::sleep(REHOOK + Duration::from_millis(300));
        let back = nudge();
        let running = capture.is_running();
        let stopping = Instant::now();
        capture.stop();
        let stopped_in = stopping.elapsed();
        let mut clip = RECT::default();
        unsafe { GetClipCursor(&mut clip) };
        println!("first {at_first} dropped {dropped} back {back} running {running} stopped in {stopped_in:?}");
        assert!(at_first && dropped && back && running);
        assert!(stopped_in < STOP_WAIT, "had to be forced");
        assert!(clip.right - clip.left > 1, "still clipped");
        assert_eq!(ends.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn move_stats_count_moves_from_off_centre() {
        let mut s = MoveStats::default();
        s.add((3, -9), (0, 0));
        s.add((1, 1), (-4, 2));
        assert_eq!((s.moves, s.largest, s.off_center, s.furthest), (2, 9, 1, 4));
    }

    #[test]
    fn what_was_held_before_is_let_go_in_windows_once() {
        let mut held = HeldBefore([false; 256]);
        held.0[VK_LBUTTON as usize] = true;
        assert!(!held.let_through(VK_LBUTTON as u32, true));
        assert!(held.let_through(VK_LBUTTON as u32, false));
        assert!(!held.let_through(VK_LBUTTON as u32, false));
        assert!(!held.let_through(VK_RBUTTON as u32, false));
        assert!(!held.let_through(999, false));
    }
}
