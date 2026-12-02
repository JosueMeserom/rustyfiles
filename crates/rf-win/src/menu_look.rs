//! Owner-drawn context-menu rows painted in the look of rustyfiles' own menu.
//!
//! A shell extension that paints a row of its own (Bandizip's archive preview, Honeyview's thumbnail) does not use the font or the
//! colours of the device context it is handed: it asks Windows what menus look like, through `SystemParametersInfoW`
//! (`SPI_GETICONTITLELOGFONT` or `SPI_GETNONCLIENTMETRICS`: the font), `GetTextMetricsW` (how tall its lines are) and `GetSysColor`
//! (the menu's background and text colours), and paints with that. That is how it fits Explorer's menu on every version of
//! Windows, and why on rustyfiles' menu it came out in the classic menu's font, its grey and its black text.
//!
//! While rustyfiles asks such a row to measure and paint itself (`ctxmenu::owner_drawn_picture`), those functions answer with
//! rustyfiles' menu instead: its font and size, its row height, its text colour and background ([`painting`]). What it draws with
//! `DrawTextW`, `DrawIconEx` and `BitBlt` is also recorded ([`recording`], [`Drawn`]), to be drawn again as the menu's own rows, and
//! a text written right after an icon is moved to the gap the menu's rows keep. The extension's own import table is pointed at ours
//! for that: the modules a menu loads are pinned for good (`extpin`), so the change stays valid, and outside a painting, or on
//! another thread, the calls go straight to Windows.

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::Diagnostics::Debug::{IMAGE_DIRECTORY_ENTRY_IAT, IMAGE_NT_HEADERS64};
use windows::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Memory::{PAGE_PROTECTION_FLAGS, PAGE_READWRITE, VirtualProtect};
use windows::Win32::System::SystemServices::IMAGE_DOS_HEADER;
use windows::core::{BOOL, s, w};

/// The look rustyfiles' menu has, for the rows extensions paint.
#[derive(Clone, Debug, PartialEq)]
pub struct MenuLook {
    /// The menu's font face ("Segoe UI").
    pub font: String,
    /// The menu text's height, in device pixels (its size times the window's scale).
    pub font_px: i32,
    /// The text colour, and a disabled row's, as COLORREFs (0x00BBGGRR).
    pub text: u32,
    pub grey_text: u32,
    /// The height of a row of the menu, in device pixels (0: the handler's own line height).
    pub line_px: i32,
    /// The gap between a row's icon and its text, in device pixels (0: the handler's own).
    pub icon_gap_px: i32,
    /// The side of a row's icon box, in device pixels: an icon narrower than it stands centred in it.
    pub icon_px: i32,
    /// The menu's background, as a COLORREF: the handlers paint their rows on it (they keep the colour they are given when they
    /// measure), and its pixels are then made transparent.
    pub back: u32,
}

static LOOK: Mutex<Option<MenuLook>> = Mutex::new(None);

/// Sets the look owner-drawn rows are painted in (`None`: Windows' own, as Explorer's menu has it).
pub fn set_look(look: Option<MenuLook>) {
    *LOOK.lock().unwrap_or_else(|e| e.into_inner()) = look;
}

