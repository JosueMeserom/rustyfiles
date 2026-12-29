//! The rows shell extensions paint themselves in a context menu (Bandizip's archive preview, Honeyview's thumbnail), painted in a
//! helper process: `rustyfiles.exe --menu-rows-helper`. Off unless the user turns it on (Settings › Context menu), and only on x64.
//!
//! WHY ITS OWN PROCESS. To paint such a row the extension's own code runs (`WM_MEASUREITEM`, `WM_DRAWITEM`), and to paint it in
//! rustyfiles' look the calls it makes to ask Windows for the menu's font and colours are answered by us, which takes rewriting the
//! import tables of its modules (`menu_look`). Both happen in the helper only: rustyfiles' own process builds its menu as before and
//! never asks an extension to paint. A crash or a hang in a painting ends the helper (or leaves it hung until it is ended): the rows
//! it had not painted yet stay as they are with the switch off (a row with text is a row of text, one without is left out), and the
//! menu, which this process built and runs, goes on. The helper is started when the menu is shown (not for a menu built ahead), is
//! ended when it closes, and ends by itself after `LIFETIME`.
//!
//! WHAT IT CAN DO. Only what its parent asks on stdin, once: build the context menu of the named items, as the parent built it, and
//! paint the rows the parent names. It invokes no command, writes no file, opens no window, makes no connection, and logs nothing
//! (stdout is the protocol). Nobody else can talk to it: its stdin and stdout are the anonymous pipes of the process that started it.
//!
//! PROTOCOL (little endian). The request: the target (a kind byte, then its paths, each a count of UTF-16 units and the units), the
//! `extended` and `defer` bytes the parent built with, the look (a byte: 1 when there is one, then its fields), the pictures' width,
//! the command ids of the rows to paint, and the class ids of the extensions to leave out. The parent then keeps stdin open: its end ends the helper. The answers: a painting of a
//! row each time it is painted anew (its command id, the picture, and what the extension drew, see [`write_painted`]).

use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::ctxmenu::{ShellIcon, ShellTarget};
use crate::menu_look::{Drawn, MenuLook};

pub const ARG: &str = "--menu-rows-helper";

/// The helper ends by itself this long after it started, whatever it is doing (a menu is not open that long; the parent ends it
/// sooner when its menu closes).
const LIFETIME: Duration = Duration::from_secs(35);
/// The longest the helper waits for the menu to be built and painted, or painted again, before it gives up (a hung extension).
const LIMIT: Duration = Duration::from_secs(10);
/// How often the rows are painted again, and for how long: often at first (Bandizip had the list of a 167 MB archive 0.66 s after
/// the menu was built, and Explorer's menu shows it at once, as Bandizip asks it to; a painting costs under a millisecond), then
/// less. An extension may paint before what it shows is ready ("Opening…" while Bandizip reads the archive) and, in Explorer's menu,
/// ask for the row to be painted again when it is; rustyfiles' menu is not the window it asks.
const REPAINT_FIRST: Duration = Duration::from_millis(40);
const REPAINT_FIRST_FOR: Duration = Duration::from_secs(5);
const REPAINT_EVERY: Duration = Duration::from_millis(250);
const REPAINT_FOR: Duration = Duration::from_secs(30);

/// Settings › Context menu › the rows programs paint themselves.
static ENABLED: AtomicBool = AtomicBool::new(false);

/// Turns the painting of these rows on or off (from the setting).
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

/// Whether the switch can be offered: on x64 only. An ARM64 rustyfiles loads ARM64 and ARM64X modules only, whose import tables
/// (with ARM64EC's own calls beside them) this was never tried on.
pub const fn available() -> bool {
    cfg!(target_arch = "x86_64")
}

/// How `ctxmenu` reads an owner-drawn row.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Mode {
    /// As before: a row with text is read as any other, one without is left out.
    Off,
    /// In rustyfiles: the row is listed as painted ([`crate::ctxmenu::ShellItem::painted`]) and a helper paints it.
    Helper,
    /// In the helper (and the probe example): the row is painted here.
    Here,
}

