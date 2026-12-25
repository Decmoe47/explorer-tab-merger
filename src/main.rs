#![windows_subsystem = "windows"] // no console window

//! Explorer Tab Merger — process entry.
//!
//! Single STA thread, single COM apartment, single GetMessage loop. New-window detection
//! uses `SetWinEventHook` covering `EVENT_OBJECT_CREATE..EVENT_OBJECT_SHOW`; CREATE fires
//! before first paint so we can cloak in time, SHOW triggers the merge. Both callbacks
//! run on this thread's message queue (via WINEVENT_OUTOFCONTEXT), so the merge happens
//! synchronously inside the callback.
//!
//! We do NOT hold a long-lived `IShellWindows` proxy: it goes stale over time (stops
//! seeing new windows while Count() keeps succeeding). Each merge creates its own fresh
//! proxy — see `tab_merger::on_window_shown`.

use std::env;

use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, KillTimer, SetTimer, TranslateMessage, EVENT_OBJECT_CREATE,
    EVENT_OBJECT_SHOW, MSG, WM_TIMER,
};

use explorer_tab_merger::{
    autostart, cloak, conflicts, log, settings, shell_events, single_instance, tab_merger, tray,
};

const WATCHDOG_TIMER_ID: usize = 1;
/// Watchdog ticks every 1 s solely to drive `cloak::sweep_stale` — the safety net that
/// un-hides any window left cloaked longer than the stale threshold. (Merges also sweep
/// from inside their wait loops; this covers the idle-between-merges case.) Tick body is
/// microseconds: a hashmap scan.
const WATCHDOG_INTERVAL_MS: u32 = 1_000;

fn main() {
    // Refuse to start a second instance.
    let _guard = match single_instance::acquire() {
        Some(g) => g,
        None => return,
    };

    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if hr.is_err() {
            log::write(&format!("CoInitializeEx failed: {:?}", hr));
            return;
        }
    }

    // Idempotent autostart. Best-effort.
    if settings::get("Autostart", true) {
        if let Ok(exe) = env::current_exe() {
            if let Err(e) = autostart::ensure_run(&exe) {
                log::write(&format!("autostart register failed: {:?}", e));
            }
        }
    }

    // Warn about other tools that compete for the same job.
    let detected = conflicts::detect_running();
    if !detected.is_empty() {
        log::write(&format!(
            "WARNING: other tools detected that may race for new Explorer windows: {:?}. \
             Recommended: close them or stop this merger.",
            detected
        ));
    }

    // Salvage anything a previous crashed instance left cloaked (invisible).
    cloak::recover_orphans();

    // Install the WinEvent hook. Each SHOW handler creates its own fresh IShellWindows,
    // so the hook callback needs no shared COM state.
    let _hook = match shell_events::subscribe(|event: u32, hwnd: HWND| match event {
        EVENT_OBJECT_CREATE => tab_merger::on_window_created(hwnd),
        EVENT_OBJECT_SHOW => tab_merger::on_window_shown(hwnd),
        _ => {}
    }) {
        Ok(h) => h,
        Err(e) => {
            log::write(&format!("SetWinEventHook failed: {:?}", e));
            unsafe { CoUninitialize() };
            return;
        }
    };

    unsafe {
        SetTimer(
            HWND(std::ptr::null_mut()),
            WATCHDOG_TIMER_ID,
            WATCHDOG_INTERVAL_MS,
            None,
        );
    }

    let _tray = tray::Tray::create();
    run_message_loop();

    unsafe {
        let _ = KillTimer(HWND(std::ptr::null_mut()), WATCHDOG_TIMER_ID);
    }

    // Best-effort cleanup: restore anything we left cloaked before exiting.
    cloak::uncloak_all();

    drop(_hook);
    unsafe { CoUninitialize() };
}

fn run_message_loop() {
    unsafe {
        let mut msg = MSG::default();
        loop {
            let r = GetMessageW(&mut msg, HWND(std::ptr::null_mut()), 0, 0);
            if r.0 == 0 {
                break; // WM_QUIT
            }
            if r.0 == -1 {
                log::write("GetMessageW returned -1");
                break;
            }

            if msg.message == WM_TIMER && msg.wParam.0 == WATCHDOG_TIMER_ID {
                cloak::sweep_stale();
                continue;
            }

            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
