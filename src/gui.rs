#![allow(unsafe_op_in_unsafe_fn)]

//! The application window, written the standard Win32 way.
//!
//! The skeleton follows Microsoft's "Create a window" sample and the
//! per-monitor DPI guidance for `WM_DPICHANGED`:
//!
//! * one window class per window, registered once;
//! * `WS_OVERLAPPEDWINDOW` only - no hand-made style combinations;
//! * the client size is converted to a window size with `AdjustWindowRect`;
//! * every coordinate is `MulDiv(value, dpi, 96)`, where the dpi comes from
//!   `GetDpiForWindow`, and `WM_DPICHANGED` rebuilds the fonts and the child
//!   controls at the new scale.

use std::sync::atomic::{AtomicI32, AtomicIsize, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, GetStockObject, SetBkMode, UpdateWindow, HDC, HFONT, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
    DEFAULT_CHARSET, FF_SWISS, FW_NORMAL, OUT_DEFAULT_PRECIS, TRANSPARENT, WHITE_BRUSH,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CallNextHookEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
    DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, GetWindowLongPtrW,
    KBDLLHOOKSTRUCT, LoadCursorW, LoadIconW, MessageBoxW, PostQuitMessage, RegisterClassW,
    SendMessageW, SetForegroundWindow, SetTimer, SetWindowLongPtrW, SetWindowPos, SetWindowsHookExW,
    SetWindowTextW, ShowWindow, TrackPopupMenu, TranslateMessage,
    AdjustWindowRect, BM_GETCHECK, BM_SETCHECK, CB_ADDSTRING, CB_GETCURSEL, CB_RESETCONTENT,
    CB_SETCURSEL, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, GWLP_USERDATA, HMENU, IDC_ARROW,
    IDI_APPLICATION, MB_ICONERROR, MB_OK, MF_SEPARATOR, MF_STRING, MSG, SC_MINIMIZE, SW_HIDE,
    SW_SHOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, TPM_RIGHTBUTTON, WH_KEYBOARD_LL, WM_APP,
    WM_CLOSE, WM_COMMAND, WM_CTLCOLORSTATIC, WM_DESTROY, WM_ENDSESSION, WM_GETMINMAXINFO,
    WM_KEYDOWN, WM_QUERYENDSESSION, WM_SETFONT, WM_SYSCOMMAND, WM_SYSKEYDOWN, WM_TIMER, WNDCLASSW,
    WS_CHILD, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

#[link(name = "user32")]
unsafe extern "system" {
    fn GetDpiForWindow(hwnd: HWND) -> u32;
}

use crate::driver::Driver;
use crate::error::Result;
use crate::redirect::Engine;

/// Written by build.rs as resource id 1.
const ICON_RESOURCE: usize = 1;

const WM_TRAY: u32 = WM_APP + 1;
const WM_DPICHANGED: u32 = 0x02E0;
const TIMER_STATUS: usize = 1;

const CMD_TOGGLE: usize = 2002;
const CMD_MAP: usize = 2004;
const CMD_QUIT: usize = 2005;
const CMD_AUTOSTART: usize = 2007;
const CMD_PROFILE: usize = 2008;

const MAP_SAVE: usize = 3101;
const MAP_CLOSE: usize = 3102;
const MAP_CLEAR_ALL: usize = 3103;
const MAP_DELETE: usize = 3104;
const MAP_ROW0: usize = 3001;
const MAP_CLEAR0: usize = 3200;
const MAP_NAME: usize = 3201;

const ROWS: usize = 8;
const NAMES: [&str; ROWS] = [
    "左 Ctrl", "右 Ctrl", "左 Shift", "右 Shift", "左 Alt", "右 Alt", "左 Win", "反引号 `",
];
const USAGES: [u8; ROWS] = [0xE0, 0xE4, 0xE1, 0xE5, 0xE2, 0xE6, 0xE3, 0x35];
const NATURAL: [u16; ROWS] = [0xA2, 0xA3, 0xA0, 0xA1, 0xA4, 0xA5, 0x5B, 0xC0];

/// Client area of the main window at 96 dpi.
const MAIN_CLIENT: (i32, i32) = (400, 230);
/// Client area of the mapping window at 96 dpi.
const MAP_CLIENT: (i32, i32) = (350, 460);

static ENGINE: OnceLock<Mutex<Option<Engine>>> = OnceLock::new();
static MAIN_WINDOW: AtomicIsize = AtomicIsize::new(0);
static MAP_WINDOW: AtomicIsize = AtomicIsize::new(0);
static MAP_BUTTONS: Mutex<[isize; ROWS]> = Mutex::new([0; ROWS]);
static MAP_VK: Mutex<[u16; ROWS]> = Mutex::new([0; ROWS]);
static CAPTURING: AtomicI32 = AtomicI32::new(-1);

/// The dpi the window is laid out for. Every coordinate is scaled by this.
static DPI: AtomicI32 = AtomicI32::new(96);
static FONT: AtomicIsize = AtomicIsize::new(0);
static FONT_BIG: AtomicIsize = AtomicIsize::new(0);

/// Handles of the controls that have to be rebuilt when the dpi changes.
static MAIN_CHILDREN: Mutex<Vec<isize>> = Mutex::new(Vec::new());
static MAP_CHILDREN: Mutex<Vec<isize>> = Mutex::new(Vec::new());

fn engine_slot() -> &'static Mutex<Option<Engine>> {
    ENGINE.get_or_init(|| Mutex::new(None))
}