const MODE_UNSET: u8 = 0;
const MODE_HERE: u8 = 2;
static MODE: AtomicU8 = AtomicU8::new(MODE_UNSET);

pub(crate) fn mode() -> Mode {
    if MODE.load(Ordering::Relaxed) == MODE_HERE {
        Mode::Here
    } else if available() && ENABLED.load(Ordering::Relaxed) {
        Mode::Helper
    } else {
        Mode::Off
    }
}

/// The rows are painted in this process (the helper, and the probe example): call before the menu is built.
pub fn paint_here() {
    MODE.store(MODE_HERE, Ordering::Relaxed);
}

/// A row painted by its extension: its command id, its picture, and what it drew (see [`crate::menu_look::Drawn`]).
#[derive(Debug, Clone)]
pub struct Painted {
    pub id: u32,
    pub picture: ShellIcon,
    pub drawn: Vec<Drawn>,
}

/// What the helper is asked.
#[derive(Debug, Clone)]
pub struct Request {
    pub target: ShellTarget,
    pub extended: bool,
    pub defer: bool,
    pub look: Option<MenuLook>,
    pub picture_width: i32,
    pub ids: Vec<u32>,
    /// The extensions left out of the menu as it was built, for not answering (`menuskip`): with one more or one less, the rows'
    /// command ids would be others.
    pub left_out: Vec<windows::core::GUID>,
}

// ---- the parent's side ----------------------------------------------------------------------------------------------------------

struct Running {
    session: u64,
    child: std::process::Child,
    /// Kept open while the menu is: its end ends the helper.
    _stdin: std::process::ChildStdin,
    painted: std::sync::Arc<Mutex<Vec<Painted>>>,
}

static RUNNING: Mutex<Vec<Running>> = Mutex::new(Vec::new());

/// What the helper of each menu built lately would be asked, until the menu is shown ([`begin`]). A few: a menu built ahead while
/// the pointer rests on an item (Settings › Prepare the menu ahead) may be shown after another was built.
static PENDING: Mutex<Vec<(u64, Request)>> = Mutex::new(Vec::new());
const PENDING_KEPT: usize = 4;

/// Notes that rows `ids` of menu `session`, built for `target` with `extended` and `defer`, are to be painted by a helper when the menu
/// is shown (in the look and width the menu has now). Called on the thread that built the menu, as it is built: no process is started for a menu built ahead and
/// never shown.
pub(crate) fn note(session: u64, target: &ShellTarget, extended: bool, defer: bool, ids: Vec<u32>) {
    let request = Request {
        target: target.clone(),
        extended,
        defer,
        look: crate::menu_look::look(),
        picture_width: crate::ctxmenu::picture_width(),
        ids,
        left_out: crate::menuskip::left_out_here(),
    };
    let mut pending = PENDING.lock();
    pending.retain(|(s, _)| *s != session);
    pending.push((session, request));
    let extra = pending.len().saturating_sub(PENDING_KEPT);
    pending.drain(..extra);
}

/// Starts the helper that paints the rows of menu `session`, being shown (once: later calls do nothing). The helper of an older menu
/// is ended: one menu is open at a time. A helper that cannot start leaves the rows as they are. Starting a process takes a few
/// milliseconds: call off the interface thread.
pub fn begin(session: u64) {
    let Some(request) = ({
        let mut pending = PENDING.lock();
        pending.iter().position(|(s, _)| *s == session).map(|i| pending.remove(i).1)
    }) else {
        return;
    };
    let older: Vec<Running> = std::mem::take(&mut *RUNNING.lock());
    for r in older {
        end(r);
    }
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => return log::warn!("menu rows helper: {e}"),
    };
    match spawn(&exe, &request) {
        Ok((mut child, stdin, stdout)) => {
            let painted = std::sync::Arc::new(Mutex::new(Vec::new()));
            let sink = painted.clone();
            let reader = std::thread::Builder::new().name("rf-menu-rows-reader".into()).spawn(move || {
                // ends with the helper: its end, a crash included, or an answer that cannot be read
                let mut out = io::BufReader::new(stdout);
                while let Ok(p) = read_painted(&mut out) {
                    sink.lock().push(p);
                }
            });
            if reader.is_err() {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
            RUNNING.lock().push(Running { session, child, _stdin: stdin, painted });
        }
        Err(e) => log::warn!("menu rows helper: {e}"),
    }
}

