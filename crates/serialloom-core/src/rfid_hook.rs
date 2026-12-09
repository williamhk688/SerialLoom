//! Global low-level keyboard hook for the RFID bridge.
//!
//! The callback only records a key-down (virtual-key code, Shift, Caps Lock,
//! and the Unix time) and returns. Buffering and validation run on the hub
//! reader thread. A slow `WH_KEYBOARD_LL` callback is removed by Windows, so
//! this function does not allocate beyond the queue send and does not take
//! any lock the worker might hold.

use std::cell::RefCell;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, VK_CAPITAL, VK_LSHIFT, VK_RSHIFT, VK_SHIFT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HHOOK, KBDLLHOOKSTRUCT, MSG, PostThreadMessageW,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_KEYDOWN, WM_QUIT,
    WM_SYSKEYDOWN,
};

const HC_ACTION: i32 = 0;
/// `KBDLLHOOKSTRUCT.flags` bit: this is a key-up.
const LLKHF_UP: u32 = 0x80;

struct HookSlot {
    tx: SyncSender<RawKey>,
    dropped: Arc<AtomicU64>,
    hook: HHOOK,
}

thread_local! {
    static SLOT: RefCell<Option<HookSlot>> = const { RefCell::new(None) };
}

pub(crate) struct RawKey {
    pub vk: u32,
    pub shift: bool,
    pub caps: bool,
    pub unix_secs: f64,
}

pub(crate) struct HookSession {
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
    keys: Receiver<RawKey>,
    /// Set when `GetMessageW` fails. Empty when the thread exits because of `WM_QUIT`.
    failure: Arc<std::sync::Mutex<String>>,
}

impl HookSession {
    pub(crate) fn recv_timeout(&self, timeout: Duration) -> Result<RawKey, RecvTimeoutError> {
        self.keys.recv_timeout(timeout)
    }

    /// Why the hook thread died, if it was not a clean quit.
    pub(crate) fn failure(&self) -> String {
        self.failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl Drop for HookSession {
    fn drop(&mut self) {
        unsafe {
            PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Installs the hook on its own thread and returns once that thread is pumping
/// messages. Drop the session to unhook.
pub(crate) fn listen(dropped: Arc<AtomicU64>) -> io::Result<HookSession> {
    let (tx, keys) = sync_channel(256);
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let failure = Arc::new(std::sync::Mutex::new(String::new()));
    let thread = {
        let failure = Arc::clone(&failure);
        std::thread::Builder::new()
            .name("rfid-hid-hook".into())
            .spawn(move || hook_thread(tx, dropped, ready_tx, failure))
            .map_err(|error| io::Error::other(format!("cannot start the keyboard hook thread: {error}")))?
    };
    match ready_rx.recv() {
        Ok(Ok(thread_id)) => Ok(HookSession {
            thread_id,
            thread: Some(thread),
            keys,
            failure,
        }),
        Ok(Err(message)) => {
            let _ = thread.join();
            Err(io::Error::other(message))
        }
        Err(_) => {
            let _ = thread.join();
            Err(io::Error::other(
                "keyboard hook thread stopped before it installed the hook",
            ))
        }
    }
}

fn hook_thread(
    tx: SyncSender<RawKey>,
    dropped: Arc<AtomicU64>,
    ready: std::sync::mpsc::Sender<Result<u32, String>>,
    failure: Arc<std::sync::Mutex<String>>,
) {
    SLOT.with(|slot| {
        *slot.borrow_mut() = Some(HookSlot {
            tx,
            dropped,
            hook: std::ptr::null_mut(),
        });
    });
    let hook = unsafe {
        SetWindowsHookExW(
            WH_KEYBOARD_LL,
            Some(hook_proc),
            GetModuleHandleW(std::ptr::null()),
            0,
        )
    };
    if hook.is_null() {
        let error = io::Error::last_os_error();
        let _ = ready.send(Err(format!("cannot install the keyboard hook: {error}")));
        SLOT.with(|slot| *slot.borrow_mut() = None);
        return;
    }
    SLOT.with(|slot| {
        if let Some(current) = slot.borrow_mut().as_mut() {
            current.hook = hook;
        }
    });
    let thread_id = unsafe { GetCurrentThreadId() };
    if ready.send(Ok(thread_id)).is_err() {
        unsafe { UnhookWindowsHookEx(hook) };
        return;
    }

    // The low-level hook is delivered on this thread, so it has to keep
    // fetching messages until the worker posts WM_QUIT.
    let mut msg = unsafe { std::mem::zeroed::<MSG>() };
    loop {
        let status = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
        if status == 0 {
            // WM_QUIT: the worker is stopping the hook on purpose.
            break;
        }
        if status == -1 {
            // Windows does not tell us when it silently removes a low-level
            // hook that timed out. A failed message loop is the failure we
            // can see; the worker then installs a new hook.
            let error = io::Error::last_os_error();
            if let Ok(mut slot) = failure.lock() {
                *slot = format!("GetMessageW failed: {error}");
            }
            break;
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    unsafe { UnhookWindowsHookEx(hook) };
    SLOT.with(|slot| *slot.borrow_mut() = None);
}

unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION {
        unsafe { enqueue_key(wparam, lparam) };
    }
    unsafe {
        let hook = SLOT.with(|slot| {
            slot.borrow()
                .as_ref()
                .map(|s| s.hook)
                .unwrap_or(std::ptr::null_mut())
        });
        CallNextHookEx(hook, code, wparam, lparam)
    }
}

unsafe fn enqueue_key(wparam: WPARAM, lparam: LPARAM) {
    let message = wparam as u32;
    if message != WM_KEYDOWN && message != WM_SYSKEYDOWN {
        return;
    }
    let info = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
    if info.flags & LLKHF_UP != 0 {
        return;
    }
    // Shift and Caps Lock decide the character. Read them here: the worker
    // runs later, and the keys may already be up.
    let shift = unsafe { key_down(VK_SHIFT) || key_down(VK_LSHIFT) || key_down(VK_RSHIFT) };
    let caps = unsafe { GetKeyState(VK_CAPITAL as i32) & 1 != 0 };
    let event = RawKey {
        vk: info.vkCode,
        shift,
        caps,
        unix_secs: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0),
    };
    SLOT.with(|slot| {
        let binding = slot.borrow();
        let Some(current) = binding.as_ref() else {
            return;
        };
        if current.tx.try_send(event).is_err() {
            current.dropped.fetch_add(1, Ordering::Relaxed);
        }
    });
}

unsafe fn key_down(vk: u16) -> bool {
    unsafe { GetAsyncKeyState(i32::from(vk)) < 0 }
}
