#![allow(unsafe_op_in_unsafe_fn)]

//! The application: engine, window and tray in one process.
//!
//! The engine is installed first, then a window and a tray icon are created on
//! the same thread. Closing or minimising the window hides it; the tray icon is
//! the way back, and quitting from the tray ends the process. The mapping window
//! is a second window of the same process, and it saves `keymap.ini`, which the
//! engine re-reads on the next keystroke.

use std::sync::atomic::{AtomicI32, AtomicIsize, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;

use windows::Win32::Graphics::Gdi::{CreateFontW, GetStockObject, HFONT, HDC, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, FF_SWISS, FW_NORMAL, OUT_DEFAULT_PRECIS, WHITE_BRUSH, SetBkMode, TRANSPARENT};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CallNextHookEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
    DestroyWindow, DispatchMessageW, WM_CTLCOLORSTATIC, GetCursorPos, GetMessageW, GetWindowLongPtrW, KBDLLHOOKSTRUCT,
    LoadIconW, MessageBoxW, PostQuitMessage, RegisterClassW, SetForegroundWindow, SetTimer,
    SetWindowLongPtrW, SetWindowTextW, SetWindowsHookExW, ShowWindow, TrackPopupMenu, SendMessageW,
    TranslateMessage, UnhookWindowsHookEx, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, GWLP_USERDATA,
    HMENU, IDI_APPLICATION, MB_ICONERROR, MB_OK, MSG, WM_SETFONT, MF_SEPARATOR, MF_STRING, SC_MINIMIZE, SW_HIDE, SW_SHOW,
    TPM_RIGHTBUTTON, WH_KEYBOARD_LL, WM_APP, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_KEYDOWN,
    WM_SYSCOMMAND, WM_SYSKEYDOWN, WM_TIMER, WNDCLASSW, WS_CHILD, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

use crate::driver::Driver;
use crate::error::Result;
use crate::redirect::Engine;

const WM_TRAY: u32 = WM_APP + 1;
const TIMER_STATUS: usize = 1;

const CMD_TOGGLE: usize = 2002;
const CMD_MAP: usize = 2004;
const CMD_AUTOSTART: usize = 2007;
const CMD_PROFILE: usize = 2008;
const CMD_DRIVER: usize = 2006;
const CMD_QUIT: usize = 2005;

const MAP_SAVE: usize = 3101;
const MAP_CLOSE: usize = 3102;
const MAP_DELETE: usize = 3104;
const MAP_NAME: usize = 3201;
const MAP_ROW0: usize = 3001;
const MAP_CLEAR0: usize = 3200;
const MAP_CLEAR_ALL: usize = 3103;

const ROWS: usize = 8;
const NAMES: [&str; ROWS] = [
    "左 Ctrl", "右 Ctrl", "左 Shift", "右 Shift", "左 Alt", "右 Alt", "左 Win", "反引号 `",
];
const USAGES: [u8; ROWS] = [0xE0, 0xE4, 0xE1, 0xE5, 0xE2, 0xE6, 0xE3, 0x35];

/// The key Windows already reports for each of those usages. A row that maps
/// a key onto itself is left out of the file: it would send the key through the
/// virtual device for no gain, and the device does not handle every key.
const NATURAL: [u16; ROWS] = [0xA2, 0xA3, 0xA0, 0xA1, 0xA4, 0xA5, 0x5B, 0xC0];

static ENGINE: OnceLock<Mutex<Option<Engine>>> = OnceLock::new();
static MAP_WINDOW: AtomicIsize = AtomicIsize::new(0);
static MAP_BUTTONS: Mutex<[isize; ROWS]> = Mutex::new([0; ROWS]);
static MAP_VK: Mutex<[u16; ROWS]> = Mutex::new([0; ROWS]);
static CAPTURING: AtomicI32 = AtomicI32::new(-1);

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
fn engine_slot() -> &'static Mutex<Option<Engine>> {
    ENGINE.get_or_init(|| Mutex::new(None))
}

struct WindowState {
    status: HWND,
    tray: NOTIFYICONDATAW,
}