pub fn look() -> Option<MenuLook> {
    LOOK.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// What the hooks answer during a painting on this thread.
struct Active {
    look: MenuLook,
    back: u32,
    /// While a row is painted to be drawn again (`recording`): what the handler drew, and the row's width.
    record: Option<(Vec<Drawn>, i32)>,
}

/// Something a handler drew while painting a row, recorded so rustyfiles' menu can draw it again in its own way (device pixels, from
/// the row's top left).
#[derive(Debug, Clone)]
pub enum Drawn {
    /// A text and the box it was written in; `centred` across it (DT_CENTER).
    Text { x: i32, top: i32, right: i32, bottom: i32, text: String, centred: bool },
    /// A picture: an icon (16 or so) or an image (a thumbnail), with the menu's background left out.
    Picture { x: i32, y: i32, picture: crate::ctxmenu::ShellIcon },
}

/// [`painting`], recording what the handler draws on the way (for a row `row_w` wide): `f`'s result and the drawing, each element
/// once (Bandizip draws each twice, in two contexts).
pub(crate) fn recording<R>(look: &MenuLook, row_w: i32, f: impl FnOnce() -> R) -> (R, Vec<Drawn>) {
    install();
    ACTIVE.with(|a| *a.borrow_mut() = Some(Active { look: look.clone(), back: look.back, record: Some((Vec::new(), row_w)) }));
    LAST_ICON.with(|l| l.borrow_mut().clear());
    MOVED.with(|m| m.borrow_mut().clear());
    let r = f();
    let drawn = ACTIVE.with(|a| a.borrow_mut().take().and_then(|a| a.record).map(|(d, _)| d).unwrap_or_default());
    LAST_ICON.with(|l| l.borrow_mut().clear());
    (r, drawn)
}

fn record(item: Drawn) {
    ACTIVE.with(|a| {
        if let Some((list, _)) = a.borrow_mut().as_mut().and_then(|a| a.record.as_mut()) {
            // the same text again within 3 px (Bandizip draws each twice; Honeyview draws its texts nine times, a pixel apart, for
            // an outline): one, the last drawn
            let near = |a: i32, b: i32| (a - b).abs() <= 3;
            if let Drawn::Text { x: x2, top: t2, text: s2, .. } = &item
                && let Some(i) = list.iter().position(|d| matches!(d, Drawn::Text { x, top, text, .. } if near(*x, *x2) && near(*top, *t2) && text == s2))
            {
                list[i] = item;
                return;
            }
            let same = |d: &Drawn| match (d, &item) {
                (Drawn::Text { x, top, text, .. }, Drawn::Text { x: x2, top: t2, text: s2, .. }) => x == x2 && top == t2 && text == s2,
                (Drawn::Picture { x, y, picture }, Drawn::Picture { x: x2, y: y2, picture: p2 }) => {
                    x == x2 && y == y2 && picture.width == p2.width && picture.height == p2.height
                }
                _ => false,
            };
            if !list.iter().any(same) {
                list.push(item);
            }
        }
    });
}

/// The row width while recording (0: not recording) and the menu's background.
fn recording_now() -> Option<(i32, u32)> {
    ACTIVE.with(|a| a.borrow().as_ref().and_then(|a| a.record.as_ref().map(|(_, w)| (*w, a.back))))
}

/// A picture of what `draw` draws in a `w` × `h` box at its top left, on the menu's background `back` (a COLORREF), which is then
/// left out.
fn capture(w: i32, h: i32, back: u32, draw: impl FnOnce(windows::Win32::Graphics::Gdi::HDC)) -> Option<crate::ctxmenu::ShellIcon> {
    use windows::Win32::Foundation::{COLORREF, RECT};
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, CreateSolidBrush, DIB_RGB_COLORS, DeleteDC, DeleteObject,
        FillRect, GdiFlush, GetDC, HGDIOBJ, ReleaseDC, SelectObject,
    };
    if !(1..=1024).contains(&w) || !(1..=1024).contains(&h) {
        return None;
    }
    unsafe {
        let screen = GetDC(None);
        let dc = CreateCompatibleDC(Some(screen));
        ReleaseDC(None, screen);
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(bmp) = CreateDIBSection(Some(dc), &bi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(dc);
            return None;
        };
        let old = SelectObject(dc, HGDIOBJ(bmp.0));
        let brush = CreateSolidBrush(COLORREF(back));
        FillRect(dc, &RECT { left: 0, top: 0, right: w, bottom: h }, brush);
        let _ = DeleteObject(HGDIOBJ(brush.0));
        draw(dc);
        let _ = GdiFlush();
        let px = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize).to_vec();
        SelectObject(dc, old);
        let _ = DeleteObject(HGDIOBJ(bmp.0));
        let _ = DeleteDC(dc);
        Some(crate::ctxmenu::ShellIcon { width: w as u32, height: h as u32, bgra: crate::ctxmenu::clear_colour(px, back), monochrome: false })
    }
}

thread_local! {
    static ACTIVE: RefCell<Option<Active>> = const { RefCell::new(None) };
}

/// Runs `f` (the menu being built, a row's measuring or painting) with `SystemParametersInfoW` and `GetSysColor` answering, on this
/// thread, as rustyfiles' menu in `look`.
pub(crate) fn painting<R>(look: &MenuLook, f: impl FnOnce() -> R) -> R {
    install();
    ACTIVE.with(|a| *a.borrow_mut() = Some(Active { look: look.clone(), back: look.back, record: None }));
    LAST_ICON.with(|l| l.borrow_mut().clear());
    MOVED.with(|m| m.borrow_mut().clear());
    let r = f();
    ACTIVE.with(|a| *a.borrow_mut() = None);
    LAST_ICON.with(|l| l.borrow_mut().clear());
    r
}

