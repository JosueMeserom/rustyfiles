//! Settings > Appearance > "App icon": the icon of rustyfiles' own shortcuts (the Start menu's, the desktop's, the one pinned to the
//! taskbar), which an update put back to the default every time someone changed it by hand (a Discord request, 2026-11-22). The chosen
//! icon is written into those shortcuts when it is chosen, after an install or an update, and at every start (an update may write the
//! shortcuts again after its own hook has run); an empty icon gives the shortcut back the program's own.
//!
//! Only shortcuts whose target is a `rustyfiles.exe` are touched: a user's own shortcut of the same name to something else stays.
//! The open windows get the icon too ([`set_on_windows`], issue 1721), and so does the tray icon (`tray::set_icon_file`).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::Mutex;
use windows::Win32::Foundation::{HWND, LPARAM, TRUE, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EVENT_OBJECT_CREATE, EnumWindows, GCLP_HICON, GCLP_HICONSM, GetClassNameW, GetMessageW, GetSystemMetrics,
    GetWindowThreadProcessId, HICON, ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_DEFAULTCOLOR, LoadImageW, MSG, PostMessageW, PostQuitMessage,
    PrivateExtractIconsW, SM_CXICON, SM_CXSMICON, SetClassLongPtrW, WINEVENT_OUTOFCONTEXT, WM_SETICON,
};
use windows::core::{BOOL, PCWSTR};

use crate::shortcut;

/// The name Velopack gives the shortcuts (the package title).
const LINK: &str = "rustyfiles.lnk";

