//! Core merge orchestration — the eight-step sequence from the design doc, §5.
//!
//! Called from the WinEvent hook on the STA message-loop thread. Synchronous; failures
//! degrade gracefully (the user's window is preserved).
//!
//! No logging on the happy path — the spec mandates a silent log for routine operation.
//! Only errors and the IShellWindows snapshot (on lookup failure) are written.

use std::cell::{Cell, RefCell};
use std::thread::sleep;
use std::time::{Duration, Instant};

use windows::core::{Interface, Result as WinResult, BSTR, VARIANT};
use windows::Win32::Foundation::{E_FAIL, HWND};
use windows::Win32::System::Com::{CoCreateInstance, IDispatch, CLSCTX_LOCAL_SERVER};
use windows::Win32::UI::Shell::{
    FolderItems, IShellFolderViewDual, IShellWindows, IWebBrowser2, ShellWindows,
    SVSI_DESELECTOTHERS, SVSI_ENSUREVISIBLE, SVSI_SELECT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MsgWaitForMultipleObjectsEx, PeekMessageW, TranslateMessage, MSG,
    MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT,
};

use crate::cloak;
use crate::log;
use crate::settings;
use crate::shell_events;
use crate::win_util;

const WAIT_NEW_TAB_TIMEOUT_MS: u64 = 2_000;
const WAIT_NEW_TAB_POLL_MS: u64 = 5;

/// How long to wait for IShellWindows to register the new tab. Win11 sometimes takes
/// 5-7 s for this under load (empirically), so we go to 10 s. Poll cadence is 25 ms
/// because we do a full O(N) iteration every poll now (see wait_for_new_host_entry).
const WAIT_WB_TIMEOUT_MS: u64 = 10_000;
const WAIT_WB_POLL_MS: u64 = 25;

/// How long to pump messages waiting for `NavigateComplete2` after issuing `Navigate2`.
/// If this fires we know navigation truly landed; if it doesn't, Explorer never made
/// the trip and the new tab is stuck at "This PC" / default-tab content.
const NAV_COMPLETE_TIMEOUT_MS: u64 = 3_000;

thread_local! {
    /// True while a merge is running. `pump_until_navigated` dispatches queued
    /// messages, which can deliver another window's SHOW event mid-merge; without
    /// serialization that would start a NESTED merge whose multi-second waits stall
    /// the outer one and interleave state.
    static MERGING: Cell<bool> = const { Cell::new(false) };

    /// Windows that arrived (their SHOW fired) while a merge was already running.
    /// They stay cloaked and get processed by the active merge driver once it
    /// finishes the current window. This is what makes "open 4-5 folders at once"
    /// all merge, instead of the later ones being dropped.
    static PENDING: RefCell<Vec<HWND>> = const { RefCell::new(Vec::new()) };
}

/// Called on `EVENT_OBJECT_CREATE`. Fires before the window's first paint, so cloaking
/// here actually prevents the visible flash during a merge.
///
/// We only cloak if there's at least one OTHER Explorer window already open — i.e., a
/// potential merge host. If this is the only Explorer window, there's nothing to merge
/// into, the window will live as a standalone, and cloaking it would just create the
/// "stuck invisible after uncloak" failure mode we see for WeChat-spawned windows.
pub fn on_window_created(hwnd: HWND) {
    if !settings::get(settings::AUTO_MERGE, true) {
        return;
    }
    let class = match win_util::get_window_class(hwnd) {
        Some(c) => c,
        None => return,
    };
    if class != win_util::CABINET_WCLASS {
        return;
    }
    // find_all_explorer_windows() includes `hwnd` itself, so we want strictly >1.
    if win_util::find_all_explorer_windows().len() > 1 {
        cloak::cloak(hwnd);
    }
}