type GetSysColorFn = unsafe extern "system" fn(i32) -> u32;
type SpiFn = unsafe extern "system" fn(u32, u32, *mut core::ffi::c_void, u32) -> BOOL;

static REAL_GET_SYS_COLOR: AtomicUsize = AtomicUsize::new(0);
static REAL_SPI: AtomicUsize = AtomicUsize::new(0);
/// The bases of the modules whose imports were looked at (pinned modules: a base is never reused).
static PATCHED: Mutex<Option<HashSet<usize>>> = Mutex::new(None);

// Windows' colour indexes (GetSysColor)
const COLOR_MENU: i32 = 4;
const COLOR_WINDOW: i32 = 5;
const COLOR_MENUTEXT: i32 = 7;
const COLOR_WINDOWTEXT: i32 = 8;
const COLOR_BTNFACE: i32 = 15;
const COLOR_GRAYTEXT: i32 = 17;
const COLOR_BTNTEXT: i32 = 18;
const COLOR_MENUBAR: i32 = 30;
const SPI_GETNONCLIENTMETRICS: u32 = 0x0029;
const SPI_GETICONTITLELOGFONT: u32 = 0x001F;

type GtmFn = unsafe extern "system" fn(windows::Win32::Graphics::Gdi::HDC, *mut windows::Win32::Graphics::Gdi::TEXTMETRICW) -> BOOL;
static REAL_GTM: AtomicUsize = AtomicUsize::new(0);

/// `GetTextMetricsW`: a handler lays its lines out from the font's height (Bandizip: the height and 4 px), so the height is
/// answered as a line of rustyfiles' menu less those 4 px, and its lines come as far apart as the menu's rows; its text is drawn
/// centred in each, with the real font.
unsafe extern "system" fn get_text_metrics(dc: windows::Win32::Graphics::Gdi::HDC, tm: *mut windows::Win32::Graphics::Gdi::TEXTMETRICW) -> BOOL {
    let r = unsafe { std::mem::transmute::<usize, GtmFn>(REAL_GTM.load(Ordering::Relaxed))(dc, tm) };
    if r.as_bool() && !tm.is_null() {
        ACTIVE.with(|a| {
            if let Some(a) = a.borrow().as_ref().filter(|a| a.look.line_px > 0) {
                let t = unsafe { &mut *tm };
                let line = (a.look.line_px - LINE_PAD).max(t.tmHeight);
                t.tmExternalLeading = 0;
                t.tmHeight = line;
            }
        });
    }
    r
}

/// What Bandizip puts between the lines of its preview over the font's height.
const LINE_PAD: i32 = 4;

/// Texts found written right after an icon a handler wrote into its pixels (Honeyview's title), and where that icon ends: learned
/// from a row's painting (`ctxmenu::owner_drawn_picture`), for the next time the text is written. In memory only, while rustyfiles
/// runs.
static LEARNED: Mutex<Vec<(String, i32, i32)>> = Mutex::new(Vec::new());

/// Notes that `text`, written at `x` (its front copy: Honeyview writes it nine times, a pixel apart, the last in front), came right
/// after an icon ending at `icon_right` (device pixels, from the row's left).
pub(crate) fn learn(text: &str, icon_right: i32, x: i32) {
    let mut l = LEARNED.lock().unwrap_or_else(|e| e.into_inner());
    l.retain(|(t, _, _)| t != text);
    l.push((text.to_string(), icon_right, x));
    if l.len() > 64 {
        l.remove(0);
    }
}

/// Where the icon `text` came after ends, and where the text itself was written.
fn learned(text: &str) -> Option<(i32, i32)> {
    LEARNED.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(t, _, _)| t == text).map(|(_, r, x)| (*r, *x))
}

thread_local! {
    /// Where texts were found to start while painting a row and how far each was moved (0: not at all), so its copies follow the
    /// first (Honeyview writes each text nine times, a pixel apart, for an outline) and a text that started there too moves as much.
    static MOVED: RefCell<Vec<(i32, i32)>> = const { RefCell::new(Vec::new()) };
}