/// The places rustyfiles' shortcuts are kept in: the Start menu's programs, the desktop, the taskbar's pins.
pub fn candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(appdata) = std::env::var_os("APPDATA").map(PathBuf::from) {
        out.push(appdata.join(r"Microsoft\Windows\Start Menu\Programs").join(LINK));
        out.push(appdata.join(r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar").join(LINK));
    }
    if let Some(desktop) = crate::desktop::items::user_desktop_dir() {
        out.push(desktop.join(LINK));
    }
    out
}

/// Whether a shortcut's target is rustyfiles' program.
fn points_at_us(target: &str) -> bool {
    Path::new(target).file_name().is_some_and(|n| n.eq_ignore_ascii_case("rustyfiles.exe"))
}

/// The icon (`path`, index) a shortcut should have for the choice `wanted` (`None`: the program's own, an empty location).
fn wanted_location(wanted: Option<&str>) -> (String, i32) {
    match wanted.map(str::trim).filter(|w| !w.is_empty()) {
        Some(w) => (w.to_string(), 0),
        None => (String::new(), 0),
    }
}

/// Writes the icon `wanted` into each of rustyfiles' shortcuts in `links` that does not have it yet; returns how many were changed.
/// Errors on one shortcut (a read-only file, a pin that is gone) do not stop the others. The shell is not told ([`apply`] tells it).
pub fn apply_to(links: &[PathBuf], wanted: Option<&str>) -> usize {
    let (icon, index) = wanted_location(wanted);
    let mut changed = 0;
    for link in links.iter().filter(|l| l.is_file()) {
        let Ok(mut d) = shortcut::details(link) else { continue };
        if !points_at_us(&d.target) || (d.icon.eq_ignore_ascii_case(&icon) && d.icon_index == index) {
            continue;
        }
        d.icon = icon.clone();
        d.icon_index = index;
        match shortcut::save(link, &d) {
            Ok(()) => changed += 1,
            Err(e) => log::warn!("app icon: {}: {e:#}", link.display()),
        }
    }
    changed
}

/// [`apply_to`] the usual places ([`candidates`]), and the shell is told when anything changed (it keeps icons in its cache).
pub fn apply(wanted: Option<&str>) -> usize {
    let changed = apply_to(&candidates(), wanted);
    if changed > 0 {
        unsafe {
            use windows::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
            SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
        }
    }
    changed
}

/// GPUI's window class (`gpui_windows`' `WINDOW_CLASS_NAME`): every window rustyfiles opens has it.
const WINDOW_CLASS: &str = "Zed::Window";

/// The icons (big, small) rustyfiles' windows get now, as raw `HICON`s. Never destroyed: a window may still show one, and choosing
/// again costs only two more icons.
static WINDOW_ICONS: Mutex<Option<(isize, isize)>> = Mutex::new(None);
/// Whether a thread waits for the first window to open (see [`set_on_windows`]).
static WAITING: AtomicBool = AtomicBool::new(false);

/// The chosen icon on rustyfiles' open windows too (issue 1721). A running window's taskbar button (when the window is not pinned),
/// Alt+Tab and the window's own icon come from the window, not from a shortcut, and GPUI gives every window the program's icon
/// (resource 1 of the exe, as the icon of its window class). So the class gets the chosen icon, which windows opened later take,
/// and the windows open now are told (`WM_SETICON`), which changes their taskbar buttons at once. A class can only be changed
/// through one of its windows: with none open (a start in the background) the first one to open is waited for with a WinEvent
/// hook, which goes once that window has the icon. `None`, or an icon that cannot be read: the program's own icon again.
/// Reading the file is left to a thread of its own.
pub fn set_on_windows(wanted: Option<&str>) {
    let wanted = wanted.map(str::trim).filter(|w| !w.is_empty()).map(str::to_string);
    std::thread::spawn(move || {
        let Some(icons) = icon_pair(wanted.as_deref()).or_else(|| icon_pair(None)) else { return };
        *WINDOW_ICONS.lock() = Some(icons);
        if !put_on_open_windows(icons) && !WAITING.swap(true, Ordering::SeqCst) {
            wait_for_first_window();
            WAITING.store(false, Ordering::SeqCst);
        }
    });
}

/// The icon `wanted` (`None`: the program's own) at `px` pixels. `PrivateExtractIconsW` reads an .ico, an .exe and a .dll alike
/// (the first icon, as the shortcuts take it) and picks the frame closest to the size.
pub(crate) fn icon_at(wanted: Option<&str>, px: i32) -> Option<HICON> {
    unsafe {
        match wanted {
            Some(file) => {
                let w = crate::wide::wide(file);
                let mut buf = [0u16; 260];
                let n = w.len().min(buf.len() - 1);
                buf[..n].copy_from_slice(&w[..n]);
                let mut icons = [HICON::default()];
                let got = PrivateExtractIconsW(&buf, 0, px, px, Some(&mut icons), None, 0);
                (got != 0 && got != u32::MAX && !icons[0].is_invalid()).then_some(icons[0])
            }
            None => {
                // resource 1 = the program's icon (rustyfiles.rc), the one GPUI and the tray load
                let hinst = GetModuleHandleW(None).ok()?;
                LoadImageW(Some(hinst.into()), PCWSTR(1 as *const u16), IMAGE_ICON, px, px, LR_DEFAULTCOLOR).ok().map(|h| HICON(h.0))
            }
        }
    }
}

/// The big and the small icon of `wanted`, at the sizes Windows uses for windows.
fn icon_pair(wanted: Option<&str>) -> Option<(isize, isize)> {
    let (big, small) = unsafe { (GetSystemMetrics(SM_CXICON), GetSystemMetrics(SM_CXSMICON)) };
    let big = icon_at(wanted, big)?;
    let small = icon_at(wanted, small).unwrap_or(big);
    Some((big.0 as isize, small.0 as isize))
}

/// Whether `hwnd` is one of this process's GPUI windows.
fn is_ours(hwnd: HWND) -> bool {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid != std::process::id() {
        return false;
    }
    let mut name = [0u16; 32];
    let n = unsafe { GetClassNameW(hwnd, &mut name) }.max(0) as usize;
    String::from_utf16_lossy(&name[..n]) == WINDOW_CLASS
}

/// This process's top-level GPUI windows.
fn own_windows() -> Vec<HWND> {
    unsafe extern "system" fn each(hwnd: HWND, out: LPARAM) -> BOOL {
        if is_ours(hwnd) {
            unsafe { (*(out.0 as *mut Vec<HWND>)).push(hwnd) };
        }
        TRUE
    }
    let mut out: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut out as *mut Vec<HWND> as isize));
    }
    out
}

/// Gives `icons` to GPUI's window class and to each of its windows open now; false when none is open.
fn put_on_open_windows((big, small): (isize, isize)) -> bool {
    let windows = own_windows();
    let Some(&first) = windows.first() else { return false };
    unsafe {
        SetClassLongPtrW(first, GCLP_HICON, big);
        SetClassLongPtrW(first, GCLP_HICONSM, small);
        // (posted: a window whose thread is busy takes it when it can, and this thread never waits on it)
        for hwnd in windows {
            let _ = PostMessageW(Some(hwnd), WM_SETICON, WPARAM(ICON_BIG as usize), LPARAM(big));
            let _ = PostMessageW(Some(hwnd), WM_SETICON, WPARAM(ICON_SMALL as usize), LPARAM(small));
        }
    }
    true
}