/// The rows of menu `session` painted (again) since the last call, the latest painting of each.
pub fn take(session: u64) -> Vec<Painted> {
    let list = RUNNING.lock();
    let Some(r) = list.iter().find(|r| r.session == session) else { return Vec::new() };
    let mut new = std::mem::take(&mut *r.painted.lock());
    let mut out: Vec<Painted> = Vec::new();
    // (the latest of each row)
    for p in new.drain(..).rev() {
        if !out.iter().any(|o| o.id == p.id) {
            out.push(p);
        }
    }
    out
}

/// Ends the helper of menu `session` (the menu closed, or is no longer watched). It waits for the process to end: call off the
/// interface thread.
pub fn stop(session: u64) {
    PENDING.lock().retain(|(s, _)| *s != session);
    let mut list = RUNNING.lock();
    if let Some(i) = list.iter().position(|r| r.session == session) {
        let r = list.remove(i);
        drop(list);
        end(r);
    }
}

fn end(mut r: Running) {
    let _ = r.child.kill();
    let _ = r.child.wait();
}

/// For the probe example (which is not rustyfiles.exe): `exe` started as the helper for `request`, and its paintings for `wait`,
/// then it is ended. What rustyfiles does, without a menu on screen.
pub fn ask_helper(exe: &std::path::Path, request: &Request, wait: Duration) -> io::Result<Vec<Painted>> {
    let (mut child, stdin, stdout) = spawn(exe, request)?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = io::BufReader::new(stdout);
        while let Ok(p) = read_painted(&mut out) {
            if tx.send(p).is_err() {
                break;
            }
        }
    });
    let until = Instant::now() + wait;
    let mut got = Vec::new();
    while let Some(left) = until.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(left) {
            Ok(p) => got.push(p),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
            // (the helper ended)
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    Ok(got)
}

fn spawn(exe: &std::path::Path, request: &Request) -> io::Result<(std::process::Child, std::process::ChildStdin, std::process::ChildStdout)> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut child = Command::new(exe)
        .arg(ARG)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(io::Error::other("no pipes"));
    };
    let mut buf = Vec::new();
    write_request(&mut buf, request)?;
    if let Err(e) = stdin.write_all(&buf).and_then(|()| stdin.flush()) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(e);
    }
    Ok((child, stdin, stdout))
}

// ---- the helper's side ----------------------------------------------------------------------------------------------------------

pub fn is_arg(first: Option<&str>) -> bool {
    first == Some(ARG)
}