thread_local! {
    /// The last icon a handler painted in each device context while painting a row: the context, the icon's top and bottom, and
    /// its right edge. (Bandizip paints each line twice, in two contexts.)
    static LAST_ICON: RefCell<Vec<(isize, i32, i32, i32)>> = const { RefCell::new(Vec::new()) };
}

/// The largest picture taken for an icon (a `BitBlt` this size or smaller, a `DrawIconEx`); bigger ones are thumbnails or the
/// handler copying its whole row.
const ICON_MAX: i32 = 32;

fn note_icon(dc: windows::Win32::Graphics::Gdi::HDC, x: i32, y: i32, w: i32, h: i32) {
    if ACTIVE.with(|a| a.borrow().is_some()) && (1..=ICON_MAX).contains(&w) && (1..=ICON_MAX).contains(&h) {
        LAST_ICON.with(|l| {
            let mut l = l.borrow_mut();
            l.retain(|i| i.0 != dc.0 as isize);
            l.push((dc.0 as isize, y, y + h, x + w));
        });
    }
}

type DrawIconExFn = unsafe extern "system" fn(windows::Win32::Graphics::Gdi::HDC, i32, i32, isize, i32, i32, u32, isize, u32) -> BOOL;
type BitBltFn = unsafe extern "system" fn(windows::Win32::Graphics::Gdi::HDC, i32, i32, i32, i32, windows::Win32::Graphics::Gdi::HDC, i32, i32, u32) -> BOOL;
type DrawTextFn = unsafe extern "system" fn(windows::Win32::Graphics::Gdi::HDC, *const u16, i32, *mut windows::Win32::Foundation::RECT, u32) -> i32;
static REAL_DRAW_ICON: AtomicUsize = AtomicUsize::new(0);
static REAL_BIT_BLT: AtomicUsize = AtomicUsize::new(0);
static REAL_DRAW_TEXT: AtomicUsize = AtomicUsize::new(0);

#[allow(clippy::too_many_arguments)]
unsafe extern "system" fn draw_icon_ex(dc: windows::Win32::Graphics::Gdi::HDC, x: i32, y: i32, icon: isize, w: i32, h: i32, step: u32, brush: isize, flags: u32) -> BOOL {
    note_icon(dc, x, y, w, h);
    let real = unsafe { std::mem::transmute::<usize, DrawIconExFn>(REAL_DRAW_ICON.load(Ordering::Relaxed)) };
    if let Some((_, back)) = recording_now() {
        // (a size of 0 is the icon's own: a small icon's, as menus have)
        let (cw, ch) = (if w > 0 { w } else { 16 }, if h > 0 { h } else { 16 });
        if let Some(picture) = capture(cw, ch, back, |cdc| unsafe {
            let _ = real(cdc, 0, 0, icon, w, h, step, 0, flags);
        }) {
            record(Drawn::Picture { x, y, picture });
        }
    }
    unsafe { real(dc, x, y, icon, w, h, step, brush, flags) }
}

#[allow(clippy::too_many_arguments)]
unsafe extern "system" fn bit_blt(dc: windows::Win32::Graphics::Gdi::HDC, x: i32, y: i32, w: i32, h: i32, src: windows::Win32::Graphics::Gdi::HDC, sx: i32, sy: i32, rop: u32) -> BOOL {
    note_icon(dc, x, y, w, h);
    let real = unsafe { std::mem::transmute::<usize, BitBltFn>(REAL_BIT_BLT.load(Ordering::Relaxed)) };
    // an icon or an image (a thumbnail); not the handler copying its whole row, nearly as wide as the row
    if let Some((row_w, back)) = recording_now()
        && !src.is_invalid()
        && w * 10 < row_w * 9
        && let Some(picture) = capture(w, h, back, |cdc| unsafe {
            let _ = real(cdc, 0, 0, w, h, src, sx, sy, rop);
        })
    {
        record(Drawn::Picture { x, y, picture });
    }
    unsafe { real(dc, x, y, w, h, src, sx, sy, rop) }
}