/// Called on `EVENT_OBJECT_SHOW`.
///
/// Fast-filters non-Explorer windows. If a merge is already running (we're nested
/// inside its message pump), the window is queued and processed by the active driver
/// when it finishes the current one — this is what lets a rapid "open 4-5 folders at
/// once" all merge, instead of the later ones being dropped. Otherwise this call
/// becomes the driver: it processes this window, then drains anything that queued up
/// while it worked.
pub fn on_window_shown(hwnd: HWND) {
    if win_util::get_window_class(hwnd).as_deref() != Some(win_util::CABINET_WCLASS) {
        return;
    }
    if !settings::get(settings::AUTO_MERGE, true) {
        cloak::uncloak(hwnd);
        return;
    }

    // A merge is in progress: queue this window (it stays cloaked) and let the active
    // driver handle it. Do NOT nest — nested merges stall each other.
    if MERGING.with(|m| m.get()) {
        PENDING.with(|p| p.borrow_mut().push(hwnd));
        return;
    }

    // Become the merge driver: process this window, then drain the backlog that
    // accumulates (via re-entrant on_window_shown calls) while we work.
    MERGING.with(|m| m.set(true));
    process_window(hwnd);
    loop {
        let next = PENDING.with(|p| {
            let mut q = p.borrow_mut();
            if q.is_empty() {
                None
            } else {
                Some(q.remove(0)) // FIFO: process in the order the user opened them
            }
        });
        match next {
            Some(h) => process_window(h),
            None => break,
        }
    }
    MERGING.with(|m| m.set(false));
}

/// Process one candidate window end-to-end. Called only by the merge driver in
/// `on_window_shown`, never nested. Re-validates the window first, because it may have
/// sat in the queue briefly and changed state (closed, gained tabs, etc.).
fn process_window(hwnd: HWND) {
    match win_util::get_window_class(hwnd) {
        Some(ref c) if c == win_util::CABINET_WCLASS => {}
        _ => {
            cloak::uncloak(hwnd); // no longer a plain Explorer window (or gone)
            return;
        }
    }

    // Multi-tab → an existing window being re-shown, not a fresh single-tab window.
    if win_util::find_tab_handles(hwnd).len() > 1 {
        cloak::uncloak(hwnd);
        return;
    }

    // No host to merge into (e.g. first window of the session).
    let host = match win_util::select_host(hwnd) {
        Some(h) => h,
        None => {
            cloak::uncloak(hwnd);
            return;
        }
    };

    // Create a FRESH IShellWindows proxy for THIS merge. A long-lived proxy
    // eventually goes stale — it stops reflecting newly-opened windows while Count()
    // keeps succeeding, so there's no reliable staleness signal (this is exactly why
    // v1.0.2's is_alive check couldn't catch it). Every merge then failed with
    // [wait_wb_top] until the app was restarted — the "used it a while, stops merging"
    // the user reported. Re-creating per merge costs a few ms, only on the
    // low-frequency merge path, and always sees the current window set.
    let shell_windows: IShellWindows =
        match unsafe { CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER) } {
            Ok(sw) => sw,
            Err(e) => {
                log::write(&format!("CoCreateInstance(ShellWindows) failed: {:?}", e));
                cloak::uncloak(hwnd);
                return;
            }
        };

    // Window was cloaked at CREATE; on success Quit() destroys it (still invisible) and
    // we `forget` it in the tracker; on failure we uncloak to hand it back to the user.
    match try_merge(&shell_windows, hwnd, host) {
        Ok(()) => cloak::forget(hwnd),
        Err(e) => {
            log::write(&format!("merge failed for {:?}: {:?}", hwnd.0, e));
            cloak::uncloak(hwnd);
        }
    }
}