/// Runs the helper; the exit code of the process.
pub fn helper_main() -> i32 {
    // (the lock is let go at once: the thread below reads on)
    let Ok(request) = read_request(&mut io::stdin().lock()) else { return 2 };
    // the end of stdin ends the helper at once (the menu closed, or rustyfiles is gone), even while a painting hangs
    std::thread::spawn(move || {
        let mut rest = [0u8; 64];
        while matches!(io::stdin().lock().read(&mut rest), Ok(n) if n > 0) {}
        std::process::exit(0);
    });
    std::thread::spawn(|| {
        std::thread::sleep(LIFETIME);
        std::process::exit(0);
    });
    paint_here();
    crate::menu_look::set_look(request.look.clone());
    crate::ctxmenu::set_picture_width(request.picture_width);
    crate::menuskip::set_left_out(request.left_out.clone());
    let wanted = request.ids.clone();
    let out = io::stdout();
    let send = |rows: Vec<Painted>| -> bool {
        let mut buf = Vec::new();
        for p in rows.iter().filter(|p| wanted.contains(&p.id)) {
            if write_painted(&mut buf, p).is_err() {
                return false;
            }
        }
        let mut o = out.lock();
        o.write_all(&buf).and_then(|()| o.flush()).is_ok()
    };
    // built and painted on the shell thread (an apartment of its own with a message pump: an extension may post itself the news
    // that what it shows is ready)
    let Some(Ok((session, first))) = on_shell_thread(move |owner| paint_rows(owner, &request)) else { return 3 };
    let mut last: Vec<(u32, u64)> = first.iter().map(|p| (p.id, signature(&p.picture))).collect();
    if !send(first) {
        return 4;
    }
    let started = Instant::now();
    while started.elapsed() < REPAINT_FOR {
        std::thread::sleep(if started.elapsed() < REPAINT_FIRST_FOR { REPAINT_FIRST } else { REPAINT_EVERY });
        let Some(Ok(again)) = on_shell_thread(move |_| repaint_rows(session)) else { return 5 };
        let changed: Vec<Painted> = again
            .into_iter()
            .filter(|p| {
                let sig = signature(&p.picture);
                match last.iter_mut().find(|(id, _)| *id == p.id) {
                    Some((_, s)) if *s == sig => false,
                    Some((_, s)) => {
                        *s = sig;
                        true
                    }
                    None => {
                        last.push((p.id, sig));
                        true
                    }
                }
            })
            .collect();
        if !changed.is_empty() && !send(changed) {
            return 4;
        }
    }
    0
}

/// Builds the menu of `request` and paints its rows (this process paints them: [`paint_here`]). Call on an apartment thread with a
/// message pump (the shell thread), with its owner window: the helper does, and the probe example.
pub fn paint_rows(owner: windows::Win32::Foundation::HWND, request: &Request) -> anyhow::Result<(u64, Vec<Painted>)> {
    let (session, _) = crate::ctxmenu::build_ex(owner, &request.target, request.extended, request.defer)?;
    Ok((session, crate::ctxmenu::take_painted()))
}

/// In the helper (and the probe example): the rows of menu `session` painted again ([`crate::ctxmenu::repaint_owner_drawn`]). Call
/// on the thread that built it.
pub fn repaint_rows(session: u64) -> anyhow::Result<Vec<Painted>> {
    crate::ctxmenu::repaint_owner_drawn(session)
}

/// `f` on the shell thread, or `None` when it has not answered within [`LIMIT`].
fn on_shell_thread<R: Send + 'static>(f: impl FnOnce(windows::Win32::Foundation::HWND) -> R + Send + 'static) -> Option<R> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    crate::sta::run(move |owner| {
        let _ = tx.send(f(owner));
    });
    rx.recv_timeout(LIMIT).ok()
}

fn signature(p: &ShellIcon) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (p.width, p.height).hash(&mut h);
    p.bgra.hash(&mut h);
    h.finish()
}

// ---- the protocol ---------------------------------------------------------------------------------------------------------------

/// The most a picture may measure either way, a text may hold, and a row may have drawn: a longer answer is not read.
const MAX_SIDE: u32 = 4096;
const MAX_TEXT: u32 = 4096;
const MAX_DRAWN: u32 = 256;
const MAX_PATHS: u32 = 100_000;
const MAX_LEFT_OUT: u32 = 4096;

fn put_u32(w: &mut Vec<u8>, v: u32) {
    w.extend_from_slice(&v.to_le_bytes());
}

fn put_i32(w: &mut Vec<u8>, v: i32) {
    w.extend_from_slice(&v.to_le_bytes());
}

fn put_str(w: &mut Vec<u8>, s: &str) {
    put_u32(w, s.len() as u32);
    w.extend_from_slice(s.as_bytes());
}