/// `MulDiv(value, dpi, 96)` from the DPI guidance, rounded to nearest.
fn px(value: i32) -> i32 {
    let dpi = DPI.load(Ordering::Relaxed);
    (value * dpi + 48) / 96
}

/// The window size that makes the client area `width` x `height`.
fn window_size(width: i32, height: i32) -> (i32, i32) {
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
    };
    // SAFETY: the rectangle is a local copy and the style is a constant.
    unsafe {
        let _ = AdjustWindowRect(&mut rect, WS_OVERLAPPEDWINDOW, false);
    }
    (rect.right - rect.left, rect.bottom - rect.top)
}

unsafe fn ui_font() -> HFONT {
    let cached = FONT.load(Ordering::Relaxed);
    if cached != 0 {
        return HFONT(cached as *mut core::ffi::c_void);
    }
    let face = wide("Microsoft YaHei UI");
    let font = CreateFontW(
        -px(14),
        0,
        0,
        0,
        FW_NORMAL.0 as i32,
        0,
        0,
        0,
        DEFAULT_CHARSET,
        OUT_DEFAULT_PRECIS,
        CLIP_DEFAULT_PRECIS,
        CLEARTYPE_QUALITY,
        FF_SWISS.0 as u32,
        PCWSTR(face.as_ptr()),
    );
    FONT.store(font.0 as isize, Ordering::Relaxed);
    font
}

unsafe fn big_font() -> HFONT {
    let cached = FONT_BIG.load(Ordering::Relaxed);
    if cached != 0 {
        return HFONT(cached as *mut core::ffi::c_void);
    }
    let face = wide("Microsoft YaHei UI");
    let font = CreateFontW(
        -px(18),
        0,
        0,
        0,
        FW_NORMAL.0 as i32,
        0,
        0,
        0,
        DEFAULT_CHARSET,
        OUT_DEFAULT_PRECIS,
        CLIP_DEFAULT_PRECIS,
        CLEARTYPE_QUALITY,
        FF_SWISS.0 as u32,
        PCWSTR(face.as_ptr()),
    );
    FONT_BIG.store(font.0 as isize, Ordering::Relaxed);
    font
}

unsafe fn apply_font(control: HWND, font: HFONT) {
    let _ = SendMessageW(
        control,
        WM_SETFONT,
        Some(WPARAM(font.0 as usize)),
        Some(LPARAM(1)),
    );
}

/// Runs the whole application: driver, engine, window, tray.
pub fn run() -> Result<()> {
    if !claim_single() {
        unsafe { focus_existing() };
        return Ok(());
    }
    crate::redirect::remap::migrate_legacy();
    ensure_start_menu_shortcut();

    let driver = Driver::connect(&mut |_step| {})?;
    let driver = std::sync::Arc::new(driver);
    // A previous run may have been killed while a key was down; an empty report
    // releases it and presses nothing.
    let _ = driver.release_keyboard_waiting();
    let engine = Engine::install(std::sync::Arc::clone(&driver))?;
    engine.set_keyboard(true);
    *engine_slot().lock().unwrap_or_else(|p| p.into_inner()) = Some(engine);

    // SAFETY: the low-level hook is installed once for the life of the process.
    unsafe {
        let _ = SetWindowsHookExW(WH_KEYBOARD_LL, Some(capture_proc), None, 0);
        message_loop()
    };
    Ok(())
}

unsafe fn message_loop() {
    let instance = GetModuleHandleW(None).unwrap_or_default();
    register_classes(instance.into());

    let window = create_main_window(instance.into());
    if window.is_invalid() {
        error_box("无法创建主窗口。");
        return;
    }

    let mut message = MSG::default();
    while GetMessageW(&mut message, None, 0, 0).as_bool() {
        let _ = TranslateMessage(&message);
        DispatchMessageW(&message);
    }
}

unsafe fn register_classes(instance: windows::Win32::Foundation::HINSTANCE) {
    let cursor = LoadCursorW(None, IDC_ARROW).unwrap_or_default();
    let icon = LoadIconW(Some(instance), PCWSTR(ICON_RESOURCE as *const u16)).unwrap_or_default();

    let main = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(window_proc),
        hInstance: instance,
        hIcon: icon,
        hCursor: cursor,
        // The system colour brush convention from the standard sample.
        hbrBackground: windows::Win32::Graphics::Gdi::HBRUSH((5 + 1) as *mut core::ffi::c_void),
        lpszClassName: w!("InputRedirectWindow"),
        ..Default::default()
    };
    RegisterClassW(&main);

    let mapping = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(map_proc),
        hInstance: instance,
        hIcon: icon,
        hCursor: cursor,
        hbrBackground: windows::Win32::Graphics::Gdi::HBRUSH((5 + 1) as *mut core::ffi::c_void),
        lpszClassName: w!("InputRedirectMap"),
        ..Default::default()
    };
    RegisterClassW(&mapping);
}