/// Waits on this thread for this process's first GPUI window, and gives it (and so its class) the icons chosen last.
fn wait_for_first_window() {
    unsafe extern "system" fn on_create(_hook: HWINEVENTHOOK, _event: u32, hwnd: HWND, id_object: i32, id_child: i32, _thread: u32, _time: u32) {
        if id_object != 0 || id_child != 0 || hwnd.is_invalid() || !is_ours(hwnd) {
            return;
        }
        let icons = *WINDOW_ICONS.lock();
        if let Some(icons) = icons {
            put_on_open_windows(icons);
        }
        unsafe { PostQuitMessage(0) };
    }
    unsafe {
        let hook = SetWinEventHook(EVENT_OBJECT_CREATE, EVENT_OBJECT_CREATE, None, Some(on_create), std::process::id(), 0, WINEVENT_OUTOFCONTEXT);
        if hook.is_invalid() {
            log::warn!("app icon: no hook for the first window");
            return;
        }
        // (a window that opened while the hook was being set is not told to it)
        let icons = *WINDOW_ICONS.lock();
        let opened = icons.is_some_and(put_on_open_windows);
        if !opened {
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                DispatchMessageW(&msg);
            }
        }
        let _ = UnhookWinEvent(hook);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_our_own_shortcuts_get_the_icon_and_the_default_clears_it() {
        crate::shell::ensure_com();
        let dir = std::env::temp_dir().join(format!("rf-app-icon-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("rustyfiles.exe");
        let other = dir.join("notepad.exe");
        std::fs::write(&exe, b"x").unwrap();
        std::fs::write(&other, b"x").unwrap();
        let ours = dir.join("ours.lnk");
        let theirs = dir.join("theirs.lnk");
        shortcut::create(&ours, &exe).unwrap();
        shortcut::create(&theirs, &other).unwrap();
        let icon = dir.join("mine.ico").to_string_lossy().into_owned();
        let links = [ours.clone(), theirs.clone(), dir.join("gone.lnk")];
        assert_eq!(apply_to(&links, Some(&icon)), 1, "only the shortcut to rustyfiles.exe");
        assert_eq!(shortcut::details(&ours).unwrap().icon, icon);
        assert_eq!(shortcut::details(&theirs).unwrap().icon, "");
        assert_eq!(apply_to(&links, Some(&icon)), 0, "nothing to do the second time");
        assert_eq!(apply_to(&links, None), 1);
        assert_eq!(shortcut::details(&ours).unwrap().icon, "", "the default: the program's own icon");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A hidden window of GPUI's class on this thread, as rustyfiles' windows are (this test process has no GPUI).
    fn gpui_like_window() -> HWND {
        use windows::Win32::Foundation::LRESULT;
        use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DefWindowProcW, RegisterClassW, WINDOW_EX_STYLE, WNDCLASSW, WS_POPUP};
        unsafe extern "system" fn plain(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            unsafe { DefWindowProcW(h, m, w, l) }
        }
        let class = crate::wide::wide(WINDOW_CLASS);
        unsafe {
            let hinst = GetModuleHandleW(None).unwrap();
            let wc = WNDCLASSW { lpfnWndProc: Some(plain), hInstance: hinst.into(), lpszClassName: PCWSTR(class.as_ptr()), ..Default::default() };
            RegisterClassW(&wc);
            CreateWindowExW(WINDOW_EX_STYLE(0), PCWSTR(class.as_ptr()), PCWSTR::null(), WS_POPUP, 0, 0, 10, 10, None, None, Some(hinst.into()), None).unwrap()
        }
    }

    /// The window's big icon once it is no longer `old` (its posted `WM_SETICON` came), waiting at most 5 s.
    fn big_icon_after(hwnd: HWND, old: isize) -> isize {
        use windows::Win32::UI::WindowsAndMessaging::{PM_REMOVE, PeekMessageW, SendMessageW, WM_GETICON};
        let start = std::time::Instant::now();
        loop {
            let icon = unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
                SendMessageW(hwnd, WM_GETICON, Some(WPARAM(ICON_BIG as usize)), Some(LPARAM(0))).0
            };
            if icon != old || start.elapsed() > std::time::Duration::from_secs(5) {
                return icon;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn the_chosen_icon_goes_on_the_first_window_to_open_and_on_open_windows() {
        use windows::Win32::UI::WindowsAndMessaging::{DestroyWindow, GetClassLongPtrW};
        let system = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let (one, two) = (format!(r"{system}\System32\shell32.dll"), format!(r"{system}\System32\imageres.dll"));
        assert!(icon_at(Some(r"C:\no such folder\icon.ico"), 32).is_none());
        // no window open (a start in the background): the first one to open gets it, and its class for the windows after it
        set_on_windows(Some(&one));
        let start = std::time::Instant::now();
        while !WAITING.load(Ordering::SeqCst) && start.elapsed() < std::time::Duration::from_secs(5) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(WAITING.load(Ordering::SeqCst), "with no window open, the first one is waited for");
        let hwnd = gpui_like_window();
        let first = big_icon_after(hwnd, 0);
        assert_ne!(first, 0, "the first window has the chosen icon");
        assert_eq!(unsafe { GetClassLongPtrW(hwnd, GCLP_HICON) } as isize, first, "and so has the class");
        // a window open: it changes at once
        set_on_windows(Some(&two));
        let second = big_icon_after(hwnd, first);
        assert!(second != 0 && second != first, "the open window has the new icon");
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
}