fn put_path(w: &mut Vec<u8>, p: &std::path::Path) {
    use std::os::windows::ffi::OsStrExt;
    let units: Vec<u16> = p.as_os_str().encode_wide().collect();
    put_u32(w, units.len() as u32);
    for u in units {
        w.extend_from_slice(&u.to_le_bytes());
    }
}

fn put_picture(w: &mut Vec<u8>, p: &ShellIcon) {
    put_u32(w, p.width);
    put_u32(w, p.height);
    w.push(p.monochrome as u8);
    w.extend_from_slice(&p.bgra);
}

fn get_u8(r: &mut impl Read) -> io::Result<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}

fn get_u32(r: &mut impl Read) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn get_i32(r: &mut impl Read) -> io::Result<i32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(i32::from_le_bytes(b))
}

fn get_guid(r: &mut impl Read) -> io::Result<windows::core::GUID> {
    let mut b = [0u8; 16];
    r.read_exact(&mut b)?;
    Ok(windows::core::GUID::from_u128(u128::from_le_bytes(b)))
}

fn too_long() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "too long")
}

fn get_str(r: &mut impl Read) -> io::Result<String> {
    let n = get_u32(r)?;
    if n > MAX_TEXT {
        return Err(too_long());
    }
    let mut b = vec![0u8; n as usize];
    r.read_exact(&mut b)?;
    String::from_utf8(b).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "not UTF-8"))
}

fn get_path(r: &mut impl Read) -> io::Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    let n = get_u32(r)?;
    if n > 32_768 {
        return Err(too_long());
    }
    let mut b = vec![0u8; n as usize * 2];
    r.read_exact(&mut b)?;
    let units: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    Ok(PathBuf::from(std::ffi::OsString::from_wide(&units)))
}

fn get_picture(r: &mut impl Read) -> io::Result<ShellIcon> {
    let (width, height) = (get_u32(r)?, get_u32(r)?);
    if width > MAX_SIDE || height > MAX_SIDE {
        return Err(too_long());
    }
    let monochrome = get_u8(r)? != 0;
    let mut bgra = vec![0u8; (width * height * 4) as usize];
    r.read_exact(&mut bgra)?;
    Ok(ShellIcon { width, height, bgra, monochrome })
}

pub(crate) fn write_request(w: &mut Vec<u8>, q: &Request) -> io::Result<()> {
    let (kind, paths): (u8, Vec<&std::path::Path>) = match &q.target {
        ShellTarget::Items(v) => (0, v.iter().map(PathBuf::as_path).collect()),
        ShellTarget::One(p) => (1, vec![p.as_path()]),
        ShellTarget::Background(p) => (2, vec![p.as_path()]),
        ShellTarget::Desktop(p) => (3, vec![p.as_path()]),
    };
    w.push(kind);
    put_u32(w, paths.len() as u32);
    for p in paths {
        put_path(w, p);
    }
    w.push(q.extended as u8);
    w.push(q.defer as u8);
    match &q.look {
        Some(l) => {
            w.push(1);
            put_str(w, &l.font);
            put_i32(w, l.font_px);
            put_u32(w, l.text);
            put_u32(w, l.grey_text);
            put_i32(w, l.line_px);
            put_i32(w, l.icon_gap_px);
            put_i32(w, l.icon_px);
            put_u32(w, l.back);
        }
        None => w.push(0),
    }
    put_i32(w, q.picture_width);
    put_u32(w, q.ids.len() as u32);
    for id in &q.ids {
        put_u32(w, *id);
    }
    put_u32(w, q.left_out.len() as u32);
    for clsid in &q.left_out {
        w.extend_from_slice(&clsid.to_u128().to_le_bytes());
    }
    Ok(())
}