unsafe fn create_main_window(instance: windows::Win32::Foundation::HINSTANCE) -> HWND {
    let title = wide("inputRedirect");
    let dpi = DPI.load(Ordering::Relaxed);

    let (width, height) = window_size(px(MAIN_CLIENT.0), px(MAIN_CLIENT.1));

    let window = CreateWindowExW(
        Default::default(),
        w!("InputRedirectWindow"),
        PCWSTR(title.as_ptr()),
        WS_OVERLAPPEDWINDOW | WS_VISIBLE,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        width,
        height,
        None,
        None,
        Some(instance),
        None,
    )
    .unwrap_or_default();

    if window.is_invalid() {
        return window;
    }

    // The window is now on its monitor, so its dpi is known.
    let window_dpi = GetDpiForWindow(window) as i32;
    if window_dpi > 0 && window_dpi != dpi {
        DPI.store(window_dpi, Ordering::Relaxed);
        FONT.store(0, Ordering::Relaxed);
        FONT_BIG.store(0, Ordering::Relaxed);
        let (w, h) = window_size(px(MAIN_CLIENT.0), px(MAIN_CLIENT.1));
        let _ = SetWindowPos(
            window,
            None,
            0,
            0,
            w,
            h,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }

    MAIN_WINDOW.store(window.0 as isize, Ordering::SeqCst);
    let tray = tray_data(window);
    let state = Box::new(WindowState {
        status: HWND::default(),
        tray,
    });
    let state = Box::into_raw(state);
    SetWindowLongPtrW(window, GWLP_USERDATA, state as isize);

    create_main_children(window, state);
    add_tray(&(*state).tray);
    let _ = SetTimer(Some(window), TIMER_STATUS, 1000, None);

    let _ = ShowWindow(window, SW_SHOW);
    let _ = UpdateWindow(window);
    window
}

unsafe fn create_main_children(window: HWND, state: *mut WindowState) {
    let mut children = MAIN_CHILDREN.lock().unwrap_or_else(|p| p.into_inner());
    children.clear();

    let status = child(window, "STATIC", "引擎：运行中", 0, 24, 16, 352, 40);
    apply_font(status, big_font());
    children.push(status.0 as isize);
    (*state).status = status;

    let hint = child(
        window,
        "STATIC",
        "关闭或最小化会隐藏到托盘，右键托盘图标可退出。",
        0,
        24,
        60,
        352,
        28,
    );
    children.push(hint.0 as isize);

    let label = child(window, "STATIC", "键位映射：", 0, 24, 96, 110, 24);
    children.push(label.0 as isize);

    let combo = create_profile_combo(window, 140, 92, 190);
    children.push(combo.0 as isize);

    for (id, text, x, w) in [
        (CMD_TOGGLE, "启动引擎", 24, 110),
        (CMD_MAP, "键盘映射", 144, 110),
        (CMD_QUIT, "退出程序", 264, 110),
    ] {
        let button = child(window, "BUTTON", text, id, x, 128, w, 38);
        children.push(button.0 as isize);
    }

    let autostart = CreateWindowExW(
        Default::default(),
        w!("BUTTON"),
        w!("随电脑启动"),
        WS_CHILD | WS_VISIBLE | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(0x0003),
        px(24),
        px(180),
        px(140),
        px(24),
        Some(window),
        Some(HMENU(CMD_AUTOSTART as *mut core::ffi::c_void)),
        None,
        None,
    )
    .unwrap_or_default();
    apply_font(autostart, ui_font());
    children.push(autostart.0 as isize);

    let checked = autostart_enabled();
    let _ = SendMessageW(
        autostart,
        BM_SETCHECK,
        Some(WPARAM(checked as usize)),
        None,
    );
}

unsafe fn create_map_window(instance: windows::Win32::Foundation::HINSTANCE) -> HWND {
    let title = wide("键盘映射");
    let (width, height) = window_size(px(MAP_CLIENT.0), px(MAP_CLIENT.1));
    let window = CreateWindowExW(
        Default::default(),
        w!("InputRedirectMap"),
        PCWSTR(title.as_ptr()),
        WS_OVERLAPPEDWINDOW | WS_VISIBLE,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        width,
        height,
        None,
        None,
        Some(instance),
        None,
    )
    .unwrap_or_default();
    if window.is_invalid() {
        return window;
    }
    MAP_WINDOW.store(window.0 as isize, Ordering::SeqCst);
    create_map_children(window);
    window
}

unsafe fn create_map_children(window: HWND) {
    let mut children = MAP_CHILDREN.lock().unwrap_or_else(|p| p.into_inner());
    children.clear();

    let name_label = child(window, "STATIC", "名称：", 0, 20, 20, 70, 26);
    children.push(name_label.0 as isize);

    let combo = CreateWindowExW(
        Default::default(),
        w!("COMBOBOX"),
        PCWSTR::null(),
        WS_CHILD
            | WS_VISIBLE
            | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(0x0002 | 0x0040),
        px(96),
        px(16),
        px(180),
        px(220),
        Some(window),
        Some(HMENU(MAP_NAME as *mut core::ffi::c_void)),
        None,
        None,
    )
    .unwrap_or_default();
    apply_font(combo, ui_font());
    children.push(combo.0 as isize);

    let table = load_table();
    {
        let mut slot = MAP_VK.lock().unwrap_or_else(|p| p.into_inner());
        *slot = table;
    }
    let mut buttons = MAP_BUTTONS.lock().unwrap_or_else(|p| p.into_inner());
    for row in 0..ROWS {
        let label = child(
            window,
            "STATIC",
            NAMES[row],
            0,
            20,
            64 + row as i32 * 44,
            100,
            24,
        );
        children.push(label.0 as isize);

        let text = key_name(table[row]);
        let button = child(
            window,
            "BUTTON",
            &text,
            MAP_ROW0 + row,
            124,
            56 + row as i32 * 44,
            150,
            30,
        );
        buttons[row] = button.0 as isize;
        children.push(button.0 as isize);

        let clear = child(
            window,
            "BUTTON",
            "清除",
            MAP_CLEAR0 + row,
            280,
            56 + row as i32 * 44,
            55,
            30,
        );
        children.push(clear.0 as isize);
    }
    drop(buttons);

    for (id, text, x) in [
        (MAP_SAVE, "保存", 20),
        (MAP_DELETE, "删除", 100),
        (MAP_CLEAR_ALL, "清除", 180),
        (MAP_CLOSE, "关闭", 260),
    ] {
        let button = child(window, "BUTTON", text, id, x, 410, 70, 32);
        children.push(button.0 as isize);
    }

    fill_name_combo(combo);
}

unsafe fn child(
    parent: HWND,
    class: &str,
    text: &str,
    id: usize,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
) -> HWND {
    let class = wide(class);
    let text = wide(text);
    let control = CreateWindowExW(
        Default::default(),
        PCWSTR(class.as_ptr()),
        PCWSTR(text.as_ptr()),
        WS_CHILD | WS_VISIBLE,
        px(x),
        px(y),
        px(w),
        px(h),
        Some(parent),
        Some(HMENU(id as *mut core::ffi::c_void)),
        None,
        None,
    )
    .unwrap_or_default();
    apply_font(control, ui_font());
    control
}

fn tray_data(window: HWND) -> NOTIFYICONDATAW {
    let mut data = NOTIFYICONDATAW::default();
    data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = window;
    data.uID = 1;
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    data.uCallbackMessage = WM_TRAY;
    let mut tip = [0u16; 128];
    for (slot, ch) in tip.iter_mut().zip("inputRedirect".encode_utf16()) {
        *slot = ch;
    }
    data.szTip = tip;
    data
}

unsafe fn add_tray(data: &NOTIFYICONDATAW) {
    let instance = GetModuleHandleW(None).unwrap_or_default();
    let mut data = *data;
    data.hIcon = LoadIconW(Some(instance.into()), PCWSTR(ICON_RESOURCE as *const u16))
        .unwrap_or_else(|_| LoadIconW(None, IDI_APPLICATION).unwrap_or_default());
    let _ = Shell_NotifyIconW(NIM_ADD, &data);
}

struct WindowState {
    status: HWND,
    tray: NOTIFYICONDATAW,
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_CTLCOLORSTATIC => {
            let _ = SetBkMode(HDC(wparam.0 as *mut core::ffi::c_void), TRANSPARENT);
            return LRESULT(GetStockObject(WHITE_BRUSH).0 as isize);
        }
        WM_GETMINMAXINFO => {
            let info = &mut *(lparam.0 as *mut windows::Win32::UI::WindowsAndMessaging::MINMAXINFO);
            let (width, height) = window_size(px(MAIN_CLIENT.0), px(MAIN_CLIENT.1));
            info.ptMinTrackSize.x = width;
            info.ptMinTrackSize.y = height;
            LRESULT(0)
        }
        WM_DPICHANGED => {
            // The guidance: take the new dpi, rebuild the dpi dependent fonts and
            // resources, then resize to the rectangle Windows suggests.
            let dpi = (wparam.0 >> 16) as i32;
            if dpi > 0 {
                DPI.store(dpi, Ordering::Relaxed);
            }
            FONT.store(0, Ordering::Relaxed);
            FONT_BIG.store(0, Ordering::Relaxed);
            rebuild_main_children(window);
            let suggested = &*(lparam.0 as *const RECT);
            let _ = SetWindowPos(
                window,
                None,
                suggested.left,
                suggested.top,
                suggested.right - suggested.left,
                suggested.bottom - suggested.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_STATUS => {
            let state = GetWindowLongPtrW(window, GWLP_USERDATA) as *mut WindowState;
            if !state.is_null() && !(*state).status.is_invalid() {
                let text = wide(&status_text());
                let _ = SetWindowTextW((*state).status, PCWSTR(text.as_ptr()));
                let label = wide(if engine_running() { "停止引擎" } else { "启动引擎" });
                if let Ok(button) =
                    windows::Win32::UI::WindowsAndMessaging::GetDlgItem(Some(window), CMD_TOGGLE as i32)
                {
                    let _ = SetWindowTextW(button, PCWSTR(label.as_ptr()));
                }
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            match wparam.0 & 0xFFFF {
                CMD_TOGGLE => toggle_keyboard(),
                CMD_MAP => show_mapping(),
                CMD_QUIT => {
                    let _ = DestroyWindow(window);
                }
                CMD_PROFILE => {
                    if (wparam.0 >> 16) == 1 {
                        select_profile(window);
                    }
                }
                CMD_AUTOSTART => {
                    if let Ok(control) = windows::Win32::UI::WindowsAndMessaging::GetDlgItem(
                        Some(window),
                        CMD_AUTOSTART as i32,
                    ) {
                        let state = SendMessageW(control, BM_GETCHECK, None, None).0 as usize;
                        set_autostart(state == 1);
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_TRAY => {
            let event = lparam.0 as u32;
            if event == windows::Win32::UI::WindowsAndMessaging::WM_RBUTTONUP {
                show_tray_menu(window);
            } else if event == windows::Win32::UI::WindowsAndMessaging::WM_LBUTTONDBLCLK {
                let _ = ShowWindow(window, SW_SHOW);
                let _ = SetForegroundWindow(window);
            }
            LRESULT(0)
        }
        WM_QUERYENDSESSION => LRESULT(1),
        WM_ENDSESSION => {
            if let Some(engine) = engine_slot()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_ref()
            {
                engine.set_keyboard(false);
            }
            LRESULT(0)
        }
        WM_SYSCOMMAND if (wparam.0 & 0xFFF0) == SC_MINIMIZE as usize => {
            let _ = ShowWindow(window, SW_HIDE);
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = ShowWindow(window, SW_HIDE);
            LRESULT(0)
        }
        WM_DESTROY => {
            let state = GetWindowLongPtrW(window, GWLP_USERDATA) as *mut WindowState;
            if !state.is_null() {
                let _ = Shell_NotifyIconW(NIM_DELETE, &(*state).tray);
                drop(Box::from_raw(state));
            }
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(window, message, wparam, lparam),
    }
}

unsafe fn rebuild_main_children(window: HWND) {
    {
        let children = MAIN_CHILDREN.lock().unwrap_or_else(|p| p.into_inner());
        for handle in children.iter() {
            let _ = DestroyWindow(HWND(*handle as *mut core::ffi::c_void));
        }
    }
    let state = GetWindowLongPtrW(window, GWLP_USERDATA) as *mut WindowState;
    create_main_children(window, state);
}

unsafe fn show_tray_menu(window: HWND) {
    let Ok(menu) = CreatePopupMenu() else {
        return;
    };
    let _ = AppendMenuW(menu, MF_STRING, CMD_MAP, w!("键盘映射"));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(menu, MF_STRING, CMD_TOGGLE, w!("启动 / 停止引擎"));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(menu, MF_STRING, CMD_QUIT, w!("退出"));

    let mut point = POINT::default();
    let _ = GetCursorPos(&mut point);
    let _ = SetForegroundWindow(window);
    let chosen = TrackPopupMenu(menu, TPM_RIGHTBUTTON, point.x, point.y, Some(0), window, None);
    let _ = DestroyMenu(menu);

    match chosen.0 as usize {
        CMD_TOGGLE => toggle_keyboard(),
        CMD_MAP => show_mapping(),
        CMD_QUIT => {
            let _ = DestroyWindow(window);
        }
        _ => {}
    }
}

fn engine_running() -> bool {
    engine_slot()
        .lock()
        .map(|slot| slot.as_ref().is_some_and(Engine::is_keyboard_enabled))
        .unwrap_or(false)
}

fn toggle_keyboard() {
    set_keyboard(!engine_running());
}

fn set_keyboard(enabled: bool) {
    if let Some(engine) = engine_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
    {
        engine.set_keyboard(enabled);
    }
}

fn status_text() -> String {
    if engine_running() {
        "引擎：运行中".to_owned()
    } else {
        "引擎：已停止".to_owned()
    }
}

// ---------------------------------------------------------------- profiles ---

fn profile_combo() -> Option<HWND> {
    let main = MAIN_WINDOW.load(Ordering::SeqCst);
    if main == 0 {
        return None;
    }
    // SAFETY: the handle belongs to the main window, alive for the process.
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetDlgItem(
            Some(HWND(main as *mut core::ffi::c_void)),
            CMD_PROFILE as i32,
        )
        .ok()
    }
}

unsafe fn create_profile_combo(parent: HWND, x: i32, y: i32, width: i32) -> HWND {
    let combo = CreateWindowExW(
        Default::default(),
        w!("COMBOBOX"),
        PCWSTR::null(),
        WS_CHILD
            | WS_VISIBLE
            | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(0x0003),
        px(x),
        px(y),
        px(width),
        px(200),
        Some(parent),
        Some(HMENU(CMD_PROFILE as *mut core::ffi::c_void)),
        None,
        None,
    )
    .unwrap_or_default();
    apply_font(combo, ui_font());
    refresh_profiles(combo);
    combo
}

unsafe fn refresh_profiles(combo: HWND) {
    if combo.is_invalid() {
        return;
    }
    let _ = SendMessageW(combo, CB_RESETCONTENT, None, None);
    let none = wide(crate::redirect::remap::NONE);
    let _ = SendMessageW(
        combo,
        CB_ADDSTRING,
        None,
        Some(LPARAM(none.as_ptr() as isize)),
    );
    let active = crate::redirect::remap::active();
    let mut selected = 0usize;
    for (index, name) in crate::redirect::remap::list().iter().enumerate() {
        let text = wide(name);
        let _ = SendMessageW(
            combo,
            CB_ADDSTRING,
            None,
            Some(LPARAM(text.as_ptr() as isize)),
        );
        if *name == active {
            selected = index + 1;
        }
    }
    let _ = SendMessageW(combo, CB_SETCURSEL, Some(WPARAM(selected)), None);
}

unsafe fn select_profile(window: HWND) {
    let Some(combo) = profile_combo() else {
        return;
    };
    let _ = window;
    let index = SendMessageW(combo, CB_GETCURSEL, None, None).0 as usize;
    let name = if index == 0 {
        crate::redirect::remap::NONE.to_owned()
    } else {
        crate::redirect::remap::list()
            .get(index - 1)
            .cloned()
            .unwrap_or_else(|| crate::redirect::remap::NONE.to_owned())
    };
    crate::redirect::remap::set_active(&name);
}

// ---------------------------------------------------------------- mapping ---

unsafe fn show_mapping() {
    let existing = HWND(MAP_WINDOW.load(Ordering::SeqCst) as *mut core::ffi::c_void);
    if !existing.is_invalid() {
        let _ = ShowWindow(existing, SW_SHOW);
        let _ = SetForegroundWindow(existing);
        return;
    }
    let instance = GetModuleHandleW(None).unwrap_or_default();
    _ = create_map_window(instance.into());
}

fn key_name(vk: u16) -> String {
    match vk {
        0 => "未绑定".to_owned(),
        0xA0 => "左 Shift".to_owned(),
        0xA1 => "右 Shift".to_owned(),
        0xA2 => "左 Ctrl".to_owned(),
        0xA3 => "右 Ctrl".to_owned(),
        0xA4 => "左 Alt".to_owned(),
        0xA5 => "右 Alt".to_owned(),
        0x5B => "左 Win".to_owned(),
        0x5C => "右 Win".to_owned(),
        0xC0 => "反引号 `".to_owned(),
        other => format!("VK 0x{other:02X}"),
    }
}

fn load_table() -> [u16; ROWS] {
    table_for(&crate::redirect::remap::active())
}

fn table_for(name: &str) -> [u16; ROWS] {
    let mut table = [0u16; ROWS];
    if name.is_empty() || name == crate::redirect::remap::NONE {
        return table;
    }
    for (vk, usage) in crate::redirect::remap::load(name) {
        if let Some(row) = USAGES.iter().position(|candidate| *candidate == usage) {
            table[row] = vk;
        }
    }
    table
}

fn show_rows(table: [u16; ROWS]) {
    {
        let mut slot = MAP_VK.lock().unwrap_or_else(|p| p.into_inner());
        *slot = table;
    }
    let buttons = MAP_BUTTONS.lock().unwrap_or_else(|p| p.into_inner());
    for row in 0..ROWS {
        let text = wide(&key_name(table[row]));
        unsafe {
            let _ = SetWindowTextW(
                HWND(buttons[row] as *mut core::ffi::c_void),
                PCWSTR(text.as_ptr()),
            );
        }
    }
}

unsafe fn fill_name_combo(combo: HWND) {
    if combo.is_invalid() {
        return;
    }
    let _ = SendMessageW(combo, CB_RESETCONTENT, None, None);
    let active = crate::redirect::remap::active();
    let mut selected: isize = -1;
    for (index, name) in crate::redirect::remap::list().iter().enumerate() {
        let text = wide(name);
        let _ = SendMessageW(
            combo,
            CB_ADDSTRING,
            None,
            Some(LPARAM(text.as_ptr() as isize)),
        );
        if *name == active {
            selected = index as isize;
        }
    }
    if selected >= 0 {
        let _ = SendMessageW(
            combo,
            CB_SETCURSEL,
            Some(WPARAM(selected as usize)),
            None,
        );
    }
}

fn clear_row(row: usize) {
    {
        let mut slot = MAP_VK.lock().unwrap_or_else(|p| p.into_inner());
        slot[row] = 0;
    }
    let text = wide("未绑定");
    let buttons = MAP_BUTTONS.lock().unwrap_or_else(|p| p.into_inner());
    unsafe {
        let _ = SetWindowTextW(
            HWND(buttons[row] as *mut core::ffi::c_void),
            PCWSTR(text.as_ptr()),
        );
    }
}

fn save_table() {
    let window = HWND(MAP_WINDOW.load(Ordering::SeqCst) as *mut core::ffi::c_void);
    let name = if window.is_invalid() {
        String::new()
    } else {
        unsafe { control_text(window, MAP_NAME) }
    };
    if name.is_empty() || name == crate::redirect::remap::NONE {
        error_box("请先填写映射名称，再保存。");
        return;
    }
    let table = *MAP_VK.lock().unwrap_or_else(|p| p.into_inner());
    let mut rows: Vec<(u16, u8)> = Vec::new();
    for row in 0..ROWS {
        if table[row] != 0 && table[row] != NATURAL[row] {
            rows.push((table[row], USAGES[row]));
        }
    }
    match crate::redirect::remap::save(&name, &rows) {
        Ok(()) => {
            crate::redirect::remap::set_active(&name);
            unsafe {
                if let Some(combo) = profile_combo() {
                    refresh_profiles(combo);
                }
                let window = HWND(MAP_WINDOW.load(Ordering::SeqCst) as *mut core::ffi::c_void);
                if let Ok(combo) =
                    windows::Win32::UI::WindowsAndMessaging::GetDlgItem(Some(window), MAP_NAME as i32)
                {
                    fill_name_combo(combo);
                }
            }
        }
        Err(error) => error_box(&format!("保存失败：{error}")),
    }
}

fn delete_profile() {
    let window = HWND(MAP_WINDOW.load(Ordering::SeqCst) as *mut core::ffi::c_void);
    if window.is_invalid() {
        return;
    }
    let name = unsafe { control_text(window, MAP_NAME) };
    if name.is_empty() {
        return;
    }
    match crate::redirect::remap::delete(&name) {
        Ok(()) => {
            if crate::redirect::remap::active() == name {
                crate::redirect::remap::set_active(crate::redirect::remap::NONE);
            }
            unsafe {
                if let Some(combo) = profile_combo() {
                    refresh_profiles(combo);
                }
                if let Ok(combo) =
                    windows::Win32::UI::WindowsAndMessaging::GetDlgItem(Some(window), MAP_NAME as i32)
                {
                    fill_name_combo(combo);
                    let empty = wide("");
                    let _ = SetWindowTextW(combo, PCWSTR(empty.as_ptr()));
                }
            }
            show_rows(table_for(""));
        }
        Err(error) => error_box(&format!("删除失败：{error}")),
    }
}

unsafe fn control_text(parent: HWND, id: usize) -> String {
    let Ok(control) =
        windows::Win32::UI::WindowsAndMessaging::GetDlgItem(Some(parent), id as i32)
    else {
        return String::new();
    };
    let mut buffer = [0u16; 128];
    let len = windows::Win32::UI::WindowsAndMessaging::GetWindowTextW(control, &mut buffer);
    let len = len.max(0) as usize;
    String::from_utf16_lossy(&buffer[..len]).trim().to_owned()
}

unsafe extern "system" fn capture_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && (wparam.0 == WM_KEYDOWN as usize || wparam.0 == WM_SYSKEYDOWN as usize) {
        let row = CAPTURING.load(Ordering::SeqCst);
        if row >= 0 {
            let info = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            let row = row as usize;
            {
                let mut slot = MAP_VK.lock().unwrap_or_else(|p| p.into_inner());
                slot[row] = info.vkCode as u16;
            }
            let text = wide(&key_name(info.vkCode as u16));
            let buttons = MAP_BUTTONS.lock().unwrap_or_else(|p| p.into_inner());
            let _ = SetWindowTextW(
                HWND(buttons[row] as *mut core::ffi::c_void),
                PCWSTR(text.as_ptr()),
            );
            CAPTURING.store(-1, Ordering::SeqCst);
            return LRESULT(1);
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

unsafe extern "system" fn map_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_CTLCOLORSTATIC => {
            let _ = SetBkMode(HDC(wparam.0 as *mut core::ffi::c_void), TRANSPARENT);
            return LRESULT(GetStockObject(WHITE_BRUSH).0 as isize);
        }
        WM_GETMINMAXINFO => {
            let info = &mut *(lparam.0 as *mut windows::Win32::UI::WindowsAndMessaging::MINMAXINFO);
            let (width, height) = window_size(px(MAP_CLIENT.0), px(MAP_CLIENT.1));
            info.ptMinTrackSize.x = width;
            info.ptMinTrackSize.y = height;
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let _ = DestroyWindow(window);
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            if (MAP_ROW0..MAP_ROW0 + ROWS).contains(&id) {
                CAPTURING.store((id - MAP_ROW0) as i32, Ordering::SeqCst);
            } else if (MAP_CLEAR0..MAP_CLEAR0 + ROWS).contains(&id) {
                clear_row(id - MAP_CLEAR0);
            } else if id == MAP_CLEAR_ALL {
                for row in 0..ROWS {
                    clear_row(row);
                }
            } else if id == MAP_NAME {
                if (wparam.0 >> 16) == 1 {
                    let name = control_text(window, MAP_NAME);
                    show_rows(table_for(&name));
                }
            } else if id == MAP_DELETE {
                delete_profile();
            } else if id == MAP_SAVE {
                save_table();
            } else if id == MAP_CLOSE {
                let _ = DestroyWindow(window);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(window);
            LRESULT(0)
        }
        WM_DESTROY => {
            MAP_WINDOW.store(0, Ordering::SeqCst);
            if let Ok(mut children) = MAP_CHILDREN.lock() {
                children.clear();
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(window, message, wparam, lparam),
    }
}

// ------------------------------------------------------------------ system ---

/// One copy of the program at a time.
fn claim_single() -> bool {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;
    // SAFETY: the handle is intentionally kept for the life of the process.
    unsafe {
        let Ok(handle) = CreateMutexW(None, true, &HSTRING::from("Global\\InputRedirect.UI")) else {
            return true;
        };
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return false;
        }
        // The handle is intentionally never closed: it is the single-instance
        // claim and must live as long as the process.
        let _ = handle;
    }
    true
}

unsafe fn focus_existing() {
    use windows::Win32::UI::WindowsAndMessaging::FindWindowW;
    if let Ok(window) = FindWindowW(w!("InputRedirectWindow"), PCWSTR::null()) {
        if !window.is_invalid() {
            let _ = ShowWindow(window, SW_SHOW);
            let _ = SetForegroundWindow(window);
        }
    }
}

fn run_hidden(program: &str, args: &[&str]) -> bool {
    use std::os::windows::process::CommandExt;
    std::process::Command::new(program)
        .args(args)
        .creation_flags(0x0800_0000)
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

const AUTOSTART_TASK: &str = "inputRedirect";

fn autostart_enabled() -> bool {
    run_hidden("schtasks", &["/Query", "/TN", AUTOSTART_TASK])
}

fn set_autostart(enabled: bool) {
    if enabled {
        let exe = std::env::current_exe().unwrap_or_default();
        let target = format!("\"{}\" --tray", exe.display());
        run_hidden(
            "schtasks",
            &[
                "/Create",
                "/TN",
                AUTOSTART_TASK,
                "/TR",
                &target,
                "/SC",
                "ONLOGON",
                "/RL",
                "HIGHEST",
                "/F",
            ],
        );
    } else {
        run_hidden("schtasks", &["/Delete", "/TN", AUTOSTART_TASK, "/F"]);
    }
}

fn ensure_start_menu_shortcut() {
    let Ok(appdata) = std::env::var("APPDATA") else {
        return;
    };
    let link = std::path::Path::new(&appdata)
        .join("Microsoft\\Windows\\Start Menu\\Programs\\inputRedirect.lnk");
    if link.exists() {
        return;
    }
    let exe = std::env::current_exe().unwrap_or_default();
    let script = format!(
        "$s=(New-Object -ComObject WScript.Shell).CreateShortcut('{}');$s.TargetPath='{}';$s.WorkingDirectory='{}';$s.Save()",
        link.display(),
        exe.display(),
        exe.parent().map(|dir| dir.display().to_string()).unwrap_or_default()
    );
    run_hidden(
        "powershell",
        &["-NoProfile", "-WindowStyle", "Hidden", "-Command", &script],
    );
}

pub fn error_box(message: &str) {
    let text = wide(message);
    let title = wide("inputRedirect");
    unsafe {
        let _ = MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
}

pub fn start_log(message: &str) {
    use std::io::Write;
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(std::env::temp_dir().join("inputredirect-start.log"))
    {
        let _ = writeln!(file, "{message}");
    }
}

/// Asks Windows to start this program again, elevated.
pub fn relaunch_elevated() {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    unsafe {
        let exe = std::env::current_exe().unwrap_or_default();
        let file = wide(&exe.to_string_lossy());
        let parameters = wide("--tray");
        let operation = wide("runas");
        let _ = ShellExecuteW(
            None,
            PCWSTR(operation.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR(parameters.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}