/// One copy of the program at a time: two copies would each install their own
/// hooks and every key would be mapped twice.
fn claim_single() -> bool {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows::Win32::System::Threading::CreateMutexW;
    // SAFETY: the handle is intentionally kept for the life of the process.
    unsafe {
        // A plain user cannot create a Global object, so a failure to create it
        // must not be read as "another copy is running" - that would make a
        // double-click do nothing at all.
        let Ok(handle) = CreateMutexW(None, true, &HSTRING::from("Global\\InputRedirect.UI")) else {
            return true;
        };
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return false;
        }
        std::mem::forget(handle);
    }
    true
}

/// Asks Windows to start this program again, elevated. A plain double-click
/// runs as the user, and the driver cannot be opened from there.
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

/// Brings the window of the copy that is already running to the front.
///
/// Without this a second double-click does nothing at all, which reads as "the
/// program will not start".
unsafe fn focus_existing() {
    use windows::Win32::UI::WindowsAndMessaging::FindWindowW;
    if let Ok(window) = FindWindowW(w!("InputRedirectWindow"), PCWSTR::null()) {
        if !window.is_invalid() {
            let _ = ShowWindow(window, SW_SHOW);
            let _ = SetForegroundWindow(window);
        }
    }
}

/// Runs the whole application: driver, engine, window, tray.
pub fn run() -> Result<()> {
    if !claim_single() {
        return Ok(());
    }
    crate::redirect::remap::migrate_legacy();
    ensure_start_menu_shortcut();
    let driver = Driver::connect(&mut |_step| {})?;
    let driver = std::sync::Arc::new(driver);
    let engine = Engine::install(std::sync::Arc::clone(&driver))?;
    engine.set_keyboard(true);
    *engine_slot().lock().unwrap_or_else(|p| p.into_inner()) = Some(engine);

    unsafe { show() };
    Ok(())
}

