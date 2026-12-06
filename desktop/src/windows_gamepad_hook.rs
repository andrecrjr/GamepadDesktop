use std::{
    cell::RefCell,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
};

use windows::Win32::{
    Foundation::{LPARAM, LRESULT, WPARAM},
    System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
    UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetMessageW, KBDLLHOOKSTRUCT, LLKHF_INJECTED,
        LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
        SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL,
        WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
    },
};

use crate::windows_navigation::{GamepadKeyFilter, is_physical_input};

struct HookState {
    enabled: Arc<AtomicBool>,
    physical: Arc<AtomicBool>,
    keys: GamepadKeyFilter,
}

thread_local! {
    static STATE: RefCell<Option<HookState>> = const { RefCell::new(None) };
}

pub(crate) struct GamepadNavigationHook {
    enabled: Arc<AtomicBool>,
    physical: Arc<AtomicBool>,
    thread_id: u32,
    worker: Option<JoinHandle<()>>,
}

impl GamepadNavigationHook {
    pub(crate) fn new() -> Result<Self, String> {
        let enabled = Arc::new(AtomicBool::new(false));
        let worker_enabled = Arc::clone(&enabled);
        let physical = Arc::new(AtomicBool::new(false));
        let worker_physical = Arc::clone(&physical);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("windows-gamepad-navigation".to_owned())
            .spawn(move || {
                STATE.with(|state| {
                    *state.borrow_mut() = Some(HookState {
                        enabled: worker_enabled,
                        physical: worker_physical,
                        keys: GamepadKeyFilter::default(),
                    });
                });
                let hook = unsafe {
                    GetModuleHandleW(None).and_then(|module| {
                        SetWindowsHookExW(
                            WH_KEYBOARD_LL,
                            Some(keyboard_hook),
                            Some(module.into()),
                            0,
                        )
                    })
                };
                let hook = match hook {
                    Ok(hook) => hook,
                    Err(error) => {
                        let _ = ready_tx.send(Err(error.to_string()));
                        return;
                    }
                };
                // Optional: without it, physical mouse use is simply not detected.
                let mouse_hook = unsafe {
                    GetModuleHandleW(None).and_then(|module| {
                        SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), Some(module.into()), 0)
                    })
                }
                .ok();
                let mut message = MSG::default();
                // Create this thread's queue before publishing its ID for shutdown.
                unsafe {
                    let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
                }
                if ready_tx.send(Ok(unsafe { GetCurrentThreadId() })).is_ok() {
                    // Hooks are delivered on the installing thread. Keep it free of
                    // SDL polling, UI rendering, disk access, and blocking locks.
                    while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
                        unsafe {
                            let _ = TranslateMessage(&message);
                            DispatchMessageW(&message);
                        }
                    }
                }
                unsafe {
                    let _ = UnhookWindowsHookEx(hook);
                    if let Some(mouse_hook) = mouse_hook {
                        let _ = UnhookWindowsHookEx(mouse_hook);
                    }
                }
            })
            .map_err(|error| error.to_string())?;
        let thread_id = match ready_rx
            .recv()
            .map_err(|error| error.to_string())
            .and_then(|result| result)
        {
            Ok(thread_id) => thread_id,
            Err(error) => {
                let _ = worker.join();
                return Err(error);
            }
        };
        Ok(Self {
            enabled,
            physical,
            thread_id,
            worker: Some(worker),
        })
    }

    pub(crate) fn set_active(&self, active: bool) -> Result<(), String> {
        if self.worker.as_ref().is_some_and(JoinHandle::is_finished) {
            return Err("Windows gamepad navigation hook stopped unexpectedly".to_owned());
        }
        self.enabled.store(active, Ordering::Release);
        Ok(())
    }

    /// Returns whether a physical keyboard/mouse was used since the last call.
    pub(crate) fn take_physical_input(&self) -> bool {
        self.physical.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn is_active(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }
}

impl Drop for GamepadNavigationHook {
    fn drop(&mut self) {
        self.enabled.store(false, Ordering::Release);
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

unsafe extern "system" fn keyboard_hook(code: i32, message: WPARAM, data: LPARAM) -> LRESULT {
    if code >= 0 && data.0 != 0 {
        let down = match message.0 as u32 {
            WM_KEYDOWN | WM_SYSKEYDOWN => Some(true),
            WM_KEYUP | WM_SYSKEYUP => Some(false),
            _ => None,
        };
        if let Some(down) = down {
            // Windows owns this pointer and guarantees KBDLLHOOKSTRUCT for
            // nonnegative hook codes. Do not retain it beyond the callback.
            let info = unsafe { &*(data.0 as *const KBDLLHOOKSTRUCT) };
            let key = info.vkCode;
            let injected = info.flags.0 & LLKHF_INJECTED.0 != 0;
            let blocked = STATE.with(|state| {
                state.borrow_mut().as_mut().is_some_and(|state| {
                    if is_physical_input(injected, Some(key)) {
                        state.physical.store(true, Ordering::Release);
                    }
                    state
                        .keys
                        .process(key, down, state.enabled.load(Ordering::Acquire))
                })
            });
            if blocked {
                return LRESULT(1);
            }
        }
    }
    unsafe { CallNextHookEx(None, code, message, data) }
}

// Runs for every physical mouse event system-wide: only an atomic store here.
unsafe extern "system" fn mouse_hook(code: i32, message: WPARAM, data: LPARAM) -> LRESULT {
    if code >= 0 && data.0 != 0 {
        // Windows guarantees MSLLHOOKSTRUCT for nonnegative hook codes.
        let flags = unsafe { (*(data.0 as *const MSLLHOOKSTRUCT)).flags };
        if is_physical_input(flags & LLMHF_INJECTED != 0, None) {
            STATE.with(|state| {
                if let Some(state) = state.borrow().as_ref() {
                    state.physical.store(true, Ordering::Release);
                }
            });
        }
    }
    unsafe { CallNextHookEx(None, code, message, data) }
}
