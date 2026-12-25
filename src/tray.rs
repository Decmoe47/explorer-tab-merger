use std::env;

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::HMENU;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::{autostart, settings};

const WM_TRAY: u32 = WM_APP + 1;
const ID_AUTO: usize = 1001;
const ID_REUSE: usize = 1002;
const ID_STARTUP: usize = 1003;
const ID_EXIT: usize = 1004;
const TRAY_ID: u32 = 1;

pub struct Tray {
    hwnd: HWND,
}

impl Tray {
    pub fn create() -> Option<Self> {
        unsafe {
            let instance = GetModuleHandleW(PCWSTR::null()).ok()?;
            let class = HSTRING::from("ExplorerTabMergerTray");
            let wc = WNDCLASSW {
                hInstance: instance.into(),
                lpszClassName: PCWSTR(class.as_ptr()),
                lpfnWndProc: Some(window_proc),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class.as_ptr()),
                PCWSTR(class.as_ptr()),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                HMENU::default(),
                instance,
                None,
            )
            .ok()?;
            let icon = LoadIconW(None, IDI_APPLICATION).ok()?;
            let mut data = icon_data(hwnd, icon);
            if !Shell_NotifyIconW(NIM_ADD, &data).as_bool() {
                return None;
            }
            data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
            let _ = Shell_NotifyIconW(NIM_ADD, &data);
            Some(Self { hwnd })
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        unsafe {
            let icon = LoadIconW(None, IDI_APPLICATION).unwrap_or_default();
            let data = icon_data(self.hwnd, icon);
            let _ = Shell_NotifyIconW(NIM_DELETE, &data);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

unsafe fn icon_data(hwnd: HWND, icon: HICON) -> NOTIFYICONDATAW {
    let mut data = NOTIFYICONDATAW::default();
    data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = hwnd;
    data.uID = TRAY_ID;
    data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    data.uCallbackMessage = WM_TRAY;
    data.hIcon = icon;
    let tip: Vec<u16> = "Explorer Tab Merger\0".encode_utf16().collect();
    data.szTip[..tip.len()].copy_from_slice(std::slice::from_raw_parts(tip.as_ptr(), tip.len()));
    data
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_TRAY && lparam.0 as u32 == WM_RBUTTONUP {
        show_menu(hwnd);
        return LRESULT(0);
    }
    if message == WM_COMMAND {
        match wparam.0 & 0xffff {
            ID_AUTO => toggle(settings::AUTO_MERGE),
            ID_REUSE => toggle(settings::REUSE_DIRECTORY),
            ID_STARTUP => toggle_startup(),
            ID_EXIT => PostQuitMessage(0),
            _ => {}
        }
        return LRESULT(0);
    }
    DefWindowProcW(hwnd, message, wparam, lparam)
}

unsafe fn toggle(name: &str) {
    let _ = settings::set(name, !settings::get(name, true));
}

unsafe fn toggle_startup() {
    let enabled = settings::get("Autostart", true);
    let _ = settings::set("Autostart", !enabled);
    if let Ok(exe) = env::current_exe() {
        let _ = if enabled {
            autostart::delete_value(
                r"Software\Microsoft\Windows\CurrentVersion\Run",
                "ExplorerTabMerger",
            )
        } else {
            autostart::ensure_run(&exe)
        };
    }
}

unsafe fn show_menu(hwnd: HWND) {
    let menu = CreatePopupMenu().ok();
    let Some(menu) = menu else { return };
    let auto = settings::get(settings::AUTO_MERGE, true);
    let reuse = settings::get(settings::REUSE_DIRECTORY, true);
    let startup = settings::get("Autostart", true);
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        ID_AUTO,
        PCWSTR(HSTRING::from("启用自动合并").as_ptr()),
    );
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        ID_REUSE,
        PCWSTR(HSTRING::from("复用相同目录的标签页").as_ptr()),
    );
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        ID_STARTUP,
        PCWSTR(HSTRING::from("开机自启").as_ptr()),
    );
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        ID_EXIT,
        PCWSTR(HSTRING::from("退出").as_ptr()),
    );
    let _ = CheckMenuItem(
        menu,
        ID_AUTO as u32,
        (MF_BYCOMMAND | if auto { MF_CHECKED } else { MF_UNCHECKED }).0,
    );
    let _ = CheckMenuItem(
        menu,
        ID_REUSE as u32,
        (MF_BYCOMMAND | if reuse { MF_CHECKED } else { MF_UNCHECKED }).0,
    );
    let _ = CheckMenuItem(
        menu,
        ID_STARTUP as u32,
        (MF_BYCOMMAND | if startup { MF_CHECKED } else { MF_UNCHECKED }).0,
    );
    let mut point = POINT::default();
    let _ = GetCursorPos(&mut point);
    let _ = SetForegroundWindow(hwnd);
    let _ = TrackPopupMenu(menu, TPM_RIGHTBUTTON, point.x, point.y, 0, hwnd, None);
    let _ = DestroyMenu(menu);
}