fn try_merge(shell_windows: &IShellWindows, new_top: HWND, host: HWND) -> WinResult<()> {
    // Refresh cloak timestamp on entry so the sweep doesn't fire while we're working.
    cloak::touch(new_top);

    // Need the new top-level's IWebBrowser2 to read its URL.
    let new_wb = match wait_for_wb_for_top_level(shell_windows, new_top, new_top) {
        Some(wb) => wb,
        None => {
            return Err(windows::core::Error::new(
                E_FAIL,
                "[wait_wb_top] IWebBrowser2 for new top-level not found",
            ));
        }
    };
    let location_bstr: BSTR = unsafe { new_wb.LocationURL() }.map_err(|e| ctx(e, "LocationURL"))?;
    let selected = selected_paths(&new_wb);

    if settings::get(settings::REUSE_DIRECTORY, true) {
        if let Some((index, existing)) = find_matching_host_tab(shell_windows, host, &location_bstr)
        {
            win_util::activate_tab(host, index);
            restore_selection(&existing, &selected);
            unsafe {
                let _ = new_wb.Quit();
            }
            win_util::bring_to_foreground(host);
            return Ok(());
        }
    }

    // Snapshot host's IShellWindows entry count BEFORE we trigger a new tab; we'll wait
    // for it to grow by one and then take the newest matching entry.
    let host_entry_count_before = count_entries_for_top(shell_windows, host);
    let tabs_before: Vec<HWND> = win_util::find_tab_handles(host);

    win_util::request_new_tab(host).map_err(|e| ctx(e, "request_new_tab"))?;

    // Confirm the tab HWND appears (fast — just window-tree mutation).
    if wait_for_new_tab(host, &tabs_before, new_top).is_none() {
        return Err(windows::core::Error::new(
            E_FAIL,
            "[wait_new_tab] timeout waiting for new ShellTabWindowClass child",
        ));
    }

    // Wait for the new IShellWindows entry. In Win11 each tab IS its own entry, but they
    // all report the same top-level HWND, so we can't distinguish by HWND — we rely on
    // ordering: new entries get appended, so the newest matching entry (reverse iteration)
    // is our freshly-created tab. Pass `new_top` so the loop can refresh the cloak
    // timestamp each poll; without that, a 3-5 s wait here would let the sweep uncloak
    // the new window prematurely (creating the "appears, then merges" disjointed UX).
    let nav_wb =
        match wait_for_new_host_entry(shell_windows, host, host_entry_count_before, new_top) {
            Some(wb) => wb,
            None => {
                log_shell_windows_snapshot(shell_windows, "wait_for_new_host_entry timeout");
                return Err(windows::core::Error::new(
                    E_FAIL,
                    "[wait_new_entry] timeout waiting for new IShellWindows entry",
                ));
            }
        };

    // Subscribe to NavigateComplete2 on the new tab's WB *before* issuing Navigate2,
    // so we don't miss the event if it fires synchronously.
    let watch =
        shell_events::watch_navigate_complete(&nav_wb).map_err(|e| ctx(e, "watch_navigate"))?;

    // Optional VARIANT params: COM here needs non-null pointers to VT_EMPTY VARIANTs,
    // not real NULL. Passing None errors with RPC_X_NULL_REF_POINTER (0x800706F4).
    unsafe {
        let url_var = VARIANT::from(location_bstr);
        let empty = VARIANT::default();
        nav_wb
            .Navigate2(
                &url_var as *const VARIANT,
                Some(&empty as *const VARIANT),
                Some(&empty as *const VARIANT),
                Some(&empty as *const VARIANT),
                Some(&empty as *const VARIANT),
            )
            .map_err(|e| ctx(e, "Navigate2"))?;
    }

    // Wait for NavigateComplete2. Without pumping messages, the COM event sink would
    // never run. We use MsgWaitForMultipleObjectsEx + PeekMessage to drain the queue.
    let completed = pump_until_navigated(&watch.completed, NAV_COMPLETE_TIMEOUT_MS, new_top);
    if !completed {
        log::write(&format!(
            "Navigate2 did NOT complete in {} ms (new tab may be left at default page) for {:?}",
            NAV_COMPLETE_TIMEOUT_MS, new_top.0
        ));
    }
    drop(watch); // Unadvise

    restore_selection(&nav_wb, &selected);

    // Quit the original spawned window (its single tab — closes the top-level).
    unsafe {
        let _ = new_wb.Quit();
    }

    win_util::bring_to_foreground(host);
    Ok(())
}