unsafe fn show() {
    let instance = GetModuleHandleW(None).unwrap_or_default();

    let class = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(window_proc),
        hInstance: instance.into(),
        hIcon: LoadIconW(Some(instance.into()), PCWSTR(1 as *const u16)).unwrap_or_default(),
        lpszClassName: w!("InputRedirectWindow"),
        hbrBackground: windows::Win32::Graphics::Gdi::HBRUSH((5 + 1) as *mut core::ffi::c_void),
        ..Default::default()
    };
    RegisterClassW(&class);

    let map_class = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(map_proc),
        hInstance: instance.into(),
        hIcon: LoadIconW(Some(instance.into()), PCWSTR(1 as *const u16)).unwrap_or_default(),
        lpszClassName: w!("InputRedirectMap"),
        hbrBackground: windows::Win32::Graphics::Gdi::HBRUSH((5 + 1) as *mut core::ffi::c_void),
        ..Default::default()
    };
    RegisterClassW(&map_class);

    let title = wide("inputRedirect");
    let window = CreateWindowExW(
        Default::default(),
        w!("InputRedirectWindow"),
        PCWSTR(title.as_ptr()),
        WS_OVERLAPPEDWINDOW | WS_VISIBLE,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        outer_size(px(700), px(400)).0,
        outer_size(px(700), px(400)).1,
        None,
        None,
        Some(instance.into()),
        None,
    )
    .unwrap_or_default();

    if window.is_invalid() {
        let code = windows::Win32::Foundation::GetLastError().0;
        let _ = std::fs::write(
            std::env::temp_dir().join("gui-error.txt"),
            format!("main window invalid, GetLastError={code}"),
        );
        return;
    }

    let status = child(window, "STATIC", "引擎：运行中", 0, 32, 24, 620, 50);
    set_font_big(status);
    child(
        window,
        "STATIC",
        "关闭或最小化会隐藏到托盘，右键托盘图标可退出。",
        0,
        32,
        82,
        620,
        40,
    );


    child(window, "STATIC", "键位映射：", 0, 32, 146, 136, 30);
    let profiles = create_profile_combo(window);
    if !profiles.is_invalid() {
        set_font(profiles);
    }

    let autostart = CreateWindowExW(
        Default::default(),
        w!("BUTTON"),
        w!("随电脑启动"),
        WS_CHILD
            | WS_VISIBLE
            | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(0x0003),
        32,
        286,
        240,
        34,
        Some(window),
        Some(HMENU(CMD_AUTOSTART as *mut core::ffi::c_void)),
        None,
        None,
    )
    .unwrap_or_default();
    set_font(autostart);
    let checked = autostart_enabled();
    let _ = SendMessageW(
        autostart,
        windows::Win32::UI::WindowsAndMessaging::BM_SETCHECK,
        Some(WPARAM(checked as usize)),
        None,
    );

    child(window, "BUTTON", "启动引擎", CMD_TOGGLE, 32, 200, 210, 62);
    child(window, "BUTTON", "键盘映射", CMD_MAP, 262, 200, 190, 62);
    child(window, "BUTTON", "退出程序", CMD_QUIT, 472, 200, 190, 62);

    let state = Box::new(WindowState {
        status,
        tray: tray_data(window),
    });
    let state = Box::into_raw(state);
    SetWindowLongPtrW(window, GWLP_USERDATA, state as isize);
    MAIN_WINDOW.store(window.0 as isize, Ordering::SeqCst);

    add_tray(&(*state).tray);
    SetTimer(Some(window), TIMER_STATUS, 1000, None);

    let mut message = MSG::default();
    while GetMessageW(&mut message, None, 0, 0).as_bool() {
        let _ = TranslateMessage(&message);
        DispatchMessageW(&message);
    }

    drop(Box::from_raw(state));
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
    let created = CreateWindowExW(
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
    set_font(created);
    created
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
    let mut data = *data;
    // Resource 1 is the keyboard icon embedded by build.rs.
    let module = GetModuleHandleW(None).unwrap_or_default();
    data.hIcon = LoadIconW(Some(module.into()), PCWSTR(1 as *const u16)).unwrap_or_default();
    let _ = Shell_NotifyIconW(NIM_ADD, &data);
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
        WM_TIMER if wparam.0 == TIMER_STATUS => {
            let state = GetWindowLongPtrW(window, GWLP_USERDATA) as *const WindowState;
            if !state.is_null() {
                let text = wide(&status_text());
                let _ = SetWindowTextW((*state).status, PCWSTR(text.as_ptr()));
                let label = wide(if engine_running() { "停止引擎" } else { "启动引擎" });
                let button = windows::Win32::UI::WindowsAndMessaging::GetDlgItem(Some(window), CMD_TOGGLE as i32);
                if let Ok(button) = button {
                    let _ = SetWindowTextW(button, PCWSTR(label.as_ptr()));
                }
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            match wparam.0 & 0xFFFF {
                CMD_TOGGLE => toggle_keyboard(),
                CMD_PROFILE => {
                    if (wparam.0 >> 16) == 1 {
                        let combo = windows::Win32::UI::WindowsAndMessaging::GetDlgItem(
                            Some(window),
                            CMD_PROFILE as i32,
                        )
                        .unwrap_or_default();
                        let index = SendMessageW(
                            combo,
                            windows::Win32::UI::WindowsAndMessaging::CB_GETCURSEL,
                            None,
                            None,
                        )
                        .0 as usize;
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
                }
                CMD_AUTOSTART => {
                    let control = windows::Win32::UI::WindowsAndMessaging::GetDlgItem(
                        Some(window),
                        CMD_AUTOSTART as i32,
                    )
                    .unwrap_or_default();
                    let state = SendMessageW(
                        control,
                        windows::Win32::UI::WindowsAndMessaging::BM_GETCHECK,
                        None,
                        None,
                    )
                    .0 as usize;
                    set_autostart(state == 1);
                }
                CMD_MAP => show_mapping(image_base()),
                CMD_QUIT => {
                    let _ = DestroyWindow(window);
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
        WM_SYSCOMMAND if (wparam.0 & 0xFFF0) == SC_MINIMIZE as usize => {
            let _ = ShowWindow(window, SW_HIDE);
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = ShowWindow(window, SW_HIDE);
            LRESULT(0)
        }
        WM_DESTROY => {
            let state = GetWindowLongPtrW(window, GWLP_USERDATA) as *const WindowState;
            if !state.is_null() {
                let _ = Shell_NotifyIconW(NIM_DELETE, &(*state).tray);
            }
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(window, message, wparam, lparam),
    }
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
        CMD_MAP => show_mapping(image_base()),
        CMD_QUIT => {
            let _ = DestroyWindow(window);
        }
        _ => {}
    }
}

fn toggle_keyboard() {
    let running = engine_running();
    set_keyboard(!running);
}

fn engine_running() -> bool {
    engine_slot()
        .lock()
        .map(|slot| slot.as_ref().is_some_and(Engine::is_keyboard_enabled))
        .unwrap_or(false)
}

fn set_keyboard(enabled: bool) {
    if let Some(engine) = engine_slot().lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
        engine.set_keyboard(enabled);
    }
}

fn status_text() -> String {
    let running = engine_slot()
        .lock()
        .map(|slot| slot.as_ref().is_some_and(Engine::is_keyboard_enabled))
        .unwrap_or(false);
    if running {
        "引擎：运行中（键盘转发已开启）".to_owned()
    } else {
        "引擎：已停止".to_owned()
    }
}

#[link(name = "user32")]
unsafe extern "system" {
    fn GetDpiForSystem() -> u32;
}

/// Layout is written for 96 dpi and multiplied by this, so a 4K screen at 200%
/// gets a window and text twice the size instead of half the physical size.
static SCALE: AtomicI32 = AtomicI32::new(100);

/// The window is created with its outside size, which is larger than the area
/// the controls are laid out in by the title bar and the borders. Laying the
/// controls out against the outside size clips whatever sits at the bottom.
fn outer_size(client_width: i32, client_height: i32) -> (i32, i32) {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::AdjustWindowRect;
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: client_width,
        bottom: client_height,
    };
    // SAFETY: the rectangle is a local copy and the style is a plain constant.
    unsafe {
        let _ = AdjustWindowRect(&mut rect, WS_OVERLAPPEDWINDOW, false);
    }
    (rect.right - rect.left, rect.bottom - rect.top)
}

fn px(value: i32) -> i32 {
    value * SCALE.load(Ordering::SeqCst) / 100
}

static FONT: AtomicIsize = AtomicIsize::new(0);
static FONT_BIG: AtomicIsize = AtomicIsize::new(0);

unsafe fn ui_font() -> HFONT {
    let existing = FONT.load(Ordering::SeqCst);
    if existing != 0 {
        return HFONT(existing as *mut core::ffi::c_void);
    }
    let face = wide("Microsoft YaHei UI");
    let font = CreateFontW(
        px(-24),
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
    FONT.store(font.0 as isize, Ordering::SeqCst);
    font
}

unsafe fn big_font() -> HFONT {
    let existing = FONT_BIG.load(Ordering::SeqCst);
    if existing != 0 {
        return HFONT(existing as *mut core::ffi::c_void);
    }
    let face = wide("Microsoft YaHei UI");
    let font = CreateFontW(
        px(-30),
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
    FONT_BIG.store(font.0 as isize, Ordering::SeqCst);
    font
}

unsafe fn set_font_big(control: HWND) {
    let font = big_font();
    let _ = SendMessageW(control, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
}

unsafe fn set_font(control: HWND) {
    let font = ui_font();
    let _ = SendMessageW(
        control,
        WM_SETFONT,
        Some(WPARAM(font.0 as usize)),
        Some(LPARAM(1)),
    );
}

fn image_base() -> windows::Win32::Foundation::HINSTANCE {
    unsafe { GetModuleHandleW(None).unwrap_or_default().into() }
}

// ---------------------------------------------------------------- mapping ---

fn load_table() -> [u16; ROWS] {
    table_for(&crate::redirect::remap::active())
}

fn key_name(vk: u16) -> String {
    match vk {
        0 => "未绑定（点击后按键）".to_owned(),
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

unsafe fn show_mapping(instance: windows::Win32::Foundation::HINSTANCE) {
    let existing = HWND(MAP_WINDOW.load(Ordering::SeqCst) as *mut core::ffi::c_void);
    if !existing.is_invalid() {
        let _ = ShowWindow(existing, SW_SHOW);
        let _ = SetForegroundWindow(existing);
        return;
    }

    let title = wide("键盘映射");
    let window = CreateWindowExW(
        Default::default(),
        w!("InputRedirectMap"),
        PCWSTR(title.as_ptr()),
        WS_OVERLAPPEDWINDOW | WS_VISIBLE,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        outer_size(px(700), px(720)).0,
        outer_size(px(700), px(720)).1,
        None,
        None,
        Some(instance),
        None,
    )
    .unwrap_or_default();
    if window.is_invalid() {
        return;
    }
    MAP_WINDOW.store(window.0 as isize, Ordering::SeqCst);

    let table = load_table();
    {
        let mut slot = MAP_VK.lock().unwrap_or_else(|p| p.into_inner());
        *slot = table;
    }

    child(
        window,
        "STATIC",
        "点右侧按钮，再按下远程键盘上的键，记成左边那个 Windows 修饰键。保存后立即生效。",
        0,
        24,
        14,
        650,
        62,
    );

    child(window, "STATIC", "名称：", 0, 24, 84, 80, 30);
    let name_combo = CreateWindowExW(
        Default::default(),
        w!("COMBOBOX"),
        PCWSTR::null(),
        WS_CHILD
            | WS_VISIBLE
            | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(0x0002 | 0x0040),
        110,
        82,
        300,
        260,
        Some(window),
        Some(HMENU(MAP_NAME as *mut core::ffi::c_void)),
        None,
        None,
    )
    .unwrap_or_default();
    set_font(name_combo);
    fill_name_combo(name_combo);

    {
        let mut buttons = MAP_BUTTONS.lock().unwrap_or_else(|p| p.into_inner());
        for row in 0..ROWS {
            let label = wide(NAMES[row]);
            let label_control = CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                PCWSTR(label.as_ptr()),
                WS_CHILD | WS_VISIBLE,
                px(24),
                px(136 + row as i32 * 60),
                px(130),
                px(30),
                Some(window),
                None,
                None,
                None,
            )
            .unwrap_or_default();
            set_font(label_control);

            let text = wide(&key_name(table[row]));
            let button = CreateWindowExW(
                Default::default(),
                w!("BUTTON"),
                PCWSTR(text.as_ptr()),
                WS_CHILD | WS_VISIBLE,
                px(160),
                px(128 + row as i32 * 60),
                px(340),
                px(44),
                Some(window),
                Some(HMENU((MAP_ROW0 + row) as *mut core::ffi::c_void)),
                None,
                None,
            )
            .unwrap_or_default();
            buttons[row] = button.0 as isize;

            let clear = wide("清除");
            let clear_button = CreateWindowExW(
                Default::default(),
                w!("BUTTON"),
                PCWSTR(clear.as_ptr()),
                WS_CHILD | WS_VISIBLE,
                px(516),
                px(128 + row as i32 * 60),
                px(80),
                px(44),
                Some(window),
                Some(HMENU((MAP_CLEAR0 + row) as *mut core::ffi::c_void)),
                None,
                None,
            )
            .unwrap_or_default();
            set_font(clear_button);
            set_font(button);
        }
    }

    child(window, "BUTTON", "保存", MAP_SAVE, 24, 640, 150, 56);
    child(window, "BUTTON", "删除", MAP_DELETE, 190, 640, 150, 56);
    child(window, "BUTTON", "清除全部", MAP_CLEAR_ALL, 356, 640, 150, 56);
    child(window, "BUTTON", "关闭", MAP_CLOSE, 522, 640, 150, 56);

    let _ = SetWindowsHookExW(WH_KEYBOARD_LL, Some(capture_proc), None, 0);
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
            let _ = SetWindowTextW(HWND(buttons[row] as *mut core::ffi::c_void), PCWSTR(text.as_ptr()));
            CAPTURING.store(-1, Ordering::SeqCst);
            return LRESULT(1);
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

fn clear_row(row: usize) {
    {
        let mut slot = MAP_VK.lock().unwrap_or_else(|p| p.into_inner());
        slot[row] = 0;
    }
    let text = wide("未绑定（点击后按键）");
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
            refresh_main_profiles();
            unsafe {
                fill_name_combo(HWND(MAP_WINDOW.load(Ordering::SeqCst) as *mut core::ffi::c_void));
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
            refresh_main_profiles();
            unsafe {
                let window = HWND(MAP_WINDOW.load(Ordering::SeqCst) as *mut core::ffi::c_void);
                fill_name_combo(window);
                // The deleted profile is gone, so its name must not stay in the box.
                if let Ok(combo) =
                    windows::Win32::UI::WindowsAndMessaging::GetDlgItem(Some(window), MAP_NAME as i32)
                {
                    let empty = wide("");
                    let _ = SetWindowTextW(combo, PCWSTR(empty.as_ptr()));
                }
                show_rows(table_for(""));
            }
        }
        Err(error) => error_box(&format!("删除失败：{error}")),
    }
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
                    let name = unsafe { control_text(window, MAP_NAME) };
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
            LRESULT(0)
        }
        _ => DefWindowProcW(window, message, wparam, lparam),
    }
}

/// The task that starts the program at logon. A task, not a Run key: the
/// program needs administrator rights and a Run entry would raise a prompt.
const AUTOSTART_TASK: &str = "inputRedirect";

fn run_hidden(program: &str, args: &[&str]) -> bool {
    use std::os::windows::process::CommandExt;
    std::process::Command::new(program)
        .args(args)
        .creation_flags(0x0800_0000)
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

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

/// Pins the program to the start menu the first time it runs.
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
static MAIN_WINDOW: AtomicIsize = AtomicIsize::new(0);

unsafe fn create_profile_combo(parent: HWND) -> HWND {
    let combo = CreateWindowExW(
        Default::default(),
        w!("COMBOBOX"),
        PCWSTR::null(),
        WS_CHILD
            | WS_VISIBLE
            | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(0x0003),
        176,
        142,
        280,
        200,
        Some(parent),
        Some(HMENU(CMD_PROFILE as *mut core::ffi::c_void)),
        None,
        None,
    )
    .unwrap_or_default();
    refresh_profiles(combo);
    combo
}

unsafe fn refresh_profiles(combo: HWND) {
    if combo.is_invalid() {
        return;
    }
    let _ = SendMessageW(
        combo,
        windows::Win32::UI::WindowsAndMessaging::CB_RESETCONTENT,
        None,
        None,
    );
    let none = wide(crate::redirect::remap::NONE);
    let _ = SendMessageW(
        combo,
        windows::Win32::UI::WindowsAndMessaging::CB_ADDSTRING,
        None,
        Some(LPARAM(none.as_ptr() as isize)),
    );
    let active = crate::redirect::remap::active();
    let mut selected = 0usize;
    for (index, name) in crate::redirect::remap::list().iter().enumerate() {
        let text = wide(name);
        let _ = SendMessageW(
            combo,
            windows::Win32::UI::WindowsAndMessaging::CB_ADDSTRING,
            None,
            Some(LPARAM(text.as_ptr() as isize)),
        );
        if *name == active {
            selected = index + 1;
        }
    }
    let _ = SendMessageW(
        combo,
        windows::Win32::UI::WindowsAndMessaging::CB_SETCURSEL,
        Some(WPARAM(selected)),
        None,
    );
}

fn refresh_main_profiles() {
    let main = MAIN_WINDOW.load(Ordering::SeqCst);
    if main == 0 {
        return;
    }
    // SAFETY: the handle is the main window, alive for the life of the process.
    unsafe {
        let window = HWND(main as *mut core::ffi::c_void);
        if let Ok(combo) = windows::Win32::UI::WindowsAndMessaging::GetDlgItem(
            Some(window),
            CMD_PROFILE as i32,
        ) {
            refresh_profiles(combo);
        }
    }
}

unsafe fn control_text(parent: HWND, id: usize) -> String {
    let Ok(control) = windows::Win32::UI::WindowsAndMessaging::GetDlgItem(Some(parent), id as i32)
    else {
        return String::new();
    };
    let mut buffer = [0u16; 128];
    let len = windows::Win32::UI::WindowsAndMessaging::GetWindowTextW(control, &mut buffer);
    let len = len.max(0) as usize;
    String::from_utf16_lossy(&buffer[..len]).trim().to_owned()
}

unsafe fn fill_name_combo(combo: HWND) {
    if combo.is_invalid() {
        return;
    }
    let _ = SendMessageW(
        combo,
        windows::Win32::UI::WindowsAndMessaging::CB_RESETCONTENT,
        None,
        None,
    );
    let active = crate::redirect::remap::active();
    let mut selected: isize = -1;
    for (index, name) in crate::redirect::remap::list().iter().enumerate() {
        let text = wide(name);
        let _ = SendMessageW(
            combo,
            windows::Win32::UI::WindowsAndMessaging::CB_ADDSTRING,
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
            windows::Win32::UI::WindowsAndMessaging::CB_SETCURSEL,
            Some(WPARAM(selected as usize)),
            None,
        );
    }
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

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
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