/// `DrawTextW`: a text that follows an icon on its line, a gap or so after it, starts after it at the gap rustyfiles' rows keep
/// between an icon and its text (Bandizip leaves 1 or 2 px).
unsafe extern "system" fn draw_text(dc: windows::Win32::Graphics::Gdi::HDC, text: *const u16, n: i32, rc: *mut windows::Win32::Foundation::RECT, format: u32) -> i32 {
    let real = unsafe { std::mem::transmute::<usize, DrawTextFn>(REAL_DRAW_TEXT.load(Ordering::Relaxed)) };
    // (DT_CALCRECT only measures)
    if rc.is_null() || text.is_null() || format & 0x400 != 0 {
        return unsafe { real(dc, text, n, rc, format) };
    }
    let (gap, back) = ACTIVE.with(|a| a.borrow().as_ref().map_or((0, 0), |a| (a.look.icon_gap_px, a.back)));
    // the text is moved in a copy of its box: the handler's own is left as it was (Bandizip writes each text twice, in two
    // contexts, with one box; moved in place, the second came already moved and was moved again)
    let mut moved = unsafe { *rc };
    if gap > 0 {
        let r = &mut moved;
        let by = match MOVED.with(|m| m.borrow().iter().find(|(from, _)| (r.left - from).abs() <= 3).map(|(_, by)| *by)) {
            Some(by) => by,
            None => {
                // after an icon: one painted with DrawIconEx or BitBlt (Bandizip's tree), else one already in the bitmap's pixels on
                // its line (Honeyview writes its icon so)
                let icon = LAST_ICON.with(|l| l.borrow().iter().find(|i| i.0 == dc.0 as isize).copied());
                // (the icon's right edge, and where the text it is measured from starts)
                let after = match icon {
                    Some((_, top, bottom, right)) if r.top < bottom && r.bottom > top && (right - 2..=right + 6).contains(&r.left) => Some((right, r.left)),
                    _ => unsafe { ink_end_before(dc, r, back) }.map(|right| (right, r.left)).or_else(|| {
                        // an icon this text came after the last time, written into the pixels after it (Honeyview): measured from where
                        // the text itself was written, not this copy (its outline's copies are a pixel off each way, and come first)
                        let len = if n < 0 { (0..).take_while(|&i| unsafe { *text.add(i) } != 0).count() } else { n as usize };
                        let mut s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) });
                        if format & 0x800 == 0 {
                            s = s.replace("&&", "\u{1}").replace('&', "").replace('\u{1}', "&");
                        }
                        learned(&s).filter(|(_, x)| (r.left - x).abs() <= 3)
                    }),
                };
                let by = after.map(|(right, x)| right + gap - x).filter(|by| (1..=gap + 8).contains(by)).unwrap_or(0);
                MOVED.with(|m| m.borrow_mut().push((r.left, by)));
                by
            }
        };
        r.left += by;
    }
    let rc = &mut moved as *mut windows::Win32::Foundation::RECT;
    if recording_now().is_some() {
        let len = if n < 0 { (0..).take_while(|&i| unsafe { *text.add(i) } != 0).count() } else { n as usize };
        let mut s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) });
        // (without DT_NOPREFIX an "&" marks an access key, which is not drawn as such)
        if format & 0x800 == 0 {
            s = s.replace("&&", "\u{1}").replace('&', "").replace('\u{1}', "&");
        }
        let r = unsafe { *rc };
        if !s.trim().is_empty() {
            // where the text really is: its width in the font the context has, from the box's left edge or centred in it
            let wide: Vec<u16> = s.encode_utf16().collect();
            let mut size = windows::Win32::Foundation::SIZE::default();
            let width = if unsafe { windows::Win32::Graphics::Gdi::GetTextExtentPoint32W(dc, &wide, &mut size) }.as_bool() { size.cx } else { r.right - r.left };
            let centred = format & 0x1 != 0;
            let x = if centred { r.left + ((r.right - r.left) - width).max(0) / 2 } else { r.left };
            record(Drawn::Text { x, top: r.top, right: x + width, bottom: r.bottom, text: s, centred });
        }
    }
    unsafe { real(dc, text, n, rc, format) }
}