pub(crate) fn read_request(r: &mut impl Read) -> io::Result<Request> {
    let kind = get_u8(r)?;
    let n = get_u32(r)?;
    if n > MAX_PATHS {
        return Err(too_long());
    }
    let paths = (0..n).map(|_| get_path(r)).collect::<io::Result<Vec<_>>>()?;
    let target = match (kind, paths.len()) {
        (0, _) => ShellTarget::Items(paths),
        (1, 1) => ShellTarget::One(paths.into_iter().next().unwrap_or_default()),
        (2, 1) => ShellTarget::Background(paths.into_iter().next().unwrap_or_default()),
        (3, 1) => ShellTarget::Desktop(paths.into_iter().next().unwrap_or_default()),
        _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "target")),
    };
    let extended = get_u8(r)? != 0;
    let defer = get_u8(r)? != 0;
    let look = match get_u8(r)? {
        0 => None,
        _ => Some(MenuLook {
            font: get_str(r)?,
            font_px: get_i32(r)?,
            text: get_u32(r)?,
            grey_text: get_u32(r)?,
            line_px: get_i32(r)?,
            icon_gap_px: get_i32(r)?,
            icon_px: get_i32(r)?,
            back: get_u32(r)?,
        }),
    };
    let picture_width = get_i32(r)?;
    let n = get_u32(r)?;
    if n > 0x7FFF {
        return Err(too_long());
    }
    let ids = (0..n).map(|_| get_u32(r)).collect::<io::Result<Vec<_>>>()?;
    let n = get_u32(r)?;
    if n > MAX_LEFT_OUT {
        return Err(too_long());
    }
    let left_out = (0..n).map(|_| get_guid(r)).collect::<io::Result<Vec<_>>>()?;
    Ok(Request { target, extended, defer, look, picture_width, ids, left_out })
}

/// A painting: the row's command id, its picture, then what the extension drew, each a kind byte (0 a text: its box, whether it is
/// centred, the text; 1 a picture: where, and the picture).
pub(crate) fn write_painted(w: &mut Vec<u8>, p: &Painted) -> io::Result<()> {
    if p.picture.width > MAX_SIDE || p.picture.height > MAX_SIDE || p.drawn.len() as u32 > MAX_DRAWN {
        return Err(too_long());
    }
    put_u32(w, p.id);
    put_picture(w, &p.picture);
    put_u32(w, p.drawn.len() as u32);
    for d in &p.drawn {
        match d {
            Drawn::Text { x, top, right, bottom, text, centred } => {
                w.push(0);
                for v in [*x, *top, *right, *bottom] {
                    put_i32(w, v);
                }
                w.push(*centred as u8);
                let text: String = text.chars().take(MAX_TEXT as usize / 4).collect();
                put_str(w, &text);
            }
            Drawn::Picture { x, y, picture } => {
                if picture.width > MAX_SIDE || picture.height > MAX_SIDE {
                    return Err(too_long());
                }
                w.push(1);
                put_i32(w, *x);
                put_i32(w, *y);
                put_picture(w, picture);
            }
        }
    }
    Ok(())
}