fn normalize_location(value: &BSTR) -> String {
    let value = value.to_string();
    let path = value
        .strip_prefix("file:///")
        .map(|path| path.replace('/', "\\"))
        .unwrap_or(value);
    path.trim_end_matches(['\\', '/']).to_ascii_lowercase()
}

fn selection_item_name(path: &str) -> &str {
    std::path::Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path)
}

fn find_matching_host_tab(
    shell_windows: &IShellWindows,
    host: HWND,
    location: &BSTR,
) -> Option<(usize, IWebBrowser2)> {
    let expected = normalize_location(location);
    let count = unsafe { shell_windows.Count().ok()? };
    let mut tab_index = 0usize;
    for i in 0..count {
        let Some(wb) = wb_if_top_matches(shell_windows, i, host) else {
            continue;
        };
        tab_index += 1;
        let Ok(current) = (unsafe { wb.LocationURL() }) else {
            continue;
        };
        if normalize_location(&current) != expected {
            continue;
        }
        return Some((tab_index, wb));
    }
    None
}

fn selected_paths(wb: &IWebBrowser2) -> Vec<String> {
    let document = match unsafe { wb.Document() } {
        Ok(document) => document,
        Err(_) => return Vec::new(),
    };
    let view: IShellFolderViewDual = match document.cast() {
        Ok(view) => view,
        Err(_) => return Vec::new(),
    };
    let items: FolderItems = match unsafe { view.SelectedItems() } {
        Ok(items) => items,
        Err(_) => return Vec::new(),
    };
    let count = unsafe { items.Count().unwrap_or(0) };
    (0..count)
        .filter_map(|i| {
            let item = unsafe { items.Item(&VARIANT::from(i)) }.ok()?;
            unsafe { item.Path().ok() }.map(|path| path.to_string())
        })
        .collect()
}

fn restore_selection(wb: &IWebBrowser2, paths: &[String]) {
    if paths.is_empty() {
        return;
    }
    let document = match unsafe { wb.Document() } {
        Ok(document) => document,
        Err(_) => return,
    };
    let view: IShellFolderViewDual = match document.cast() {
        Ok(view) => view,
        Err(_) => return,
    };
    let folder = match unsafe { view.Folder() } {
        Ok(folder) => folder,
        Err(_) => return,
    };
    for (index, path) in paths.iter().enumerate() {
        let name = BSTR::from(selection_item_name(path));
        let item = match unsafe { folder.ParseName(&name) } {
            Ok(item) => item,
            Err(_) => continue,
        };
        let dispatch: IDispatch = match item.cast() {
            Ok(dispatch) => dispatch,
            Err(_) => continue,
        };
        let variant = VARIANT::from(dispatch);
        let mut flags = SVSI_SELECT.0 | SVSI_ENSUREVISIBLE.0;
        if index == 0 {
            flags |= SVSI_DESELECTOTHERS.0;
        }
        let _ = unsafe { view.SelectItem(&variant, flags) };
    }
}

#[cfg(test)]
mod tests {
    use super::{normalize_location, selection_item_name};
    use windows::core::BSTR;

    #[test]
    fn normalizes_file_urls_and_trailing_separators() {
        assert_eq!(
            normalize_location(&BSTR::from("file:///C:/Users/Test/Folder/")),
            "c:\\users\\test\\folder"
        );
        assert_eq!(
            normalize_location(&BSTR::from("C:\\Users\\Test\\Folder")),
            "c:\\users\\test\\folder"
        );
    }

    #[test]
    fn parses_selected_item_name_from_full_path() {
        assert_eq!(
            selection_item_name(r"C:\Users\Test\Folder\item.txt"),
            "item.txt"
        );
        assert_eq!(selection_item_name("virtual-item"), "virtual-item");
    }
}