/// Where something already painted ends right before `r` (within 6 px of its left edge, on its lines), in the 24- or 32-bit bitmap
/// selected in `dc`: the right edge of the last column there with a pixel other than the background `back` (a COLORREF). `None`
/// when there is nothing, or the bitmap cannot be read.
unsafe fn ink_end_before(dc: windows::Win32::Graphics::Gdi::HDC, r: &windows::Win32::Foundation::RECT, back: u32) -> Option<i32> {
    use windows::Win32::Graphics::Gdi::{DIBSECTION, GetCurrentObject, GetObjectW, HGDIOBJ, OBJ_BITMAP};
    unsafe {
        let bmp = GetCurrentObject(dc, OBJ_BITMAP);
        let mut ds = DIBSECTION::default();
        if GetObjectW(HGDIOBJ(bmp.0), std::mem::size_of::<DIBSECTION>() as i32, Some(&mut ds as *mut _ as *mut _)) != std::mem::size_of::<DIBSECTION>() as i32 {
            return None;
        }
        let bm = ds.dsBm;
        let bytes = match bm.bmBitsPixel {
            32 => 4,
            24 => 3,
            _ => return None,
        };
        if bm.bmBits.is_null() || bm.bmWidth <= 0 || bm.bmWidthBytes <= 0 {
            return None;
        }
        let (w, h, stride) = (bm.bmWidth, bm.bmHeight.abs(), bm.bmWidthBytes as usize);
        let top_down = ds.dsBmih.biHeight < 0;
        // a pixel's BGR
        let px = |x: i32, y: i32| -> u32 {
            let row = if top_down { y } else { h - 1 - y } as usize;
            let p = (bm.bmBits as *const u8).add(row * stride + x as usize * bytes);
            u32::from(*p) << 16 | u32::from(*p.add(1)) << 8 | u32::from(*p.add(2))
        };
        // `back` (a COLORREF, 0x00BBGGRR) as `px` gives a pixel
        let back_bgr = ((back & 0xFF) << 16) | (back & 0xFF00) | ((back >> 16) & 0xFF);
        let (y0, y1) = (r.top.max(0), r.bottom.min(h));
        let ink_in = |x: i32| (y0..y1).any(|y| px(x, y) != back_bgr);
        ((r.left - 6).max(0)..r.left.min(w)).rev().find(|&x| ink_in(x)).map(|x| x + 1)
    }
}

unsafe extern "system" fn get_sys_color(index: i32) -> u32 {
    let ours = ACTIVE.with(|a| {
        a.borrow().as_ref().and_then(|a| match index {
            COLOR_MENU | COLOR_MENUBAR | COLOR_WINDOW | COLOR_BTNFACE => Some(a.back),
            COLOR_MENUTEXT | COLOR_WINDOWTEXT | COLOR_BTNTEXT => Some(a.look.text),
            COLOR_GRAYTEXT => Some(a.look.grey_text),
            _ => None,
        })
    });
    match ours {
        Some(c) => c,
        None => unsafe { std::mem::transmute::<usize, GetSysColorFn>(REAL_GET_SYS_COLOR.load(Ordering::Relaxed))(index) },
    }
}

unsafe extern "system" fn system_parameters_info(action: u32, param: u32, pv: *mut core::ffi::c_void, ini: u32) -> BOOL {
    let r = unsafe { std::mem::transmute::<usize, SpiFn>(REAL_SPI.load(Ordering::Relaxed))(action, param, pv, ini) };
    if r.as_bool() && !pv.is_null() && (action == SPI_GETNONCLIENTMETRICS || action == SPI_GETICONTITLELOGFONT) {
        ACTIVE.with(|a| {
            if let Some(a) = a.borrow().as_ref() {
                // the menu font (Bandizip and Honeyview take the icon titles' one): `lfMenuFont` is at the same place in every size
                // of NONCLIENTMETRICSW
                let f = unsafe {
                    if action == SPI_GETICONTITLELOGFONT {
                        &mut *(pv as *mut windows::Win32::Graphics::Gdi::LOGFONTW)
                    } else {
                        &mut (*(pv as *mut windows::Win32::UI::WindowsAndMessaging::NONCLIENTMETRICSW)).lfMenuFont
                    }
                };
                f.lfHeight = -a.look.font_px.max(1);
                f.lfWidth = 0;
                f.lfWeight = 400;
                f.lfFaceName = [0; 32];
                for (d, c) in f.lfFaceName.iter_mut().zip(a.look.font.encode_utf16().take(31)) {
                    *d = c;
                }
            }
        });
    }
    r
}