pub(crate) fn read_painted(r: &mut impl Read) -> io::Result<Painted> {
    let id = get_u32(r)?;
    let picture = get_picture(r)?;
    let n = get_u32(r)?;
    if n > MAX_DRAWN {
        return Err(too_long());
    }
    let mut drawn = Vec::with_capacity(n as usize);
    for _ in 0..n {
        drawn.push(match get_u8(r)? {
            0 => {
                let (x, top, right, bottom) = (get_i32(r)?, get_i32(r)?, get_i32(r)?, get_i32(r)?);
                let centred = get_u8(r)? != 0;
                Drawn::Text { x, top, right, bottom, text: get_str(r)?, centred }
            }
            1 => {
                let (x, y) = (get_i32(r)?, get_i32(r)?);
                Drawn::Picture { x, y, picture: get_picture(r)? }
            }
            _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "drawn")),
        });
    }
    Ok(Painted { id, picture, drawn })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn icon(w: u32, h: u32, v: u8) -> ShellIcon {
        ShellIcon { width: w, height: h, bgra: vec![v; (w * h * 4) as usize], monochrome: false }
    }

    #[test]
    fn a_request_and_a_painting_come_out_as_they_went_in() {
        let look = MenuLook { font: "Segoe UI".into(), font_px: 14, text: 0x00FF_FFFF, grey_text: 0x0080_8080, line_px: 32, icon_gap_px: 12, icon_px: 16, back: 0x0020_2020 };
        let left_out = windows::core::GUID::from_u128(0xf3d06e7c_1e45_4a26_847e_f9fcdee59be0);
        let q = Request {
            target: ShellTarget::Items(vec![PathBuf::from(r"C:\Música\b corto.zip"), PathBuf::from(r"D:\x")]),
            extended: true,
            defer: true,
            look: Some(look.clone()),
            picture_width: 284,
            ids: vec![126, 130],
            left_out: vec![left_out],
        };
        let mut buf = Vec::new();
        write_request(&mut buf, &q).unwrap();
        let back = read_request(&mut buf.as_slice()).unwrap();
        assert!(matches!(&back.target, ShellTarget::Items(v) if v == &[PathBuf::from(r"C:\Música\b corto.zip"), PathBuf::from(r"D:\x")]));
        assert_eq!((back.extended, back.defer, back.look, back.picture_width, back.ids), (true, true, Some(look), 284, vec![126, 130]));

        let q = Request { target: ShellTarget::Background(PathBuf::from(r"C:\Programas")), look: None, ..q };
        let mut buf = Vec::new();
        write_request(&mut buf, &q).unwrap();
        let back = read_request(&mut buf.as_slice()).unwrap();
        assert!(matches!(&back.target, ShellTarget::Background(p) if p == &PathBuf::from(r"C:\Programas")));
        assert!(back.look.is_none());
        assert_eq!(back.left_out, [left_out]);

        let q = Request { target: ShellTarget::Desktop(PathBuf::from(r"C:\Desktop")), ..q };
        let mut buf = Vec::new();
        write_request(&mut buf, &q).unwrap();
        assert!(matches!(read_request(&mut buf.as_slice()).unwrap().target, ShellTarget::Desktop(p) if p == PathBuf::from(r"C:\Desktop")));

        let p = Painted {
            id: 126,
            picture: icon(3, 2, 7),
            drawn: vec![
                Drawn::Text { x: 30, top: 2, right: 280, bottom: 20, text: "Abriendo…".into(), centred: true },
                Drawn::Picture { x: 4, y: 3, picture: icon(2, 2, 9) },
            ],
        };
        // two in a row, as the reader gets them
        let mut buf = Vec::new();
        write_painted(&mut buf, &p).unwrap();
        write_painted(&mut buf, &Painted { id: 130, picture: icon(1, 1, 1), drawn: Vec::new() }).unwrap();
        let mut r = buf.as_slice();
        let a = read_painted(&mut r).unwrap();
        assert_eq!((a.id, a.picture.width, a.picture.height, a.picture.bgra.len(), a.drawn.len()), (126, 3, 2, 24, 2));
        assert!(matches!(&a.drawn[0], Drawn::Text { x: 30, text, centred: true, .. } if text == "Abriendo…"));
        assert!(matches!(&a.drawn[1], Drawn::Picture { x: 4, y: 3, picture } if picture.bgra == vec![9; 16]));
        assert_eq!(read_painted(&mut r).unwrap().id, 130);
        // the end of the helper's output (a crash included) is an error, not a painting
        assert!(read_painted(&mut r).is_err());
    }

    #[test]
    fn an_answer_cut_short_or_too_big_is_not_read() {
        let p = Painted { id: 5, picture: icon(4, 4, 1), drawn: Vec::new() };
        let mut buf = Vec::new();
        write_painted(&mut buf, &p).unwrap();
        // cut in the middle of the picture (the helper ended while writing)
        assert!(read_painted(&mut &buf[..20]).is_err());
        // a picture said to be 100000 px wide is not allocated
        let mut big = Vec::new();
        put_u32(&mut big, 5);
        put_u32(&mut big, 100_000);
        put_u32(&mut big, 100_000);
        assert!(read_painted(&mut big.as_slice()).is_err());
    }
}