/// Wrap a windows::core::Error with the name of the step that failed, so the merge-
/// failed log line tells us which COM call returned the generic E_FAIL / RPC error.
fn ctx(e: windows::core::Error, step: &'static str) -> windows::core::Error {
    let msg = format!("[{}] {}", step, e.message());
    windows::core::Error::new(e.code(), msg)
}

/// Pump messages on this STA thread until `flag` becomes true or the timeout expires.
/// Returns whether `flag` was observed true.
///
/// `keepalive_hwnd` is touched each iteration so the cloak safety net doesn't fire
/// while we're waiting for navigation to land.
fn pump_until_navigated(
    flag: &std::rc::Rc<std::cell::Cell<bool>>,
    timeout_ms: u64,
    keepalive_hwnd: HWND,
) -> bool {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while !flag.get() {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        cloak::touch(keepalive_hwnd);
        cloak::sweep_stale(); // see wait_for_new_tab for why
        let remaining_ms = (deadline - now).as_millis().min(50) as u32;
        unsafe {
            // Wait until a message arrives or up to remaining_ms.
            // windows-rs 0.58 signature: phandles: Option<&[HANDLE]>, timeout, wake mask, flags.
            let _ =
                MsgWaitForMultipleObjectsEx(None, remaining_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            // Drain whatever's queued.
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, HWND(std::ptr::null_mut()), 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    flag.get()
}

fn wait_for_new_tab(host: HWND, before: &[HWND], keepalive_hwnd: HWND) -> Option<HWND> {
    let deadline = Instant::now() + Duration::from_millis(WAIT_NEW_TAB_TIMEOUT_MS);
    while Instant::now() < deadline {
        let now = win_util::find_tab_handles(host);
        for t in &now {
            if !before.iter().any(|b| b.0 == t.0) {
                return Some(*t);
            }
        }
        cloak::touch(keepalive_hwnd);
        // Run the safety net from inside the wait: the watchdog's WM_TIMER can't be
        // delivered while we block here, so without this, OTHER queued windows
        // (cloaked at CREATE, waiting their turn) would stay invisible for the whole
        // duration of this wait — the "freeze" the user perceives under load.
        cloak::sweep_stale();
        sleep(Duration::from_millis(WAIT_NEW_TAB_POLL_MS));
    }
    None
}

fn wait_for_wb_for_top_level(
    shell_windows: &IShellWindows,
    top: HWND,
    keepalive_hwnd: HWND,
) -> Option<IWebBrowser2> {
    let deadline = Instant::now() + Duration::from_millis(WAIT_WB_TIMEOUT_MS);
    while Instant::now() < deadline {
        if let Some(wb) = find_first_wb_for_top(shell_windows, top) {
            return Some(wb);
        }
        cloak::touch(keepalive_hwnd);
        cloak::sweep_stale(); // see wait_for_new_tab for why
        sleep(Duration::from_millis(WAIT_WB_POLL_MS));
    }
    None
}

/// Wait until host's IShellWindows entry count exceeds `base_count`, then return the
/// most-recently-added matching entry.
///
/// We do a full host-match scan on every poll. A previous version optimised this by
/// only re-scanning when `Count()` changed — but real logs showed it missing the
/// new entry (likely COM-proxy stale-cache effects, or the increment landing in a
/// window between our polls without us seeing a different value). The full scan is
/// the safe baseline; the 25 ms cadence keeps CPU minimal.
///
/// `keepalive_hwnd` is touched each iteration so cloak::sweep_stale doesn't fire
/// while we're actively polling.
///
/// A final post-deadline check covers entries that registered exactly at the timeout
/// boundary.
fn wait_for_new_host_entry(
    shell_windows: &IShellWindows,
    host: HWND,
    base_count: usize,
    keepalive_hwnd: HWND,
) -> Option<IWebBrowser2> {
    let deadline = Instant::now() + Duration::from_millis(WAIT_WB_TIMEOUT_MS);
    while Instant::now() < deadline {
        if count_entries_for_top(shell_windows, host) > base_count {
            return find_last_wb_for_top(shell_windows, host);
        }
        cloak::touch(keepalive_hwnd);
        cloak::sweep_stale(); // see wait_for_new_tab for why
        sleep(Duration::from_millis(WAIT_WB_POLL_MS));
    }
    if count_entries_for_top(shell_windows, host) > base_count {
        return find_last_wb_for_top(shell_windows, host);
    }
    None
}

fn count_entries_for_top(shell_windows: &IShellWindows, top: HWND) -> usize {
    let count = match unsafe { shell_windows.Count() } {
        Ok(c) => c,
        Err(_) => return 0,
    };
    (0..count)
        .filter(|i| {
            entry_top(shell_windows, *i)
                .map(|t| t.0 == top.0)
                .unwrap_or(false)
        })
        .count()
}

fn find_first_wb_for_top(shell_windows: &IShellWindows, top: HWND) -> Option<IWebBrowser2> {
    let count = unsafe { shell_windows.Count().ok()? };
    (0..count).find_map(|i| wb_if_top_matches(shell_windows, i, top))
}

fn find_last_wb_for_top(shell_windows: &IShellWindows, top: HWND) -> Option<IWebBrowser2> {
    let count = unsafe { shell_windows.Count().ok()? };
    (0..count)
        .rev()
        .find_map(|i| wb_if_top_matches(shell_windows, i, top))
}

fn wb_if_top_matches(
    shell_windows: &IShellWindows,
    index: i32,
    target_top: HWND,
) -> Option<IWebBrowser2> {
    let idx_var = VARIANT::from(index);
    let disp = unsafe { shell_windows.Item(&idx_var) }.ok()?;
    let wb: IWebBrowser2 = disp.cast().ok()?;
    let h_raw = unsafe { wb.HWND() }.ok()?.0;
    let hwnd = HWND(h_raw as *mut std::ffi::c_void);
    let top = win_util::top_level_window(hwnd);
    if top.0 == target_top.0 {
        Some(wb)
    } else {
        None
    }
}

fn entry_top(shell_windows: &IShellWindows, index: i32) -> Option<HWND> {
    let idx_var = VARIANT::from(index);
    let disp = unsafe { shell_windows.Item(&idx_var) }.ok()?;
    let wb: IWebBrowser2 = disp.cast().ok()?;
    let h_raw = unsafe { wb.HWND() }.ok()?.0;
    let hwnd = HWND(h_raw as *mut std::ffi::c_void);
    Some(win_util::top_level_window(hwnd))
}

/// Dumps IShellWindows contents to the log. Only called on failure paths.
fn log_shell_windows_snapshot(shell_windows: &IShellWindows, label: &str) {
    let count = match unsafe { shell_windows.Count() } {
        Ok(c) => c,
        Err(e) => {
            log::write(&format!("snapshot[{}]: Count err: {:?}", label, e));
            return;
        }
    };
    log::write(&format!("snapshot[{}]: count={}", label, count));
    for i in 0..count {
        let desc = match unsafe { shell_windows.Item(&VARIANT::from(i)) } {
            Ok(disp) => match disp.cast::<IWebBrowser2>() {
                Ok(wb) => match unsafe { wb.HWND() } {
                    Ok(h) => {
                        let hwnd = HWND(h.0 as *mut std::ffi::c_void);
                        let top = win_util::top_level_window(hwnd);
                        let cls = win_util::get_window_class(hwnd).unwrap_or_default();
                        format!("hwnd={:?}({}) top={:?}", hwnd.0, cls, top.0)
                    }
                    Err(e) => format!("(HWND err {:?})", e),
                },
                Err(_) => "(not IWebBrowser2)".into(),
            },
            Err(e) => format!("(Item err {:?})", e),
        };
        log::write(&format!("  [{}] {}", i, desc));
    }
}