/// Points the imports of `GetSysColor` and `SystemParametersInfoW` of every module loaded since the last time, but Windows' own and
/// the program's, at the hooks above.
fn install() {
    unsafe {
        let Ok(user32) = GetModuleHandleW(w!("user32.dll")) else { return };
        if REAL_GET_SYS_COLOR.load(Ordering::Relaxed) == 0 {
            let (Some(gsc), Some(spi)) = (GetProcAddress(user32, s!("GetSysColor")), GetProcAddress(user32, s!("SystemParametersInfoW"))) else {
                return;
            };
            REAL_GET_SYS_COLOR.store(gsc as usize, Ordering::Relaxed);
            REAL_SPI.store(spi as usize, Ordering::Relaxed);
            if let Ok(gdi) = GetModuleHandleW(w!("gdi32.dll")) {
                for (name, slot) in [(s!("GetTextMetricsW"), &REAL_GTM), (s!("BitBlt"), &REAL_BIT_BLT)] {
                    if let Some(f) = GetProcAddress(gdi, name) {
                        slot.store(f as usize, Ordering::Relaxed);
                    }
                }
            }
            for (name, slot) in [(s!("DrawIconEx"), &REAL_DRAW_ICON), (s!("DrawTextW"), &REAL_DRAW_TEXT)] {
                if let Some(f) = GetProcAddress(user32, name) {
                    slot.store(f as usize, Ordering::Relaxed);
                }
            }
        }
        let swaps = [
            (REAL_GET_SYS_COLOR.load(Ordering::Relaxed), get_sys_color as *const () as usize),
            (REAL_SPI.load(Ordering::Relaxed), system_parameters_info as *const () as usize),
            (REAL_GTM.load(Ordering::Relaxed), get_text_metrics as *const () as usize),
            (REAL_DRAW_ICON.load(Ordering::Relaxed), draw_icon_ex as *const () as usize),
            (REAL_BIT_BLT.load(Ordering::Relaxed), bit_blt as *const () as usize),
            (REAL_DRAW_TEXT.load(Ordering::Relaxed), draw_text as *const () as usize),
        ];
        let own = GetModuleHandleW(None).map(|m| m.0 as usize).unwrap_or(0);
        let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into()).to_lowercase();
        let mut guard = PATCHED.lock().unwrap_or_else(|e| e.into_inner());
        let seen = guard.get_or_insert_with(HashSet::new);
        for m in crate::extpin::loaded() {
            let base = m.0 as usize;
            if base == 0 || base == own || !seen.insert(base) {
                continue;
            }
            if module_path(m).to_lowercase().starts_with(&windir) {
                continue;
            }
            patch_imports(base, &swaps);
        }
    }
}

fn module_path(m: HMODULE) -> String {
    let mut buf = [0u16; 1024];
    let n = unsafe { GetModuleFileNameW(Some(m), &mut buf) } as usize;
    String::from_utf16_lossy(&buf[..n.min(buf.len())])
}

/// Replaces, in the import address table of the module at `base`, every slot holding the first address of a pair in `swaps` with the
/// second.
unsafe fn patch_imports(base: usize, swaps: &[(usize, usize)]) {
    unsafe {
        let dos = &*(base as *const IMAGE_DOS_HEADER);
        if dos.e_magic != 0x5A4D {
            return;
        }
        let nt = &*((base + dos.e_lfanew as usize) as *const IMAGE_NT_HEADERS64);
        if nt.Signature != 0x0000_4550 {
            return;
        }
        let dir = nt.OptionalHeader.DataDirectory[IMAGE_DIRECTORY_ENTRY_IAT.0 as usize];
        if dir.VirtualAddress == 0 || dir.Size == 0 {
            return;
        }
        let first = (base + dir.VirtualAddress as usize) as *mut usize;
        let n = dir.Size as usize / std::mem::size_of::<usize>();
        for i in 0..n {
            let slot = first.add(i);
            let Some(&(_, to)) = swaps.iter().find(|(from, _)| *from != 0 && *from == slot.read()) else { continue };
            let mut old = PAGE_PROTECTION_FLAGS(0);
            if VirtualProtect(slot as *const _, std::mem::size_of::<usize>(), PAGE_READWRITE, &mut old).is_ok() {
                slot.write(to);
                let mut back = PAGE_PROTECTION_FLAGS(0);
                let _ = VirtualProtect(slot as *const _, std::mem::size_of::<usize>(), old, &mut back);
            }
        }
    }
}
