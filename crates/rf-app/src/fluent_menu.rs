//! The app's own context menu, drawn like Files / Windows 11 (Fluent): an optional row of
//! quick icon buttons on top (cut, copy, paste…), then icon + label + shortcut rows with
//! cascading submenus. The shell's own items arrive later into a lazy submenu ("Show more
//! options"), so the menu itself appears instantly.
//!
//! One menu is open at a time (a global); each window's workspace paints it when it is
//! for that window.
//!
//! Opened from a window that shows glass, the menu is the liquid look (`liquid`): every level is a popup on real glass
//! (`glass_watch::PopupGlass`, a plain fill until it runs), rows are 34 high, a ticked row has its tick at the leading edge and the
//! highlight is one capsule that glides from row to row.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName as L;
use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::glass_watch::{self, PopupGlass};
use crate::liquid::{self, Glide, Metrics};
use crate::theme::{self, Palette};

pub type Run = Rc<dyn Fn(&mut Window, &mut App)>;

#[derive(Clone)]
pub enum MenuIcon {
    None,
    Lucide(L),
    Tinted(L, Hsla),
    Image(Arc<RenderImage>),
    /// A monochrome shell mask (1-bit check-mark bitmap such as 7-Zip's logo), tinted in the
    /// menu's text colour when drawn so it fits both light and dark themes (issue 397).
    Mask(Arc<rf_win::ctxmenu::ShellIcon>),
    /// A colored dot (tags).
    Dot(Hsla),
    /// A whole row painted by a shell extension (an owner-drawn item: Bandizip's archive preview, Honeyview's thumbnail): shown in
    /// place of an icon and a label, as Explorer's menu shows it. Shared, as the extension may paint it again while the menu is
    /// open (`ctx_menu`: what it shows was not ready yet).
    Picture(PictureCell),
}

/// A picture row's picture, replaced when its extension paints it again.
pub type PictureCell = Rc<RefCell<Picture>>;

/// How far in, at most, a picture row's painting may start for it to be an icon put in the icons' column (menu pixels).
const ICON_LEAD_MAX: f32 = 24.;

/// A row an extension painted, in the menu's pixels.
#[derive(Clone)]
pub struct Picture {
    pub image: Arc<RenderImage>,
    pub w: f32,
    pub h: f32,
    /// Where its painting starts from the left (its icon, as a rule): put in the column of the other rows' icons.
    pub ink_x: f32,
    /// Its lines drawn again in the menu's own way, from what the extension drew (`rf_win::menu_look::Drawn`); empty: the
    /// picture is shown as it was painted.
    pub lines: Vec<DrawnLine>,
    /// The icon a line of its own without one gets (the extension's, from a row of its own in the menu).
    pub fallback_icon: Option<Arc<RenderImage>>,
}

/// A line of an extension's row as the menu draws it: indented as the extension indented it, with its icon in the icons' column and
/// its text in the menu's font; or an image (a thumbnail) on a line of its own.
#[derive(Clone)]
pub struct DrawnLine {
    pub indent: f32,
    pub icon: Option<Arc<RenderImage>>,
    pub text: Option<SharedString>,
    /// Written centred across the row (Bandizip's "Opening…"): no icon, no indent.
    pub centred: bool,
    pub image: Option<(Arc<RenderImage>, f32, f32)>,
}

impl DrawnLine {
    fn height(&self, m: &Metrics) -> f32 {
        match &self.image {
            Some((_, _, h)) => (h + 2. * PICTURE_PAD).max(m.row_h),
            None => m.row_h,
        }
    }
}

/// An extension's drawing (device pixels) as the menu's lines (menu pixels at `scale`): each text a line, with the icon beside it on
/// its left; each image a line; in the order they were drawn from the top, indented as far as they were from the line furthest left.
fn drawn_lines(drawn: &[rf_win::menu_look::Drawn], row_w: i32, scale: f32, fallback: Option<&Arc<RenderImage>>, cx: &mut App) -> Vec<DrawnLine> {
    use rf_win::menu_look::Drawn;
    let is_icon = |p: &rf_win::ctxmenu::ShellIcon| p.width <= 32 && p.height <= 32;
    let mut icons: Vec<(i32, i32, &rf_win::ctxmenu::ShellIcon)> =
        drawn.iter().filter_map(|d| if let Drawn::Picture { x, y, picture } = d { is_icon(picture).then_some((*x, *y, picture)) } else { None }).collect();
    // (top, where its icon column starts, the line)
    let mut lines: Vec<(i32, Option<i32>, DrawnLine)> = Vec::new();
    for d in drawn {
        match d {
            Drawn::Text { x, top, right, bottom, text, centred } => {
                // its icon: on its line, the nearest on its left
                let ix = icons
                    .iter()
                    .enumerate()
                    .filter(|(_, (ix, iy, p))| *iy < *bottom && iy + p.height as i32 > *top && *ix < *x)
                    .max_by_key(|(_, (ix, _, _))| *ix)
                    .map(|(i, _)| i);
                let icon = ix.map(|i| icons.remove(i));
                // centred across the row, asked for (DT_CENTER) or placed so by the extension (Bandizip's "Opening…")
                let middle = (x + right) / 2;
                let centred = *centred || (icon.is_none() && *x > 32 && (middle - row_w / 2).abs() <= (row_w / 40).max(6));
                // where its icon is, or would be: a text without one starts an icon's width and a pixel after it
                let slot = icon.map(|(ix, _, _)| ix).unwrap_or(x - (16. * scale) as i32 - 1);
                let line = DrawnLine {
                    indent: 0.,
                    icon: icon.and_then(|(_, _, p)| shell_icon(p, cx)),
                    text: Some(text.trim().to_string().into()),
                    centred,
                    image: None,
                };
                lines.push(((top + bottom) / 2, (!centred).then_some(slot), line));
            }
            Drawn::Picture { x, y, picture } if !is_icon(picture) => {
                if let Some(img) = shell_icon(picture, cx) {
                    let line = DrawnLine {
                        indent: 0.,
                        icon: None,
                        text: None,
                        centred: false,
                        image: Some((img, picture.width as f32 / scale, picture.height as f32 / scale)),
                    };
                    // (in the text's column, after the line's icon: not indented)
                    lines.push((y + picture.height as i32 / 2, None, line));
                }
            }
            _ => {}
        }
    }
    let left = lines.iter().filter_map(|(_, slot, _)| *slot).min().unwrap_or(0);
    for (_, slot, line) in lines.iter_mut() {
        if let Some(slot) = slot {
            line.indent = (*slot - left) as f32 / scale;
        }
    }
    // in the order they stand from the top (by their middles: Honeyview's thumbnail starts higher than its title but is below it)
    lines.sort_by_key(|(middle, _, _)| *middle);
    let mut lines: Vec<DrawnLine> = lines.into_iter().map(|(_, _, l)| l).collect();
    // the first line, the row's title (Bandizip's "Archive preview", Honeyview's "View with Honeyview"), takes the extension's own
    // icon from its row in the menu, where there is one
    if let Some(first) = lines.first_mut().filter(|l| !l.centred && l.image.is_none() && l.indent == 0.)
        && let Some(icon) = fallback
    {
        first.icon = Some(icon.clone());
    }
    lines
}

impl Picture {
    /// From a shell picture (device pixels, premultiplied BGRA), at the menus' scale.
    pub fn of(
        picture: &rf_win::ctxmenu::ShellIcon,
        drawn: &[rf_win::menu_look::Drawn],
        fallback_icon: Option<Arc<RenderImage>>,
        cx: &mut App,
    ) -> Option<Picture> {
        let image = shell_icon(picture, cx)?;
        let lines = drawn_lines(drawn, picture.width as i32, menu_scale(), fallback_icon.as_ref(), cx);
        let scale = menu_scale();
        let w = picture.width as usize;
        let inked = |x: usize| picture.bgra.chunks_exact(4).skip(x).step_by(w).any(|px| px[3] > 0);
        // where the painting starts, and its first piece (its icon, as a rule): an icon narrower than the icon box stands centred in
        // it, as in the other rows, so the box's start is what lines up
        let first = (0..w).find(|&x| inked(x)).unwrap_or(0);
        let end = (first..w).find(|&x| !inked(x) && !inked((x + 1).min(w - 1))).unwrap_or(w);
        let icon_box = 16. * scale;
        let ink = if ((end - first) as f32) < icon_box { (first + end) as f32 / 2. - icon_box / 2. } else { first as f32 }.max(0.) / scale;
        // (only a start near the left edge is an icon to line up; one further in is a text placed on its own, as Bandizip's
        // centred "Opening…", and stays where it is)
        let ink_x = if ink <= ICON_LEAD_MAX { ink } else { 0. };
        Some(Picture { image, w: picture.width as f32 / scale, h: picture.height as f32 / scale, ink_x, lines, fallback_icon })
    }
}

/// Draws the open menu again (a picture row's picture changed).
pub fn refresh_open(cx: &mut App) {
    if let Some(h) = host(cx) {
        h.view.update(cx, |_, cx| cx.notify());
    }
}

#[derive(Clone)]
pub enum Sub {
    Items(Rc<Vec<Item>>),
    /// Filled in later through [`MenuView::set_pending`] under `key` (shell items); until
    /// then `fallback` is shown, or a "Loading…" row.
    Pending { key: &'static str, fallback: Option<Rc<Vec<Item>>> },
}

/// A small button at the leading edge of a row: a second way to do the row's thing ("Open in Terminal as
/// administrator" as a button beside "Open in Terminal" instead of a row of its own). Its tooltip says what it does; `magic` sends a
/// light through the icon's lines now and then (none while animations are off).
#[derive(Clone)]
pub struct Side {
    pub icon: L,
    pub tip: SharedString,
    pub magic: bool,
    pub run: Run,
}

#[derive(Clone)]
pub enum Item {
    Action {
        label: SharedString,
        icon: MenuIcon,
        hint: Option<SharedString>,
        mnemonic: Option<char>,
        enabled: bool,
        checked: bool,
        run: Run,
        side: Option<Side>,
    },
    Sub {
        /// Shown at the row's end, where an action shows its shortcut ("Shift" on "Show more options" in a short menu).
        hint: Option<SharedString>,
        mnemonic: Option<char>,
        label: SharedString,
        icon: MenuIcon,
        items: Sub,
        /// What a click on the row itself does (the submenu still opens on hover and with the right arrow). "Sıkıştır" compresses
        /// in the default format with a click (Discord: "be able to just click compress from the get-go").
        click: Option<Run>,
    },
    Separator,
    /// One row with two commands side by side, each its own half (rotate left and right: one row, two
    /// columns). The keyboard takes the row as one: Enter does the right half.
    Pair {
        left: Half,
        right: Half,
    },
}

/// One half of an [`Item::Pair`].
#[derive(Clone)]
pub struct Half {
    pub label: SharedString,
    pub icon: L,
    pub run: Run,
}

impl Half {
    pub fn new(label: impl Into<SharedString>, icon: L, run: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        Half { label: label.into(), icon, run: Rc::new(run) }
    }
}

impl Item {
    pub fn action(label: impl Into<SharedString>, icon: MenuIcon, run: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        Item::Action { label: label.into(), icon, hint: None, mnemonic: None, enabled: true, checked: false, run: Rc::new(run), side: None }
    }
    /// The row gets a small button at its leading edge (see [`Side`]); the level makes room for it in every row.
    pub fn side(mut self, icon: L, tip: impl Into<SharedString>, magic: bool, run: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        if let Item::Action { side, .. } = &mut self {
            *side = Some(Side { icon, tip: tip.into(), magic, run: Rc::new(run) });
        }
        self
    }
    pub fn sub(label: impl Into<SharedString>, icon: MenuIcon, items: Vec<Item>) -> Self {
        Item::Sub { hint: None, mnemonic: None, label: label.into(), icon, items: Sub::Items(Rc::new(items)), click: None }
    }
    /// A submenu whose row does `run` when it is clicked.
    pub fn sub_click(label: impl Into<SharedString>, icon: MenuIcon, items: Vec<Item>, run: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        Item::Sub { hint: None, mnemonic: None, label: label.into(), icon, items: Sub::Items(Rc::new(items)), click: Some(Rc::new(run)) }
    }
    pub fn hint(mut self, h: impl Into<SharedString>) -> Self {
        if let Item::Action { hint, .. } = &mut self {
            *hint = Some(h.into());
        }
        self
    }
    pub fn mnemonic(mut self, key: Option<char>) -> Self {
        match &mut self {
            Item::Action { mnemonic, .. } | Item::Sub { mnemonic, .. } => *mnemonic = key,
            Item::Separator | Item::Pair { .. } => {}
        }
        self
    }
    pub(crate) fn mnemonic_char(&self) -> Option<char> {
        match self {
            Item::Action { enabled: true, mnemonic, .. } | Item::Sub { mnemonic, .. } => *mnemonic,
            _ => None,
        }
    }
    pub fn enabled(mut self, on: bool) -> Self {
        if let Item::Action { enabled, .. } = &mut self {
            *enabled = on;
        }
        self
    }
    pub fn checked(mut self, on: bool) -> Self {
        if let Item::Action { checked, .. } = &mut self {
            *checked = on;
        }
        self
    }
    fn height(&self, m: &Metrics) -> f32 {
        match self {
            Item::Separator => m.sep_h,
            Item::Action { icon: MenuIcon::Picture(cell), .. } => {
                let pic = cell.borrow();
                // as tall as its extension measured it, once, as a Windows menu does: Bandizip measures the room of its list (in the
                // menu's rows) and paints in it, "Opening…" in the middle while it reads the archive, then the list
                if pic.lines.is_empty() { (pic.h + 2. * PICTURE_PAD).max(m.row_h) } else { lines_room(&pic, m).1.max(m.row_h) }
            }
            _ => m.row_h,
        }
    }
    fn selectable(&self) -> bool {
        match self {
            Item::Separator => false,
            Item::Action { enabled, .. } => *enabled,
            Item::Sub { .. } => true,
            Item::Pair { .. } => true,
        }
    }
}

pub struct Quick {
    pub icon: L,
    pub tip: SharedString,
    pub enabled: bool,
    pub run: Run,
    /// Its access key (lower case): pressed while the menu is open it runs the button, as the letter of Explorer's row does.
    pub key: Option<char>,
}

impl Quick {
    pub fn new(icon: L, tip: impl Into<SharedString>, enabled: bool, run: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        Self { icon, tip: tip.into(), enabled, run: Rc::new(run), key: None }
    }

    pub fn key(mut self, key: char) -> Self {
        self.key = Some(key);
        self
    }
}

#[derive(Default)]
pub struct Menu {
    pub quick: Vec<Quick>,
    pub items: Vec<Item>,
}

/// State of the lazy submenu.
pub enum Pending {
    Ready(Rc<Vec<Item>>),
    Failed,
}

/// Above and below a picture row shown as it was painted (`MenuIcon::Picture`), and at its sides.
const PICTURE_PAD: f32 = 2.;

/// Where an extension's lines ([`DrawnLine`]) stand in the room it measured for its row (`pic.h`, measured once, as a Windows menu
/// measures a row): the gap above the first line, and the row's height. See [`lines_frame`].
fn lines_room(pic: &Picture, m: &Metrics) -> (f32, f32) {
    let lines: f32 = pic.lines.iter().map(|l| l.height(m)).sum();
    lines_frame(pic.h, lines, m.row_h, menu_scale())
}

/// The room an extension measured (`room`) is lines of the menu's row height (`row_h`: it measured with it, as `note_scale` hands
/// it over) and a frame round them: Bandizip measures seven lines and 7 px, writes its first line 2 px down and leaves 5 below it.
/// The frame is split evenly above and below the lines (`lines`, their height together), as a row's text is centred in it, in whole
/// device pixels at `scale`: an odd frame gets one pixel more, the room is never made smaller than measured. The lines the extension
/// left empty (an archive of two files, in its room for six) stay at the bottom, as it paints them. Gives the gap above the first
/// line and the row's height.
fn lines_frame(room: f32, lines: f32, row_h: f32, scale: f32) -> (f32, f32) {
    let device = |v: f32| (v * scale).round() as i32;
    let (room, lines) = (device(room).max(device(lines)), device(lines));
    let frame = (room - lines) % device(row_h).max(1);
    let even = frame + frame % 2;
    (even as f32 / 2. / scale, (room - frame + even) as f32 / scale)
}

/// The scale of the window the last menu was opened from (as f32 bits): shell extensions paint owner-drawn rows in device pixels.
static MENU_SCALE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x3F80_0000);

/// The scale of the window the last menu was opened from (1.0 before any).
pub fn menu_scale() -> f32 {
    f32::from_bits(MENU_SCALE.load(std::sync::atomic::Ordering::Relaxed)).max(0.5)
}

/// A row's padding at its leading edge, and the gap between its columns (`row_content`): where its icon's column starts.
fn row_padding() -> f32 {
    if crate::settings::compact_menus() { 8. } else { 12. }
}

/// [`note_scale`], from a window as it is drawn, when its scale, theme, text size or font changed since the last time: a menu can
/// be built ahead of a right click (Settings › "Prepare the menu ahead"), before any opens from it.
pub fn note_look(window: &Window, cx: &App) {
    static LAST: std::sync::Mutex<Option<(u32, bool, bool, bool, u32, String)>> = std::sync::Mutex::new(None);
    let key = (
        window.scale_factor().to_bits(),
        Palette::for_window(window).dark,
        crate::settings::compact_menus(),
        context_liquid(window, cx),
        f32::from(window.rem_size()).to_bits(),
        gpui_kit::component::theme::Theme::global(cx).font_family.to_string(),
    );
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.as_ref() != Some(&key) {
        *last = Some(key);
        note_scale(window, cx);
    }
}

/// Notes the scale and the look of `window`, where menus open, for the rows shell extensions paint themselves: how wide, in device
/// pixels, such a row is to be (one that takes the menu's width), and the font and colours they are to paint with
/// (`rf_win::menu_look`: they ask Windows for the menu's, and are answered with ours).
pub fn note_scale(window: &Window, cx: &App) {
    let scale = window.scale_factor();
    MENU_SCALE.store(scale.to_bits(), std::sync::atomic::Ordering::Relaxed);
    let width = menu_w() - 2. * liquid::metrics(false).pad_x - row_padding();
    rf_win::ctxmenu::set_picture_width((width * scale).round() as i32);
    let p = Palette::for_window(window);
    let colorref = |c: Hsla| {
        let c = gpui_kit::Rgba::from(c);
        let byte = |v: f32| (v.clamp(0., 1.) * 255.).round() as u32;
        byte(c.r) | byte(c.g) << 8 | byte(c.b) << 16
    };
    let text_px = if crate::settings::compact_menus() { 12. } else { f32::from(rems(0.875).to_pixels(window.rem_size())) };
    rf_win::menu_look::set_look(Some(rf_win::menu_look::MenuLook {
        // (the theme's font: the window's text style can be gpui's own default when it is read here)
        font: gpui_kit::component::theme::Theme::global(cx).font_family.to_string(),
        font_px: (text_px * scale).round() as i32,
        // (the rows of the look the file list's context menu has: an extension measures its row in them, `lines_frame`)
        line_px: (liquid::metrics(context_liquid(window, cx)).row_h * scale).round() as i32,
        icon_gap_px: (row_padding() * scale).round() as i32,
        icon_px: (16. * scale).round() as i32,
        text: colorref(p.text),
        grey_text: colorref(p.text_tertiary),
        back: colorref(p.card_bg),
    }));
}

/// The menu's width: narrower with compact menus, whose text is smaller.
fn menu_w() -> f32 {
    if crate::settings::compact_menus() { 280. } else { 300. }
}
/// The quick bar's height: lower with compact menus.
fn quick_h() -> f32 {
    if crate::settings::compact_menus() { 37. } else { 45. }
}
const EDGE: f32 = 8.;
const HOVER_DELAY: Duration = Duration::from_millis(220);

pub struct MenuView {
    quick: Vec<Quick>,
    root: Rc<Vec<Item>>,
    /// Bumped by `set_root` (the root popup must be rebuilt).
    root_gen: u64,
    pos: Point<Pixels>,
    /// `open[d]` = index of the open submenu row in level `d`.
    open: Vec<usize>,
    /// Keyboard highlight: (level, index).
    hl: Option<(usize, usize)>,
    pending: std::collections::HashMap<&'static str, Pending>,
    /// Rows held back until their lazy items arrive (`hold_back`): added at the end, after a line, only when something came.
    held: std::collections::HashMap<&'static str, Item>,
    hover_gen: u64,
    focus: FocusHandle,
    /// Set when the levels live in their own Acrylic popup windows.
    popup: Option<PopupState>,
    /// The menu was opened from a window that shows glass (or from a popup that does): the liquid look, whose rows have other
    /// measures, so the layout reads it too.
    liquid: bool,
    /// File-list context menus use Explorer-style icons when that theme is enabled.
    explorer_context: bool,
    /// Windows' own glyphs for the menu's pictures: in the Explorer look, or asked for on their own (issue 407).
    windows_icons: bool,
    background: WindowBackgroundAppearance,
    /// Some popups borrow the Explorer surface while keeping the app's original icons.
    original_icons: bool,
    /// The highlight capsule of each level (keyed by the path of open submenus that leads to it), drawn at every paint of that level.
    glides: RefCell<BTreeMap<Vec<usize>, Glide>>,
    /// The scroll of each level's list (a level taller than the screen scrolls): a submenu opens beside its row where the row is now.
    scrolls: RefCell<Vec<ScrollHandle>>,
}

/// Popup mode: each level is a borderless Acrylic window (the material of Windows 11 menus),
/// positioned in screen space so menus are not clipped by the app window.
struct PopupState {
    /// Where the menu was opened, in screen (logical) coordinates.
    anchor: Point<Pixels>,
    /// The display the menu must stay on.
    area: Bounds<Pixels>,
    /// That display, named to every level window (`theme::popup_display`, issue 47).
    display: Option<DisplayId>,
    /// Open level windows with the layout key they were built for (shared with `Host`, so
    /// closing never has to read the view, which may be the one being updated).
    wins: Wins,
}

/// Identifies what a level window shows; a different key means the window is rebuilt.
#[derive(Clone, PartialEq)]
struct LevelKey {
    root_gen: u64,
    path: Vec<usize>,
    bounds: Bounds<Pixels>,
}

type Wins = Rc<std::cell::RefCell<Vec<(AnyWindowHandle, LevelKey)>>>;

/// How often an open pop-up menu is looked at from outside (`watch_orphan`).
const ORPHAN_LOOK: Duration = Duration::from_millis(120);

#[derive(Clone)]
struct HostState {
    main: AnyWindowHandle,
    view: Entity<MenuView>,
    /// Focus to give back on close — kept here, not in the view, so closing from inside the
    /// menu's own handlers never has to read the view being updated.
    restore: Option<FocusHandle>,
    popup: bool,
    wins: Wins,
    on_dismiss: Rc<RefCell<Option<Box<dyn FnOnce(&mut App)>>>>,
}

struct Host(Option<HostState>);
impl Global for Host {}

fn host(cx: &App) -> Option<HostState> {
    cx.try_global::<Host>().and_then(|h| h.0.clone())
}

/// Opens `menu` at `pos` (window coordinates), replacing any open menu.
pub fn show(menu: Menu, pos: Point<Pixels>, window: &mut Window, cx: &mut App) -> Entity<MenuView> {
    show_ex(menu, pos, None, false, false, None, window, cx)
}

/// Whether a file list's context menu opened from `window` has the liquid look ([`show_context`]: the menu's material, the window's
/// glass, the Explorer look).
fn context_liquid(window: &Window, cx: &App) -> bool {
    let s = cx.global::<crate::settings::Settings>();
    let auto_liquid = crate::glass::liquid(crate::look::window::hwnd_of(window));
    s.menu_material.resolve(auto_liquid, s.windows_file_explorer_theme, crate::settings::materials_available()).0
}

/// Opens a file-list context menu with Explorer-style icons when its theme is enabled.
pub fn show_context(menu: Menu, pos: Point<Pixels>, window: &mut Window, cx: &mut App) -> Entity<MenuView> {
    let explorer_context = cx.global::<crate::settings::Settings>().windows_file_explorer_theme;
    show_ex(menu, pos, None, explorer_context, false, None, window, cx)
}

/// [`show_context`] with the lazy submenu `hold` held back from the start (see [`MenuView::hold_back`]): taken out before the menu's
/// window is made, so the window does not open with the row's height and then shrink (issue 368).
pub fn show_context_holding(menu: Menu, pos: Point<Pixels>, hold: &'static str, window: &mut Window, cx: &mut App) -> Entity<MenuView> {
    let explorer_context = cx.global::<crate::settings::Settings>().windows_file_explorer_theme;
    show_ex(menu, pos, None, explorer_context, false, Some(hold), window, cx)
}

/// Opens a file-list context menu with the original app icons.
pub fn show_context_original_icons(menu: Menu, pos: Point<Pixels>, window: &mut Window, cx: &mut App) -> Entity<MenuView> {
    let explorer_context = cx.global::<crate::settings::Settings>().windows_file_explorer_theme;
    show_ex(menu, pos, None, explorer_context, true, None, window, cx)
}

/// Desktop menus match the Dock's glass in Automatic mode, even when their own window has no glass.
pub fn show_on_glass(menu: Menu, pos: Point<Pixels>, window: &mut Window, cx: &mut App) -> Entity<MenuView> {
    show_ex(menu, pos, Some(crate::settings::materials_available()), false, false, None, window, cx)
}

fn show_ex(
    menu: Menu,
    pos: Point<Pixels>,
    auto_liquid: Option<bool>,
    explorer_context: bool,
    original_icons: bool,
    hold: Option<&'static str>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<MenuView> {
    if host(cx).is_some() {
        close(window, cx);
    }
    note_scale(window, cx);
    let material = cx.global::<crate::settings::Settings>().menu_material;
    let auto_liquid = auto_liquid.unwrap_or_else(|| crate::glass::liquid(crate::look::window::hwnd_of(window)));
    let (liquid, background) = material.resolve(auto_liquid, explorer_context, crate::settings::materials_available());
    let restore = window.focused(cx);
    let main = window.window_handle();
    let view = cx.new(|cx| MenuView {
        quick: menu.quick,
        root: Rc::new(menu.items),
        root_gen: 0,
        pos,
        open: Vec::new(),
        hl: None,
        pending: Default::default(),
        held: Default::default(),
        hover_gen: 0,
        focus: cx.focus_handle(),
        popup: None,
        liquid,
        explorer_context,
        windows_icons: explorer_context || cx.global::<crate::settings::Settings>().menu_windows_icons,
        background,
        original_icons,
        glides: RefCell::new(BTreeMap::new()),
        scrolls: RefCell::new(Vec::new()),
    });
    if let Some(key) = hold {
        view.update(cx, |m, _| m.hold_back(key));
    }
    if !cx.global::<crate::settings::Settings>().menu_side_buttons {
        view.update(cx, |m, _| m.root = Rc::new(expand_sides((*m.root).clone())));
    }

    // Acrylic popups (Windows 11); RF_INWINDOW_MENU=1 or a failure falls back to drawing the
    // menu inside the window.
    if std::env::var_os("RF_INWINDOW_MENU").is_none() {
        let anchor = window.bounds().origin + pos;
        let area = window.display(cx).map(|d| d.bounds()).unwrap_or_else(|| window.bounds());
        let display = crate::theme::popup_display(window, cx);
        let wins: Wins = Default::default();
        view.update(cx, |m, _| m.popup = Some(PopupState { anchor, area, display, wins: wins.clone() }));
        cx.set_global(Host(Some(HostState { main, view: view.clone(), restore: restore.clone(), popup: true, wins, on_dismiss: Default::default() })));
        gpui_windows::KEEP_ACTIVE_LOOK.store(true, std::sync::atomic::Ordering::Relaxed);
        if sync_popups(&view, cx) {
            // follow level changes (submenus opening, shell items arriving)
            cx.observe(&view, |view, cx| {
                if host(cx).is_some_and(|h| h.view == view) {
                    sync_popups(&view, cx);
                }
            })
            .detach();
            watch_orphan(view.clone(), cx);
            return view;
        }
        log::warn!("menu: popup window failed, drawing in-window");
        gpui_windows::KEEP_ACTIVE_LOOK.store(false, std::sync::atomic::Ordering::Relaxed);
        view.update(cx, |m, _| m.popup = None);
    }
    cx.set_global(Host(Some(HostState { main, view: view.clone(), restore, popup: false, wins: Default::default(), on_dismiss: Default::default() })));
    window.focus(&view.read(cx).focus.clone(), cx);
    window.refresh();
    view
}

/// Whether any menu is open (toolbar buttons hide their tooltips meanwhile).
pub fn is_open(cx: &App) -> bool {
    host(cx).is_some()
}

/// Whether an open menu belongs to `window`.
pub fn is_open_for(window: WindowId, cx: &App) -> bool {
    host(cx).is_some_and(|h| h.main.window_id() == window)
}

/// Runs `f` if the open menu for `window` closes without giving focus back to `window`
/// (e.g. the user clicked outside into another window).
pub fn on_dismiss_for(window: WindowId, f: impl FnOnce(&mut App) + 'static, cx: &mut App) {
    if let Some(h) = host(cx).filter(|h| h.main.window_id() == window) {
        *h.on_dismiss.borrow_mut() = Some(Box::new(f));
    }
}

/// The open in-window menu, if it belongs to `window` (the workspace paints it as its top layer).
pub fn current(window: &Window, cx: &App) -> Option<Entity<MenuView>> {
    let h = host(cx)?;
    (!h.popup && h.main == window.window_handle()).then_some(h.view)
}

/// The screen rectangle of a window of ours (device px); `None` when it is gone.
fn screen_rect(w: AnyWindowHandle, cx: &mut App) -> Option<rf_win::dock::layout::Rect> {
    let hwnd = w.update(cx, |_, window, _| crate::look::window::hwnd_of(window)).ok()?;
    let mut r = windows::Win32::Foundation::RECT::default();
    // SAFETY: a plain read of a window's rectangle.
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(windows::Win32::Foundation::HWND(hwnd as *mut _), &mut r).ok()? };
    Some(rf_win::dock::layout::Rect { left: r.left, top: r.top, right: r.right, bottom: r.bottom })
}

/// Whether the window in front belongs to this process.
fn front_is_ours() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    // SAFETY: plain reads.
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            // (nothing is in front for the moment between two windows: not another program's)
            return true;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(fg, Some(&mut pid));
        pid == windows::Win32::System::Threading::GetCurrentProcessId()
    }
}

/// Watches an open pop-up menu from outside and puts it away when the usual way cannot (`geo::menu_orphaned`: a menu whose window
/// never got the foreground is never told that it lost it). A look every [`ORPHAN_LOOK`] while this menu is the open one; nothing
/// runs once it is closed.
fn watch_orphan(view: Entity<MenuView>, cx: &mut App) {
    use rf_win::dock::panel as geo;
    let opened = Instant::now();
    cx.spawn(async move |cx| {
        let mut was_down = geo::any_button_down();
        loop {
            cx.background_executor().timer(ORPHAN_LOOK).await;
            let go_on = cx.update(|cx| {
                let Some(h) = host(cx).filter(|h| h.view == view && h.popup) else { return false };
                let down = geo::any_button_down();
                let pressed = down && !std::mem::replace(&mut was_down, down);
                was_down = down;
                let wins: Vec<AnyWindowHandle> = h.wins.borrow().iter().map(|w| w.0).collect();
                // (a press counts as outside only when every window of the menu could be asked and none holds the pointer)
                let outside = pressed
                    && geo::cursor().is_some_and(|c| {
                        let rects: Vec<_> = wins.iter().filter_map(|w| screen_rect(*w, cx)).collect();
                        rects.len() == wins.len() && !rects.iter().any(|r| r.contains(c.0, c.1))
                    });
                if geo::menu_orphaned(outside, front_is_ours(), opened.elapsed().as_millis() as u64) {
                    log::info!("menu: put away by its watch (it was not the window in front)");
                    let _ = h.main.update(cx, |_, window, cx| close_inner(false, window, cx));
                    return false;
                }
                true
            });
            if !go_on {
                break;
            }
        }
    })
    .detach();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AfterClose {
    Restore,
    RefreshMain,
    DismissOwner,
}

fn after_close(restore_window: bool, main_is_active: bool) -> AfterClose {
    if restore_window {
        AfterClose::Restore
    } else if main_is_active {
        AfterClose::RefreshMain
    } else {
        AfterClose::DismissOwner
    }
}

/// Closes the open menu (if any) and gives focus back. `window` is the window whose handler
/// asks (the app window, or one of the menu's own popups).
pub fn close(window: &mut Window, cx: &mut App) {
    close_inner(true, window, cx);
}

fn close_inner(restore_window: bool, window: &mut Window, cx: &mut App) {
    let Some(h) = host(cx) else { return };
    cx.set_global(Host(None));
    if !h.popup {
        if let Some(f) = h.restore {
            window.focus(&f, cx);
        }
        window.refresh();
        return;
    }
    gpui_windows::KEEP_ACTIVE_LOOK.store(false, std::sync::atomic::Ordering::Relaxed);
    let wins: Vec<AnyWindowHandle> = h.wins.borrow().iter().map(|w| w.0).collect();
    // after the current update: a window can't be removed while it is the one being updated
    cx.defer(move |cx| {
        for w in wins {
            let _ = w.update(cx, |_, window, _| window.remove_window());
        }
        // A menu opened meanwhile (a right click on another file while this one was open, which closes this one first): the app's
        // window is not activated again, that took the new menu's windows out of the front and so closed the new menu at once
        // (issue 203: "Right-clicking on another file ... only dismisses the previous context menu").
        if host(cx).is_some() {
            return;
        }
        match after_close(restore_window, cx.active_window() == Some(h.main)) {
            AfterClose::Restore => {
                let hwnd = h.main
                    .update(cx, |_, window, cx| {
                        if let Some(f) = &h.restore {
                            window.focus(f, cx);
                        }
                        window.refresh();
                        crate::look::window::hwnd_of(window)
                    })
                    .unwrap_or(0);
                if hwnd != 0 {
                    cx.spawn(async move |_| rf_win::window::bring_to_front_quietly(hwnd)).detach();
                }
            }
            AfterClose::RefreshMain => {
                let _ = h.main.update(cx, |_, window, _| window.refresh());
            }
            AfterClose::DismissOwner => {
                if let Some(cb) = h.on_dismiss.borrow_mut().take() {
                    cb(cx);
                }
            }
        }
    });
}

/// Whether closing a menu after running a command should re-activate the window that owned the menu.
/// Skipped if another menu opened meanwhile (issue 203) or if the command opened a new window
/// (issue 658: GPUI's `activate_window()` runs asynchronously on the next loop turn and would pull
/// focus back from the newly opened window).
fn should_reactivate_menu_owner<T: PartialEq>(menu_reopened: bool, before: &[T], now: &[T]) -> bool {
    !menu_reopened && !now.iter().any(|id| !before.contains(id))
}

/// Runs a menu command in the app window (never in a popup), after the menu is gone.
fn run_in_main(run: Run, window: &mut Window, cx: &mut App) {
    let Some(h) = host(cx) else {
        run(window, cx);
        return;
    };
    if !h.popup {
        close(window, cx);
        run(window, cx);
        return;
    }
    let before: Vec<WindowId> = cx.windows().into_iter().map(|w| w.window_id()).collect();
    cx.set_global(Host(None));
    gpui_windows::KEEP_ACTIVE_LOOK.store(false, std::sync::atomic::Ordering::Relaxed);
    let wins: Vec<AnyWindowHandle> = h.wins.borrow().iter().map(|w| w.0).collect();
    let main = h.main;
    let restore = h.restore;
    cx.defer(move |cx| {
        for w in wins {
            let _ = w.update(cx, |_, window, _| window.remove_window());
        }
        let _ = main.update(cx, |_, window, cx| {
            if let Some(f) = &restore {
                window.focus(f, cx);
            }
            window.refresh();
            run(window, cx);
        });
        // Two-step defer: runs after commands that defer opening a new window (OpenInNewWindow,
        // sidebar menu, detach_tab) and after dispatched actions whose handlers defer it (NewWindow).
        cx.defer(move |cx| {
            cx.defer(move |cx| {
                let now: Vec<WindowId> = cx.windows().into_iter().map(|w| w.window_id()).collect();
                if should_reactivate_menu_owner(host(cx).is_some(), &before, &now) {
                    let hwnd = main.update(cx, |_, window, _| crate::look::window::hwnd_of(window)).unwrap_or(0);
                    if hwnd != 0 {
                        cx.spawn(async move |_| rf_win::window::bring_to_front_quietly(hwnd)).detach();
                    }
                }
            });
        });
    });
}

/// Opens / rebuilds / closes level windows to match the menu state. False if the root popup
/// could not be created.
fn sync_popups(view: &Entity<MenuView>, cx: &mut App) -> bool {
    let (wanted, have, dark, liquid, display, background) = {
        let m = view.read(cx);
        let Some(pp) = &m.popup else { return false };
        let display = pp.display;
        let rects = m.layout(pp.area, pp.anchor);
        let wanted: Vec<LevelKey> = rects
            .iter()
            .enumerate()
            .map(|(lv, r)| LevelKey { root_gen: m.root_gen, path: m.open[..lv].to_vec(), bounds: *r })
            .collect();
        let have: Vec<(AnyWindowHandle, LevelKey)> = pp.wins.borrow().clone();
        (
            wanted,
            have,
            matches!(cx.window_appearance(), WindowAppearance::Dark | WindowAppearance::VibrantDark),
            m.liquid,
            display,
            m.background,
        )
    };
    let dark = match crate::settings::theme_override() {
        crate::settings::ThemePref::Light => false,
        crate::settings::ThemePref::Dark | crate::settings::ThemePref::Black => true,
        crate::settings::ThemePref::System => dark,
    };
    let keep = have.iter().zip(&wanted).take_while(|(h, w)| h.1 == **w).count();
    let mut wins: Vec<(AnyWindowHandle, LevelKey)> = have[..keep].to_vec();
    // open the new ones first (so focus moves to a menu window, never to nothing), then drop
    // the stale ones
    for (lv, key) in wanted.iter().enumerate().skip(keep) {
        match open_level(view.clone(), lv, key.bounds, lv == 0, dark, liquid, display, background, cx) {
            Some(h) => wins.push((h, key.clone())),
            None if lv == 0 => return false,
            None => break,
        }
    }
    let stale: Vec<AnyWindowHandle> = have[keep..].iter().map(|h| h.0).collect();
    if let Some(pp) = &view.read(cx).popup {
        *pp.wins.borrow_mut() = wins;
    }
    if !stale.is_empty() {
        cx.defer(move |cx| {
            for w in stale {
                let _ = w.update(cx, |_, window, _| window.remove_window());
            }
        });
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn open_level(
    view: Entity<MenuView>,
    level: usize,
    bounds: Bounds<Pixels>,
    focus: bool,
    dark: bool,
    liquid: bool,
    display: Option<DisplayId>,
    background: WindowBackgroundAppearance,
    cx: &mut App,
) -> Option<AnyWindowHandle> {
    let opaque = matches!(background, WindowBackgroundAppearance::Opaque);
    // Settings › "ClearType text": an opaque menu's window is opaque too
    let os_corners = crate::settings::solid_cleartype();
    let opts = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        display_id: display,
        titlebar: None,
        focus,
        show: true,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        // The panel is opaque. Its rounded corners must clear to transparent instead of white; with "ClearType text" the window is
        // opaque too, so that GPUI draws its text with ClearType (it does only in an opaque window), and Windows rounds its corners
        // (`set_rounded_no_border` below).
        window_background: if opaque && os_corners {
            WindowBackgroundAppearance::Opaque
        } else if opaque {
            WindowBackgroundAppearance::Transparent
        } else {
            theme::window_material(background)
        },
        ..Default::default()
    };
    let r = cx.open_window(opts, move |w, cx| {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        if let Ok(h) = w.window_handle() {
            if let RawWindowHandle::Win32(h) = h.as_raw() {
                if opaque && os_corners {
                    rf_win::window::set_rounded_no_border(h.hwnd.get());
                }
                rf_win::window::set_dark_mode(h.hwnd.get(), dark);
                crate::glass::keep_out_of_capture(h.hwnd.get());
            }
        }
        cx.new(|cx| LevelView::new(view, level, liquid.then_some(dark), opaque, w, cx))
    });
    match r {
        Ok(h) => Some(h.into()),
        Err(e) => {
            log::warn!("menu popup: {e:#}");
            None
        }
    }
}

/// One level of a popup menu, filling its own Acrylic window.
struct LevelView {
    menu: Entity<MenuView>,
    level: usize,
    opaque: bool,
    focus: FocusHandle,
    /// The glass behind this level's window, in the liquid look.
    glass: Option<PopupGlass>,
    _watch: Option<Task<()>>,
    _subs: Vec<Subscription>,
}

impl LevelView {
    /// `liquid`: `Some(dark)` to sit on glass, `None` for the Acrylic window.
    fn new(
        menu: Entity<MenuView>,
        level: usize,
        liquid: Option<bool>,
        opaque: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let subs = vec![
            cx.observe(&menu, |_, _, cx| cx.notify()),
            // clicking anywhere outside the menu's windows closes it
            cx.observe_window_activation(window, |this: &mut Self, window, cx| {
                if window.is_window_active() {
                    return;
                }
                let menu = this.menu.clone();
                cx.defer(move |cx| {
                    let Some(h) = host(cx).filter(|h| h.view == menu) else { return };
                    let ours: Vec<AnyWindowHandle> = h.wins.borrow().iter().map(|w| w.0).collect();
                    let active = cx.active_window();
                    if active.is_none_or(|a| !ours.contains(&a)) {
                        let _ = h.main.update(cx, |_, window, cx| close_inner(false, window, cx));
                    }
                });
            }),
        ];
        let focus = cx.focus_handle();
        if level == 0 {
            window.focus(&focus, cx);
        }
        let glass = liquid.map(|dark| PopupGlass::start(crate::look::window::hwnd_of(window), dark));
        let watch = glass.is_some().then(|| glass_watch::watch(cx, |this: &mut Self| this.glass.as_mut()));
        Self { menu, level, opaque, focus, glass, _watch: watch, _subs: subs }
    }
}

impl Render for LevelView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        let level = self.level;
        let vh = f32::from(window.viewport_size().height);
        let panel = self.menu.update(cx, |m, cx| {
            let levels = m.levels();
            levels.get(level).cloned().map(|items| m.render_level(level, &items, &p, Some(vh), cx))
        });
        // the highlight capsule is still gliding: draw again next frame (and only then)
        if self.menu.read(cx).glide_busy(level) {
            window.request_animation_frame();
        }
        // Solid menus take their colors from the theme.
        let surface = if self.opaque {
            div().size_full().rounded(theme::RADIUS).bg(p.card_bg).border_1().border_color(p.border).shadow_lg()
        } else {
            let fill = self.glass.as_ref().map(|g| glass_watch::panel_fill(p.dark, g.fallback())).or_else(|| theme::popup_fill(&p));
            div().size_full().when_some(fill, |d, f| d.bg(f))
        };
        surface
            .track_focus(&self.focus)
            .text_color(p.text)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                this.menu.update(cx, |m, cx| m.on_key(ev, window, cx));
            }))
            .children(panel)
    }
}

// ---------- shell icons: one RenderImage per distinct bitmap, reused across menus ----------

#[derive(Default)]
struct IconCache(std::collections::HashMap<u64, Arc<RenderImage>>);
impl Global for IconCache {}

fn cached_bgra_image(
    key: u64,
    width: u32,
    height: u32,
    make_bgra: impl FnOnce() -> Vec<u8>,
    cx: &mut App,
) -> Option<Arc<RenderImage>> {
    if !cx.has_global::<IconCache>() {
        cx.set_global(IconCache::default());
    }
    if let Some(img) = cx.global::<IconCache>().0.get(&key) {
        return Some(img.clone());
    }
    let buf = image::RgbaImage::from_raw(width, height, make_bgra())?;
    let img = Arc::new(RenderImage::new(vec![image::Frame::new(buf)]));
    let cache = &mut cx.global_mut::<IconCache>().0;
    if cache.len() >= 256 {
        // rare (hundreds of distinct extension icons): start over, free the atlas tiles
        let old: Vec<Arc<RenderImage>> = cache.drain().map(|(_, v)| v).collect();
        cx.defer(move |cx| {
            for img in old {
                cx.drop_image(img, None);
            }
        });
    }
    cx.global_mut::<IconCache>().0.insert(key, img.clone());
    Some(img)
}

pub fn shell_icon(icon: &rf_win::ctxmenu::ShellIcon, cx: &mut App) -> Option<Arc<RenderImage>> {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (icon.width, icon.height, false).hash(&mut h);
    icon.bgra.hash(&mut h);
    cached_bgra_image(h.finish(), icon.width, icon.height, || icon.bgra.clone(), cx)
}

/// Converts a shell context-menu icon into a [`MenuIcon`]: monochrome 1-bit masks keep their mask
/// so they are tinted in the active menu palette's text colour when drawn (issue 397).
pub fn shell_menu_icon(icon: &rf_win::ctxmenu::ShellIcon, cx: &mut App) -> MenuIcon {
    if icon.monochrome {
        MenuIcon::Mask(Arc::new(icon.clone()))
    } else {
        shell_icon(icon, cx).map(MenuIcon::Image).unwrap_or(MenuIcon::None)
    }
}

/// Tints a monochrome BGRA mask (`alpha = 0` transparent background, `alpha = 255` foreground ink)
/// in `color`, returning straight-alpha BGRA bytes for GPUI `RenderImage`.
fn tint_monochrome_bgra(mask_bgra: &[u8], color: Hsla) -> Vec<u8> {
    let c: gpui_kit::Rgba = color.into();
    let ch = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    let (r, g, b, a) = (ch(c.r), ch(c.g), ch(c.b), ch(c.a));
    let mut out = Vec::with_capacity(mask_bgra.len());
    for px in mask_bgra.chunks_exact(4) {
        let alpha = ((px[3] as u16 * a as u16 + 127) / 255) as u8;
        if alpha == 0 {
            out.extend_from_slice(&[0, 0, 0, 0]);
        } else {
            out.extend_from_slice(&[b, g, r, alpha]);
        }
    }
    out
}

fn shell_mask_image(icon: &rf_win::ctxmenu::ShellIcon, color: Hsla, cx: &mut App) -> Option<Arc<RenderImage>> {
    use std::hash::{Hash, Hasher};
    let c: gpui_kit::Rgba = color.into();
    let ch = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    let rgba_key = (ch(c.r), ch(c.g), ch(c.b), ch(c.a));
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (icon.width, icon.height, true, rgba_key).hash(&mut h);
    icon.bgra.hash(&mut h);
    cached_bgra_image(h.finish(), icon.width, icon.height, || tint_monochrome_bgra(&icon.bgra, color), cx)
}

/// What the highlight capsule of one level does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Capsule {
    /// Sits behind this row.
    Row(usize),
    /// The pointer is on a row that cannot be chosen: no capsule is drawn, but its place is kept.
    Hidden,
    /// No row has it (and it forgets its place).
    Gone,
}

/// The row the highlight capsule sits behind in level `lv`: the keyboard's or the pointer's row (`hl` is (level, row)), else the row
/// whose submenu is open (`open[lv]`).
fn capsule_target(hl: Option<(usize, usize)>, open: &[usize], lv: usize, items: &[Item]) -> Capsule {
    let on_level = hl.filter(|&(l, ix)| l == lv && ix < items.len());
    if let Some((_, ix)) = on_level.filter(|&(_, ix)| items[ix].selectable() && !matches!(items[ix], Item::Pair { .. })) {
        return Capsule::Row(ix);
    }
    if let Some(ix) = open.get(lv).copied().filter(|&ix| ix < items.len()) {
        return Capsule::Row(ix);
    }
    if on_level.is_some() { Capsule::Hidden } else { Capsule::Gone }
}

/// A list without separators at its ends or two in a row (what is left when a row between them goes).
pub(crate) fn without_stray_separators(items: Vec<Item>) -> Vec<Item> {
    let mut out: Vec<Item> = Vec::with_capacity(items.len());
    for it in items {
        if matches!(it, Item::Separator) && out.last().is_none_or(|l| matches!(l, Item::Separator)) {
            continue;
        }
        out.push(it);
    }
    while matches!(out.last(), Some(Item::Separator)) {
        out.pop();
    }
    out
}

fn level_height(items: &[Item], quick: bool, m: &Metrics) -> f32 {
    m.pad_y * 2. + if quick { quick_h() } else { 0. } + items.iter().map(|i| i.height(m)).sum::<f32>()
}

impl MenuView {
    /// Replaces the top-level items (a drop-down whose content arrives late).
    pub fn set_root(&mut self, items: Vec<Item>, cx: &mut Context<Self>) {
        self.root = Rc::new(items);
        self.root_gen += 1;
        self.open.clear();
        self.hl = None;
        self.glides.borrow_mut().clear();
        cx.notify();
    }

    /// Replaces the lazy submenu `key` in the top level by its (loaded) items.
    pub fn inline_pending(&mut self, key: &'static str, cx: &mut Context<Self>) {
        let Some(Pending::Ready(items)) = self.pending.get(key) else { return };
        let items = items.clone();
        let mut root: Vec<Item> = Vec::with_capacity(self.root.len() + items.len());
        for it in self.root.iter() {
            match it {
                Item::Sub { items: Sub::Pending { key: k, .. }, .. } if *k == key => root.extend(items.iter().cloned()),
                other => root.push(other.clone()),
            }
        }
        // no separator at the end
        while matches!(root.last(), Some(Item::Separator)) {
            root.pop();
        }
        self.root = Rc::new(root);
        self.root_gen += 1;
        self.open.clear();
        self.glides.borrow_mut().clear();
        cx.notify();
    }

    /// Takes the lazy submenu `key` out of the menu for now: it is added at the end (after a line) when its items arrive and are not
    /// empty, and never shown when they are (issue 368: "Show more options" showed for a moment and then went).
    pub fn hold_back(&mut self, key: &'static str) {
        let pos = self.root.iter().position(|it| matches!(it, Item::Sub { items: Sub::Pending { key: k, .. }, .. } if *k == key));
        if let Some(ix) = pos {
            let mut root: Vec<Item> = self.root.iter().cloned().collect();
            let item = root.remove(ix);
            self.root = Rc::new(without_stray_separators(root));
            self.held.insert(key, item);
        }
    }

    pub fn set_pending(&mut self, key: &'static str, p: Pending, cx: &mut Context<Self>) {
        let empty = matches!(&p, Pending::Ready(v) if v.is_empty());
        // a held-back row whose items came: it joins the menu at the end
        if !empty && matches!(p, Pending::Ready(_)) && let Some(item) = self.held.remove(key) {
            let mut root: Vec<Item> = self.root.iter().cloned().collect();
            root.push(Item::Separator);
            root.push(item);
            self.root = Rc::new(without_stray_separators(root));
            self.root_gen += 1;
            self.glides.borrow_mut().clear();
        }
        self.pending.insert(key, p);
        // Nothing came for a submenu that has nothing else to show: its row goes, rather than opening on "No other options"
        // (issue 368: "Show more options" with nothing under it)
        if empty {
            let pos = self.root.iter().position(|it| matches!(it, Item::Sub { items: Sub::Pending { key: k, fallback: None }, click: None, .. } if *k == key));
            if let Some(ix) = pos {
                let mut root: Vec<Item> = self.root.iter().cloned().collect();
                root.remove(ix);
                self.root = Rc::new(without_stray_separators(root));
                self.root_gen += 1;
                self.open.clear();
                self.hl = None;
                self.glides.borrow_mut().clear();
            }
        }
        cx.notify();
    }

    fn sub_items(&self, item: &Item) -> Option<Rc<Vec<Item>>> {
        match item {
            Item::Sub { items: Sub::Items(v), .. } => Some(v.clone()),
            Item::Sub { items: Sub::Pending { key, fallback }, .. } => Some(match (self.pending.get(key), fallback) {
                (Some(Pending::Ready(v)), _) if !v.is_empty() => v.clone(),
                (Some(Pending::Ready(_) | Pending::Failed), Some(f)) | (None, Some(f)) => f.clone(),
                (Some(Pending::Ready(_)), None) => Rc::new(vec![placeholder(crate::t!("Başka seçenek yok"))]),
                (None, None) => Rc::new(vec![placeholder(crate::t!("Yükleniyor…"))]),
                (Some(Pending::Failed), None) => Rc::new(vec![placeholder(crate::t!("Seçenekler yüklenemedi"))]),
            }),
            _ => None,
        }
    }

    /// Items of every visible level: root, then each open submenu.
    fn levels(&self) -> Vec<Rc<Vec<Item>>> {
        let mut out = vec![self.root.clone()];
        for &ix in &self.open {
            let Some(item) = out.last().and_then(|l| l.get(ix)).cloned() else { break };
            match self.sub_items(&item) {
                Some(v) => out.push(v),
                None => break,
            }
        }
        out
    }

    fn activate(&mut self, level: usize, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.activate_as(level, ix, false, window, cx)
    }

    /// `open_sub`: a submenu row opens its submenu even when a click on it does something (the right arrow).
    fn activate_as(&mut self, level: usize, ix: usize, open_sub: bool, window: &mut Window, cx: &mut Context<Self>) {
        let levels = self.levels();
        let Some(item) = levels.get(level).and_then(|l| l.get(ix)).cloned() else { return };
        match item {
            Item::Action { enabled: true, run, .. } => run_in_main(run, window, cx),
            Item::Pair { right, .. } => run_in_main(right.run, window, cx),
            Item::Sub { click: Some(run), .. } if !open_sub => run_in_main(run, window, cx),
            Item::Sub { .. } => {
                self.open.truncate(level);
                self.open.push(ix);
                self.hl = Some((level + 1, usize::MAX));
                self.skip_to_selectable(1, cx);
                cx.notify();
            }
            _ => {}
        }
    }

    fn hover_row(&mut self, level: usize, ix: usize, is_sub: bool, cx: &mut Context<Self>) {
        self.hl = Some((level, ix));
        self.hover_gen += 1;
        let gen_ = self.hover_gen;
        // already showing exactly this: nothing to schedule
        if is_sub && self.open.len() == level + 1 && self.open[level] == ix {
            cx.notify();
            return;
        }
        if !is_sub && self.open.len() <= level {
            cx.notify();
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HOVER_DELAY).await;
            let _ = this.update(cx, |m, cx| {
                if m.hover_gen != gen_ {
                    return;
                }
                m.open.truncate(level);
                if is_sub {
                    m.open.push(ix);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Moves the keyboard highlight within its level by `dir`, skipping separators.
    fn skip_to_selectable(&mut self, dir: isize, _cx: &mut Context<Self>) {
        let levels = self.levels();
        let (lv, start) = self.hl.unwrap_or((0, usize::MAX));
        let Some(items) = levels.get(lv) else { return };
        let n = items.len() as isize;
        if n == 0 {
            return;
        }
        // usize::MAX = "before the first / after the last"
        let mut i = if start == usize::MAX { if dir > 0 { -1 } else { n } } else { start as isize };
        for _ in 0..n {
            i = (i + dir).rem_euclid(n);
            if items[i as usize].selectable() {
                self.hl = Some((lv, i as usize));
                return;
            }
        }
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = ev.keystroke.key.as_str();
        match key {
            "escape" => close(window, cx),
            "down" | "up" => {
                if self.hl.is_none() {
                    self.hl = Some((self.open.len(), usize::MAX));
                }
                self.skip_to_selectable(if key == "down" { 1 } else { -1 }, cx);
                cx.notify();
            }
            "right" => {
                if let Some((lv, ix)) = self.hl {
                    let is_sub = self.levels().get(lv).and_then(|l| l.get(ix)).is_some_and(|i| matches!(i, Item::Sub { .. }));
                    if is_sub {
                        self.activate_as(lv, ix, true, window, cx);
                    }
                }
            }
            "left" => {
                if let Some((lv, _)) = self.hl.filter(|(lv, _)| *lv > 0) {
                    let parent = self.open[lv - 1];
                    self.open.truncate(lv - 1);
                    self.hl = Some((lv - 1, parent));
                    cx.notify();
                }
            }
            // Shift+Enter: the row's side button, or a pair row's left half (the keyboard's way to them: a mouse clicks them)
            "enter" | "space" if ev.keystroke.modifiers.shift => {
                if let Some((lv, ix)) = self.hl {
                    let second = self.levels().get(lv).and_then(|l| l.get(ix)).and_then(|i| match i {
                        Item::Action { enabled: true, side: Some(s), .. } => Some(s.run.clone()),
                        Item::Pair { left, .. } => Some(left.run.clone()),
                        _ => None,
                    });
                    match second {
                        Some(run) => run_in_main(run, window, cx),
                        None => self.activate(lv, ix, window, cx),
                    }
                }
            }
            "enter" | "space" => {
                if let Some((lv, ix)) = self.hl {
                    self.activate(lv, ix, window, cx);
                }
            }
            _ => {
                let m = ev.keystroke.modifiers;
                let candidates = mnemonic_candidates(key, ev.keystroke.key_char.as_deref(), m.control, m.platform);
                let levels = self.levels();
                let lv = levels.len().saturating_sub(1);
                let Some(items) = levels.get(lv) else { return };
                let cur = self.hl.filter(|&(l, _)| l == lv).map(|(_, ix)| ix);
                let hit = candidates
                    .into_iter()
                    .flatten()
                    .map(|ch| mnemonic_match(items, cur, ch))
                    .find(|r| *r != MnemonicMatch::None)
                    .unwrap_or(MnemonicMatch::None);
                // nothing in the list has that letter: the row of buttons at the top (Cut, Copy, Delete…) may (Discussion 721)
                if hit == MnemonicMatch::None && lv == 0 {
                    let quick = candidates.into_iter().flatten().find_map(|ch| self.quick.iter().find(|q| q.enabled && q.key == Some(ch)).map(|q| q.run.clone()));
                    if let Some(run) = quick {
                        run_in_main(run, window, cx);
                        cx.stop_propagation();
                        return;
                    }
                }
                match hit {
                    MnemonicMatch::None => return,
                    MnemonicMatch::Activate(ix) => self.activate_as(lv, ix, true, window, cx),
                    MnemonicMatch::Highlight(ix) => {
                        self.hl = Some((lv, ix));
                        cx.notify();
                    }
                }
            }
        }
        cx.stop_propagation();
    }

    fn render_quick(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let explorer_toolbar = self.explorer_context && self.quick.len() >= 4;
        let mut row = h_flex().h(px(quick_h() - 1.)).px_1().items_center();
        if explorer_toolbar {
            row = row.w_full();
        } else {
            row = row.gap_1();
        }
        for (i, q) in self.quick.iter().enumerate() {
            let run = q.run.clone();
            let tip = q.tip.clone();
            let icon = q.icon;
            let tint = (!self.original_icons && self.windows_icons).then(|| explorer_icon_color(icon, p.dark)).flatten();
            row = row.child(
                div()
                    .id(("mq", i))
                    .when(explorer_toolbar, |d| d.flex_1())
                    .when(!explorer_toolbar, |d| d.w(px(36.)))
                    .h(px(if crate::settings::compact_menus() { 28. } else { 32. }))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.))
                    .tooltip(move |w, cx| menu_tooltip(tip.clone(), w, cx))
                    .text_color(if q.enabled { p.text } else { p.text_tertiary })
                    .when(q.enabled, |d| {
                        d.hover(|s| s.bg(p.hover))
                            .active(|s| s.bg(p.pressed))
                            .on_click(cx.listener(move |_, _, window, cx| run_in_main(run.clone(), window, cx)))
                    })
                    .child(if self.original_icons {
                        Icon::new(q.icon).size(px(16.)).into_any_element()
                    } else if self.windows_icons {
                        lucide_menu_icon(icon, true, false, tint)
                    } else {
                        Icon::new(q.icon).size(px(16.)).into_any_element()
                    }),
            );
            if explorer_toolbar && i + 1 < self.quick.len() {
                row = row.child(div().w(px(1.)).h(px(30.)).bg(p.divider));
            }
        }
        v_flex().child(row).child(div().h(px(1.)).mx(px(-liquid::metrics(self.liquid).pad_x)).bg(p.divider)).into_any_element()
    }

    fn capsule_row(&self, lv: usize, items: &[Item]) -> Capsule {
        capsule_target(self.hl, &self.open, lv, items)
    }

    /// Where the capsule of level `lv` is drawn now (top, in the list's own coordinates), or `None` when no row has it. The capsule
    /// glides: a new row aims it there and it moves over about 120 ms.
    fn capsule_top(&self, lv: usize, items: &[Item], m: &Metrics) -> Option<f32> {
        let key = self.open.get(..lv).unwrap_or(&self.open).to_vec();
        let ix = match self.capsule_row(lv, items) {
            Capsule::Row(ix) => ix,
            // over a row that cannot be chosen: not drawn, but it keeps its place, so the next row it goes to is a glide from there
            Capsule::Hidden => return None,
            Capsule::Gone => {
                self.glides.borrow_mut().remove(&key);
                return None;
            }
        };
        let row_top: f32 = items[..ix].iter().map(|i| i.height(m)).sum();
        let to = liquid::highlight_top(row_top, m);
        let mut all = self.glides.borrow_mut();
        let g = all.entry(key).or_insert_with(|| Glide::at(to));
        Some(g.aim(to, Instant::now(), crate::settings::animations()))
    }

    /// Whether the capsule of level `lv` is still on its way.
    fn glide_busy(&self, lv: usize) -> bool {
        if !self.liquid {
            return false;
        }
        let key = self.open.get(..lv).unwrap_or(&self.open).to_vec();
        self.glides.borrow().get(&key).is_some_and(|g| g.running(Instant::now(), crate::settings::animations()))
    }

    /// Whether any level has a capsule on its way (the in-window menu draws all its levels in one view).
    fn any_glide_busy(&self) -> bool {
        (0..=self.open.len()).any(|lv| self.glide_busy(lv))
    }

    /// `column`: the level reserves the leading tick column (liquid look, some row ticked).
    fn render_row(&self, level: usize, ix: usize, item: &Item, column: bool, side_col: bool, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let highlighted = self.hl == Some((level, ix)) || self.open.get(level) == Some(&ix);
        let m = liquid::metrics(self.liquid);
        match item {
            // (no row shrinks: in a level that scrolls, the list squeezed its rows to fit instead, and a submenu then opened beside
            // where its row would have been; issue 175)
            Item::Separator => div()
                .h(px(m.sep_h))
                .flex_shrink_0()
                .flex()
                .items_center()
                .child(div().h(px(1.)).flex_1().mx(px(m.sep_inset)).bg(p.divider))
                .into_any_element(),
            // a row a shell extension painted (Bandizip's archive preview, Honeyview's thumbnail): its picture, highlighted and
            // clicked as any row
            Item::Action { icon: MenuIcon::Picture(cell), enabled, .. } => {
                let enabled = *enabled;
                let pic = cell.borrow().clone();
                // laid out as `row_content` lays a row out (its padding, the tick column when the level has one), with the start of
                // the painting where the other rows' icons start
                let lead = self.liquid && column;
                let pad = row_padding();
                div()
                    .id(("mr", level * 1000 + ix))
                    .h(px(item.height(&m)))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .pl(px(pad))
                    .gap(px(pad))
                    .overflow_hidden()
                    .when(!self.liquid, |d| d.rounded(px(4.)).when(highlighted && enabled, |d| d.bg(p.hover)).when(enabled, |d| d.active(|s| s.bg(p.pressed))))
                    .on_hover(cx.listener(move |m, on: &bool, _, cx| {
                        if *on {
                            m.hover_row(level, ix, false, cx)
                        }
                    }))
                    .when(enabled, |d| d.on_click(cx.listener(move |m, _, window, cx| m.activate(level, ix, window, cx))))
                    .when(pic.lines.is_empty() && lead, |d| d.child(div().w(px(liquid::TICK_COL)).ml(px(-6.)).flex_shrink_0()))
                    .when(pic.lines.is_empty(), |d| {
                        d.child(
                            gpui_kit::img(pic.image.clone())
                                .ml(px(-pic.ink_x))
                                .w(px(pic.w))
                                .h(px(pic.h))
                                .flex_shrink_0()
                                .when(!enabled, |d| d.opacity(0.45)),
                        )
                    })
                    // drawn again in the menu's own way: each line as a row of the menu (its padding, icon column, font, colours)
                    .when(!pic.lines.is_empty(), |d| {
                        // (a text alone, centred, stays in the middle of the room; a list starts at the top, as the extension paints it,
                        // below its share of the frame)
                        let alone = pic.lines.iter().all(|l| l.centred);
                        let (top, _) = lines_room(&pic, &m);
                        d.pl_0().items_start().child(
                            v_flex()
                                .w_full()
                                .h_full()
                                .map(|d| if alone { d.justify_center() } else { d.pt(px(top)) })
                                .children(pic.lines.iter().map(|l| drawn_line_row(l, &m, lead, enabled, p))),
                        )
                    })
                    .into_any_element()
            }
            Item::Action { label, icon, hint, enabled, checked, side, .. } => {
                let enabled = *enabled;
                let side = side_col.then(|| side.as_ref().filter(|_| enabled).map(|s| side_button(level, ix, s, p, cx)));
                let content = if self.liquid {
                    // the tick is in the leading column and the icon keeps its place after it
                    row_content(
                        label.clone(),
                        icon.clone(),
                        hint.clone(),
                        false,
                        enabled,
                        liquid::tick_slot(column, *checked),
                        side,
                        p,
                        self.windows_icons,
                        self.original_icons,
                        cx,
                    )
                } else {
                    row_content(
                        label.clone(),
                        if *checked { MenuIcon::Lucide(L::Check) } else { icon.clone() },
                        hint.clone(),
                        false,
                        enabled,
                        liquid::TickSlot::None,
                        side,
                        p,
                        self.windows_icons,
                        self.original_icons,
                        cx,
                    )
                };
                div()
                    .id(("mr", level * 1000 + ix))
                    .h(px(m.row_h))
                    .flex_shrink_0()
                    // (the liquid highlight is the capsule behind the rows, not a fill of the row)
                    .when(!self.liquid, |d| d.rounded(px(4.)).when(highlighted && enabled, |d| d.bg(p.hover)).when(enabled, |d| d.active(|s| s.bg(p.pressed))))
                    .on_hover(cx.listener(move |m, on: &bool, _, cx| {
                        if *on {
                            m.hover_row(level, ix, false, cx)
                        }
                    }))
                    .when(enabled, |d| d.on_click(cx.listener(move |m, _, window, cx| m.activate(level, ix, window, cx))))
                    .child(content)
                    .into_any_element()
            }
            Item::Pair { left, right } => {
                let half = |k: usize, h: &Half, cx: &mut Context<Self>| {
                    let run = h.run.clone();
                    h_flex()
                        .id(("mr-half", (level * 1000 + ix) * 2 + k))
                        .flex_1()
                        .min_w_0()
                        .h(px(if m.hl_h > 0.0 { m.hl_h } else { m.row_h - 4.0 }))
                        .px_2()
                        .gap_2()
                        .items_center()
                        .rounded(px(if self.liquid { m.hl_h / 2.0 } else { 4.0 }))
                        .hover(|d| d.bg(p.hover))
                        .active(|d| d.bg(p.pressed))
                        .map(|d| if crate::settings::compact_menus() { d.text_size(px(12.)) } else { d.text_sm() })
                        .text_color(p.text)
                        .child(div().w(px(16.)).flex_shrink_0().flex().items_center().justify_center().child(lucide_menu_icon(h.icon, self.windows_icons, self.original_icons, None)))
                        .child(div().flex_1().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().child(h.label.clone()))
                        .on_click(cx.listener(move |_, _, window, cx| run_in_main(run.clone(), window, cx)))
                };
                let (l, r) = (half(0, left, cx), half(1, right, cx));
                h_flex()
                    .id(("mr", level * 1000 + ix))
                    .h(px(m.row_h))
                    .flex_shrink_0()
                    .px_1()
                    .gap_1()
                    .items_center()
                    .on_hover(cx.listener(move |m, on: &bool, _, cx| {
                        if *on {
                            m.hover_row(level, ix, false, cx)
                        }
                    }))
                    // (lined up with the other rows: their leading columns, empty here)
                    // (compact menus keep no side column: their side buttons stand at the row's end)
                    .when((side_col && !crate::settings::compact_menus()) || column, |d| d.child(div().w(px(liquid::TICK_COL - 6.)).flex_shrink_0()))
                    .child(l)
                    .child(div().w(px(1.)).h(px(16.)).flex_shrink_0().bg(p.divider))
                    .child(r)
                    .into_any_element()
            }
            Item::Sub { label, icon, hint, .. } => div()
                .id(("mr", level * 1000 + ix))
                .h(px(m.row_h))
                .flex_shrink_0()
                .when(!self.liquid, |d| d.rounded(px(4.)).when(highlighted, |d| d.bg(p.hover)))
                .on_hover(cx.listener(move |m, on: &bool, _, cx| {
                    if *on {
                        m.hover_row(level, ix, true, cx)
                    }
                }))
                .on_click(cx.listener(move |m, _, window, cx| m.activate(level, ix, window, cx)))
                .child(row_content(
                    label.clone(),
                    icon.clone(),
                    hint.clone(),
                    true,
                    true,
                    liquid::tick_slot(column, false),
                    side_col.then_some(None),
                    p,
                    self.windows_icons,
                    self.original_icons,
                    cx,
                ))
                .into_any_element(),
        }
    }
}

fn explorer_icon_color(icon: L, dark: bool) -> Option<Hsla> {
    let color = match icon {
        L::Scissors | L::Copy | L::ClipboardCopy | L::ClipboardPaste | L::Share2 | L::Link | L::CirclePlus | L::SquareArrowOutUpRight
        | L::TextCursorInput | L::PencilLine => {
            if dark { 0x60CDFF } else { 0x0067C0 }
        }
        L::Folder | L::FolderOpen | L::FolderDown | L::FolderInput | L::FolderOutput | L::FolderTree => {
            if dark { 0xF0C75E } else { 0xE2B53A }
        }
        L::Trash | L::Wrench | L::Info | L::FileText => {
            if dark { 0xC5C6C8 } else { 0x626262 }
        }
        _ => return None,
    };
    Some(rgb(color).into())
}

fn placeholder(text: &str) -> Item {
    Item::Action { label: text.to_string().into(), icon: MenuIcon::None, hint: None, mnemonic: None, enabled: false, checked: false, run: Rc::new(|_, _| {}), side: None }
}

/// Every side button as a row of its own, right under its row (Settings › General › "Variants as buttons beside their command" off), in
/// submenus too.
fn expand_sides(items: Vec<Item>) -> Vec<Item> {
    let mut out = Vec::with_capacity(items.len() + 2);
    for item in items {
        match item {
            Item::Action { label, icon, hint, mnemonic, enabled, checked, run, side: Some(s) } => {
                out.push(Item::Action { label, icon, hint, mnemonic, enabled, checked, run, side: None });
                out.push(Item::Action { label: s.tip, icon: MenuIcon::Lucide(s.icon), hint: None, mnemonic: None, enabled, checked: false, run: s.run, side: None });
            }
            // (a pair row's halves are rows of their own too: the right one first, as they stood before)
            Item::Pair { left, right } => {
                out.push(Item::Action { label: right.label, icon: MenuIcon::Lucide(right.icon), hint: None, mnemonic: None, enabled: true, checked: false, run: right.run, side: None });
                out.push(Item::Action { label: left.label, icon: MenuIcon::Lucide(left.icon), hint: None, mnemonic: None, enabled: true, checked: false, run: left.run, side: None });
            }
            Item::Sub { hint, mnemonic, label, icon, items: Sub::Items(inner), click } => {
                out.push(Item::Sub { hint, mnemonic, label, icon, items: Sub::Items(Rc::new(expand_sides((*inner).clone()))), click })
            }
            other => out.push(other),
        }
    }
    out
}

/// A row's [`Side`] button: run on its own click (the row's click is not), and the menu closes as after any choice.
fn side_button(level: usize, ix: usize, s: &Side, p: &Palette, cx: &mut Context<MenuView>) -> AnyElement {
    let run = s.run.clone();
    let tip: SharedString = format!("{}  (Shift+Enter)", s.tip).into();
    let accent = p.accent;
    let moving = s.magic && crate::settings::animations();
    let id = level * 1000 + ix;
    // the shimmer (the gradient moves inside the icon): a light copy of the icon seen through narrow windows that
    // slide across it, so the light runs inside the icon's own lines; three windows of falling strength make the band a gradient
    let light = gpui_kit::Hsla { l: (accent.l + 0.28).min(0.95), s: (accent.s * 0.7).min(1.0), ..accent };
    let cycle = Duration::from_millis(2400);
    let shimmer: Option<AnyElement> = moving.then(|| {
        let mut layer = div().absolute().top_0().left_0().size(px(16.)).overflow_hidden();
        for (k, (offset, width, strength)) in [(0.0f32, 4.0f32, 1.0f32), (-4.0, 4.0, 0.55), (4.0, 4.0, 0.55), (-8.0, 4.0, 0.25), (8.0, 4.0, 0.25)].into_iter().enumerate() {
            // the window's place along its sweep, from just left of the icon to just right of it, then a rest
            let at = move |t: f32| -> f32 {
                let run = (t / 0.6).min(1.0);
                -14.0 + run * 32.0 + offset
            };
            let window = div()
                .absolute()
                .top_0()
                .h(px(16.))
                .w(px(width))
                .overflow_hidden()
                .opacity(strength)
                .with_animation(("side-shine", id * 10 + k), Animation::new(cycle).repeat(), move |d, t| d.left(px(at(t))));
            // the light icon, held still under the moving window
            let icon = div()
                .absolute()
                .top_0()
                .size(px(16.))
                .child(Icon::new(s.icon).size(px(16.)).text_color(light))
                .with_animation(("side-shine-icon", id * 10 + k), Animation::new(cycle).repeat(), move |d, t| d.left(px(-at(t))));
            layer = layer.child(window.child(icon));
        }
        layer.into_any_element()
    });
    div()
        .id(("menu-side", id))
        .relative()
        .size(px(22.))
        .rounded(px(6.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(|d| d.bg(p.pressed))
        .child(div().relative().size(px(16.)).child(Icon::new(s.icon).size(px(16.)).text_color(accent)).children(shimmer))
        .tooltip(move |window, cx| menu_tooltip(tip.clone(), window, cx))
        // (the row under it must not take the press as its own)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |_, _, window, cx| {
            cx.stop_propagation();
            run_in_main(run.clone(), window, cx);
        }))
        .into_any_element()
}

/// `side`: `None` when the level has no side column, `Some(None)` for a row of such a level without a button of its own.
#[allow(clippy::too_many_arguments)]
fn row_content(
    label: SharedString,
    icon: MenuIcon,
    hint: Option<SharedString>,
    sub: bool,
    enabled: bool,
    tick: liquid::TickSlot,
    side: Option<Option<AnyElement>>,
    p: &Palette,
    explorer_context: bool,
    original_icons: bool,
    cx: &mut App,
) -> AnyElement {
    let icon_el: AnyElement = match icon {
        MenuIcon::None => div().into_any_element(),
        MenuIcon::Lucide(l) => {
            let tint = (!original_icons && explorer_context).then(|| explorer_icon_color(l, p.dark)).flatten();
            lucide_menu_icon(l, explorer_context, original_icons, tint)
        }
        MenuIcon::Tinted(l, c) => lucide_menu_icon(l, explorer_context, original_icons, Some(c)),
        MenuIcon::Image(img) => div()
            .when(!enabled, |d| d.opacity(0.45))
            .child(gpui_kit::img(img).size(px(16.)))
            .into_any_element(),
        MenuIcon::Mask(mask) => {
            let color = if enabled { p.text } else { p.text_tertiary };
            match shell_mask_image(&mask, color, cx) {
                Some(img) => div().child(gpui_kit::img(img).size(px(16.))).into_any_element(),
                None => div().into_any_element(),
            }
        }
        MenuIcon::Dot(c) => div().size(px(10.)).rounded_full().bg(c).into_any_element(),
        // (a picture row is drawn whole by `render_row`)
        MenuIcon::Picture(..) => div().into_any_element(),
    };
    // Compact menus: Windows' 12 px text, the label 36 px from the edge. A row's side button stands at its end, before the shortcut,
    // instead of in the leading column, which is then there only for the ticks of a level that has them.
    let compact = crate::settings::compact_menus();
    let (lead_side, end_side) = if compact { (None, side.flatten()) } else { (side, None) };
    let lead = lead_side.is_some() || tick != liquid::TickSlot::None;
    h_flex()
        .h_full()
        .map(|d| if compact { d.px_2().gap_2().text_size(px(12.)) } else { d.px_3().gap_3().text_sm() })
        .items_center()
        .text_color(if enabled { p.text } else { p.text_tertiary })
        // one leading column for both the side buttons and the ticks, at the leading edge (a column for each took
        // the room the side buttons were there to save); no row has both
        .when(lead, |d| {
            let ticked = (tick == liquid::TickSlot::Tick)
                .then(|| Icon::new(L::Check).size(px(14.)).text_color(if enabled { p.text } else { p.text_tertiary }).into_any_element());
            d.child(div().w(px(liquid::TICK_COL)).ml(px(-6.)).flex_shrink_0().flex().items_center().justify_center().children(lead_side.flatten().or(ticked)))
        })
        .child(div().w(px(16.)).flex_shrink_0().flex().items_center().justify_center().child(icon_el))
        .child(div().flex_1().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().child(label))
        .children(end_side.map(|b| div().flex_shrink_0().flex().items_center().justify_center().child(b)))
        .children(hint.map(|h| div().flex_shrink_0().text_xs().text_color(p.text_secondary).child(h)))
        .when(sub, |d| d.child(Icon::new(L::ChevronRight).size(px(12.)).text_color(p.text_secondary)))
        .into_any_element()
}

/// A line of an extension's row ([`DrawnLine`]) laid out as `row_content` lays out a row: its padding, the tick column when the
/// level has one, the icon's column (after the line's indent), the text in the menu's size and colour.
fn drawn_line_row(l: &DrawnLine, m: &Metrics, lead: bool, enabled: bool, p: &Palette) -> AnyElement {
    let compact = crate::settings::compact_menus();
    let pad = row_padding();
    let color = if enabled { p.text } else { p.text_tertiary };
    let row = h_flex()
        .w_full()
        .h(px(l.height(m)))
        .flex_shrink_0()
        .items_center()
        .px(px(pad))
        .gap(px(pad))
        .map(|d| if compact { d.text_size(px(12.)) } else { d.text_sm() })
        .text_color(color);
    if l.centred {
        return row.justify_center().children(l.text.clone()).into_any_element();
    }
    // the icon's column, moved in by the line's indent (a margin of its own: an empty box before it would add the row's gap too)
    let icon_box = div()
        .w(px(16.))
        .ml(px(l.indent))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .children(l.icon.clone().map(|i| gpui_kit::img(i).size(px(16.)).when(!enabled, |d| d.opacity(0.45))));
    let row = row.when(lead, |d| d.child(div().w(px(liquid::TICK_COL)).ml(px(-6.)).flex_shrink_0())).child(icon_box);
    match &l.image {
        // an image (a thumbnail) in the text's column
        Some((img, w, h)) => row.child(gpui_kit::img(img.clone()).w(px(*w)).h(px(*h)).flex_shrink_0().when(!enabled, |d| d.opacity(0.45))).into_any_element(),
        None => row.child(div().flex_1().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().children(l.text.clone())).into_any_element(),
    }
}

/// A tooltip in a menu: with compact menus its text is the menu's 12 px, not the tooltips' usual 14.
fn menu_tooltip(tip: impl Into<SharedString>, window: &mut Window, cx: &mut App) -> AnyView {
    let tooltip = gpui_kit::component::tooltip::Tooltip::new(tip.into());
    if crate::settings::compact_menus() { tooltip.text_size(px(12.)).build(window, cx) } else { tooltip.build(window, cx) }
}

fn lucide_menu_icon(icon: L, explorer_context: bool, original_icons: bool, tint: Option<Hsla>) -> AnyElement {
    #[cfg(target_os = "windows")]
    if explorer_context && !original_icons {
        if let Some(glyph) = crate::icons::windows_theme_icon_glyph(icon) {
            return crate::icons::windows_theme_glyph(glyph, px(16.));
        }
    }

    if original_icons {
        return Icon::new(icon).size(px(16.)).into_any_element();
    }

    let icon = Icon::new(icon).size(px(16.));
    match tint {
        Some(color) => icon.text_color(color).into_any_element(),
        None => icon.into_any_element(),
    }
}

impl MenuView {
    /// Rects of every visible level inside `area`, for a menu opened at `anchor` (same space:
    /// window-local for the in-window menu, screen for popups). Fixed width + known row heights
    /// mean positions are computed, not measured, so cascading submenus flip left / move up
    /// before the first frame.
    fn layout(&self, area: Bounds<Pixels>, anchor: Point<Pixels>) -> Vec<Bounds<Pixels>> {
        let levels = self.levels();
        let m = liquid::metrics(self.liquid);
        let (ax, ay) = (f32::from(area.origin.x), f32::from(area.origin.y));
        let (right, bottom) = (ax + f32::from(area.size.width), ay + f32::from(area.size.height));
        let max_h = (bottom - ay - 2. * EDGE).max(m.row_h);
        let mut out: Vec<Bounds<Pixels>> = Vec::new();
        for (lv, items) in levels.iter().enumerate() {
            let quick = lv == 0 && !self.quick.is_empty();
            let h = level_height(items, quick, &m).min(max_h);
            let (x, y) = match out.last() {
                None => {
                    let (px_, py_) = (f32::from(anchor.x), f32::from(anchor.y));
                    let mut x = if px_ + menu_w() > right - EDGE { px_ - menu_w() } else { px_ };
                    x = x.clamp(ax + EDGE, (right - EDGE - menu_w()).max(ax + EDGE));
                    let mut y = if py_ + h > bottom - EDGE { py_ - h } else { py_ };
                    if y < ay + EDGE {
                        y = (bottom - EDGE - h).max(ay + EDGE);
                    }
                    (x, y)
                }
                Some(prev) => {
                    let (px0, py0) = (f32::from(prev.origin.x), f32::from(prev.origin.y));
                    let parent = &levels[lv - 1];
                    let ix = self.open[lv - 1];
                    let parent_quick = lv == 1 && !self.quick.is_empty();
                    // (a parent that scrolls: where the row is now; the offset is 0 or below)
                    let scrolled = f32::from(self.scroll_of(lv - 1).offset().y);
                    let row_y = py0 + m.pad_y + if parent_quick { quick_h() } else { 0. } + parent[..ix].iter().map(|i| i.height(&m)).sum::<f32>() + scrolled;
                    let mut x = px0 + menu_w() - 2.;
                    if x + menu_w() > right - EDGE {
                        x = px0 - menu_w() + 2.;
                    }
                    x = x.max(ax + EDGE);
                    let mut y = row_y - m.pad_y;
                    if y + h > bottom - EDGE {
                        y = (bottom - EDGE - h).max(ay + EDGE);
                    }
                    // (its row scrolled up past the screen's top: the submenu stays on the screen; above it, its window was given
                    // a place on no display and came up as large as the screen, issue 205)
                    y = y.max(ay + EDGE);
                    (x, y)
                }
            };
            out.push(Bounds::new(point(px(x), px(y)), size(px(menu_w()), px(h))));
        }
        out
    }

    /// The scroll of level `lv`'s list (made on first use).
    fn scroll_of(&self, lv: usize) -> ScrollHandle {
        let mut v = self.scrolls.borrow_mut();
        while v.len() <= lv {
            v.push(ScrollHandle::new());
        }
        v[lv].clone()
    }

    /// Content of one level (quick row + rows), scrolling when taller than `max_h`.
    fn render_level(&self, lv: usize, items: &Rc<Vec<Item>>, p: &Palette, max_h: Option<f32>, cx: &mut Context<Self>) -> AnyElement {
        let m = liquid::metrics(self.liquid);
        let quick = lv == 0 && !self.quick.is_empty();
        let full = level_height(items, quick, &m);
        let scroll = max_h.is_some_and(|mh| full > mh + 0.5);
        let list_max = max_h.unwrap_or(full) - 2. * m.pad_y - if quick { quick_h() } else { 0. };
        let handle = self.scroll_of(lv);
        let mut list =
            v_flex().id(("menu-list", lv)).relative().when(scroll, |d| d.max_h(px(list_max)).overflow_y_scroll().track_scroll(&handle));
        // the leading tick column: only in the liquid look, only when some row of this level is ticked
        let column = liquid::has_tick_column(self.liquid, items.iter().any(|i| matches!(i, Item::Action { checked: true, .. })));
        // the leading side column: when some row of this level has a side button
        let side_col = items.iter().any(|i| matches!(i, Item::Action { side: Some(_), enabled: true, .. }));
        if self.liquid {
            // one capsule behind the rows (the list's first child), gliding from row to row
            if let Some(top) = self.capsule_top(lv, items, &m) {
                // as tall as its row (a shell extension's preview is taller than the others)
                let row_h = match self.capsule_row(lv, items) {
                    Capsule::Row(ix) => items.get(ix).map_or(m.row_h, |i| i.height(&m)),
                    _ => m.row_h,
                };
                list = list.child(liquid::highlight_capsule_over(top, row_h, &m, p.dark));
            }
        }
        for (ix, item) in items.iter().enumerate() {
            list = list.child(self.render_row(lv, ix, item, column, side_col, p, cx));
        }
        // a level taller than the screen scrolls, and shows that it does (issue 175: "the context menu often gets cut off")
        let body: AnyElement = if scroll {
            div()
                .relative()
                .child(list)
                .child(Scrollbar::vertical(&handle).id(("menu-scrollbar", lv)).mode(ScrollbarMode::Always))
                .into_any_element()
        } else {
            list.into_any_element()
        };
        v_flex()
            .w_full()
            .px(px(m.pad_x))
            .py(px(m.pad_y))
            .when(quick, |d| d.child(self.render_quick(p, cx)))
            .child(body)
            .into_any_element()
    }
}

impl Render for MenuView {
    /// The in-window fallback (popup mode renders through `LevelView`s instead).
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        let vp = window.viewport_size();
        let area = Bounds::new(point(px(0.), px(0.)), vp);
        let levels = self.levels();
        let rects = self.layout(area, self.pos);
        let mut panels: Vec<AnyElement> = Vec::new();
        for (lv, (items, r)) in levels.iter().zip(&rects).enumerate() {
            let (x, y) = (f32::from(r.origin.x), f32::from(r.origin.y));
            let content = self.render_level(lv, items, &p, Some(f32::from(r.size.height)), cx);
            panels.push(
                div()
                    .id(("menu", lv))
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(menu_w()))
                    .rounded(theme::RADIUS)
                    .bg(p.card_bg)
                    .border_1()
                    .border_color(p.border)
                    .shadow_lg()
                    .text_color(p.text)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                    .on_scroll(|_, _, cx| cx.stop_propagation())
                    .child(content)
                    // Fluent flyout entrance: a short fade with a few pixels of drop
                    .with_animation(("menu-in", lv), Animation::new(Duration::from_millis(140)).with_easing(ease_out_quint()), move |el, t| {
                        el.opacity(t).top(px(y - 6. * (1. - t)))
                    })
                    .into_any_element(),
            );
        }

        // a highlight capsule still on its way: draw again next frame (and only then)
        if self.any_glide_busy() {
            window.request_animation_frame();
        }
        div()
            .id("menu-layer")
            .absolute()
            .inset_0()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|m, ev: &KeyDownEvent, window, cx| m.on_key(ev, window, cx)))
            // click-away
            .on_mouse_down(MouseButton::Left, cx.listener(|_, _, window, cx| close(window, cx)))
            // right-click elsewhere: the click also reaches the list below, which may open a
            // new menu (in either order) — only close if this menu is still the open one
            .on_mouse_down(MouseButton::Right, cx.listener(|_, _, window, cx| {
                let me = cx.entity_id();
                if host(cx).is_some_and(|h| h.view.entity_id() == me) {
                    close(window, cx)
                }
            }))
            .on_scroll(cx.listener(|_, _, window, cx| close(window, cx)))
            .children(panels)
    }
}

/// Result of matching a pressed access key against a menu level (issue 659).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MnemonicMatch {
    None,
    /// Exactly one selectable item matches: execute it (or open it if it is a submenu).
    Activate(usize),
    /// Multiple selectable items share the key: cycle highlight to this row (Win32 menu behaviour).
    Highlight(usize),
}

/// Candidate lowercased mnemonic characters for a keystroke, ignoring Ctrl/Win chords.
/// Checks `key_char` first (handles localized letters and numpad digits) and falls back to `key`
/// (handles Alt+key and non-Latin IMEs such as Korean Hangul where `key_char` is e.g. `"ㅎ"` while `key` is `"g"`).
fn mnemonic_candidates(key: &str, key_char: Option<&str>, ctrl: bool, platform: bool) -> [Option<char>; 2] {
    if ctrl || platform {
        return [None, None];
    }
    let single = |s: &str| {
        let mut it = s.chars();
        let ch = it.next()?;
        (it.next().is_none() && ch.is_alphanumeric()).then(|| ch.to_lowercase().next()).flatten()
    };
    let first = key_char.and_then(single);
    let second = single(key).filter(|c| Some(*c) != first);
    match (first, second) {
        (Some(a), b) => [Some(a), b],
        (None, Some(b)) => [Some(b), None],
        (None, None) => [None, None],
    }
}

/// Matches `ch` against selectable items in one menu level, starting after `current_hl` when cycling duplicates.
fn mnemonic_match(items: &[Item], current_hl: Option<usize>, ch: char) -> MnemonicMatch {
    let mut matches = Vec::new();
    for (ix, item) in items.iter().enumerate() {
        if item.mnemonic_char() == Some(ch) {
            matches.push(ix);
        }
    }
    match matches.as_slice() {
        [] => MnemonicMatch::None,
        &[only] => MnemonicMatch::Activate(only),
        many => {
            let next = current_hl
                .and_then(|cur| many.iter().copied().find(|&ix| ix > cur))
                .unwrap_or(many[0]);
            MnemonicMatch::Highlight(next)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{AfterClose, Capsule, Item, MenuIcon, MnemonicMatch, after_close, capsule_target, level_height, mnemonic_candidates, mnemonic_match, should_reactivate_menu_owner, without_stray_separators};

    #[test]
    fn after_close_restores_refreshes_or_dismisses() {
        assert_eq!(after_close(true, true), AfterClose::Restore);
        assert_eq!(after_close(true, false), AfterClose::Restore);
        assert_eq!(after_close(false, true), AfterClose::RefreshMain);
        assert_eq!(after_close(false, false), AfterClose::DismissOwner);
    }

    /// Issue 368: when an empty "Show more options" row goes, the separators around it do not pile up.
    #[test]
    fn a_removed_row_leaves_no_stray_separators() {
        let a = || Item::action("a", MenuIcon::None, |_, _| {});
        let kinds = |v: &[Item]| v.iter().map(|i| if matches!(i, Item::Separator) { '-' } else { 'a' }).collect::<String>();
        assert_eq!(kinds(&without_stray_separators(vec![a(), Item::Separator, Item::Separator, a()])), "a-a");
        assert_eq!(kinds(&without_stray_separators(vec![a(), Item::Separator])), "a");
        assert_eq!(kinds(&without_stray_separators(vec![Item::Separator, a(), Item::Separator, a()])), "a-a");
    }
    use crate::liquid::metrics;

    fn rows(n: usize, seps: usize) -> Vec<Item> {
        let mut v: Vec<Item> = (0..n).map(|i| Item::action(format!("row {i}"), MenuIcon::None, |_, _| {})).collect();
        v.extend((0..seps).map(|_| Item::Separator));
        v
    }

    #[test]
    fn the_classic_menu_keeps_its_measures() {
        let m = metrics(false);
        // 4 px above and below, 32 px rows, 9 px separators: what the menu always was
        assert_eq!(level_height(&rows(5, 2), false, &m), 8.0 + 5.0 * 32.0 + 2.0 * 9.0);
        // the quick row of icon buttons sits on top
        assert_eq!(level_height(&rows(1, 0), true, &m), 8.0 + 45.0 + 32.0);
    }

    #[test]
    fn the_capsule_follows_the_pointer_and_keeps_its_place_over_a_disabled_row() {
        let items = vec![
            Item::action("a", MenuIcon::None, |_, _| {}),
            Item::action("b (disabled)", MenuIcon::None, |_, _| {}).enabled(false),
            Item::Separator,
            Item::action("c", MenuIcon::None, |_, _| {}),
            Item::sub("d", MenuIcon::None, vec![]),
        ];
        // a chosen row, a sub
        assert_eq!(capsule_target(Some((0, 0)), &[], 0, &items), Capsule::Row(0));
        assert_eq!(capsule_target(Some((0, 4)), &[], 0, &items), Capsule::Row(4));
        // on a disabled row (or a separator) there is no capsule but it is not forgotten: a -> b -> c glides from a to c
        assert_eq!(capsule_target(Some((0, 1)), &[], 0, &items), Capsule::Hidden);
        assert_eq!(capsule_target(Some((0, 2)), &[], 0, &items), Capsule::Hidden);
        // nothing highlighted in this level (the highlight is in another one): it is gone
        assert_eq!(capsule_target(None, &[], 0, &items), Capsule::Gone);
        assert_eq!(capsule_target(Some((1, 0)), &[], 0, &items), Capsule::Gone);
        // a row beyond the level (the items changed under the highlight) is not a row
        assert_eq!(capsule_target(Some((0, 9)), &[], 0, &items), Capsule::Gone);
        // the row whose submenu is open keeps the capsule while the pointer is in the submenu, and over a disabled row of this level
        assert_eq!(capsule_target(Some((1, 0)), &[4], 0, &items), Capsule::Row(4));
        assert_eq!(capsule_target(Some((0, 1)), &[4], 0, &items), Capsule::Row(4));
        // ... but a chosen row under the pointer wins
        assert_eq!(capsule_target(Some((0, 0)), &[4], 0, &items), Capsule::Row(0));
    }

    #[test]
    fn an_extensions_frame_is_split_evenly_above_and_below_its_lines() {
        use super::lines_frame;
        let near = |(a, b): (f32, f32), (c, d): (f32, f32)| (a - c).abs() < 0.001 && (b - d).abs() < 0.001;
        // Bandizip's preview at 100 %, in 24 px rows: seven lines and a frame of 7 px (2 above, 5 below as it paints it), made 8:
        // 4 above and 4 below
        assert!(near(lines_frame(175., 7. * 24., 24., 1.), (4., 176.)));
        // the same room with an archive of two files (three lines, the rest of the room left empty, at the bottom), or "Opening…"
        // alone: the same gap above and the same height, so the row keeps its height while the archive is read
        assert!(near(lines_frame(175., 3. * 24., 24., 1.), (4., 176.)));
        assert!(near(lines_frame(175., 24., 24., 1.), (4., 176.)));
        // an even frame is split as it is; at 150 % the frame is in device pixels (36 px rows, 259 px measured: 7 px)
        assert!(near(lines_frame(230., 7. * 32., 32., 1.), (3., 230.)));
        assert!(near(lines_frame(259. / 1.5, 7. * 24., 24., 1.5), (4. / 1.5, 260. / 1.5)));
        // lines taller than the room: nothing above them, and room for them
        assert!(near(lines_frame(100., 120., 24., 1.), (0., 120.)));
    }

    #[test]
    fn the_liquid_menu_has_34_px_rows_and_6_px_above_and_below() {
        let m = metrics(true);
        assert_eq!(level_height(&rows(5, 2), false, &m), 12.0 + 5.0 * 34.0 + 2.0 * 9.0);
        assert_eq!(Item::Separator.height(&m), 9.0);
        assert_eq!(rows(1, 0)[0].height(&m), 34.0);
    }

    #[test]
    fn mnemonic_keys_activate_unique_matches_and_cycle_duplicates() {
        let items = vec![
            Item::action("반디뷰로 보기(1)", MenuIcon::None, |_, _| {}).mnemonic(Some('1')),
            Item::Separator,
            Item::sub("반디집(G)", MenuIcon::None, vec![]).mnemonic(Some('g')),
            Item::action("Disabled(X)", MenuIcon::None, |_, _| {}).enabled(false).mnemonic(Some('x')),
            Item::action("Compress ZIP(Z)", MenuIcon::None, |_, _| {}).mnemonic(Some('z')),
            Item::action("Test archive(Z)", MenuIcon::None, |_, _| {}).mnemonic(Some('z')),
        ];
        assert_eq!(mnemonic_match(&items, None, '1'), MnemonicMatch::Activate(0));
        assert_eq!(mnemonic_match(&items, None, 'g'), MnemonicMatch::Activate(2));
        assert_eq!(mnemonic_match(&items, None, 'x'), MnemonicMatch::None, "disabled items are skipped");
        assert_eq!(mnemonic_match(&items, None, 'l'), MnemonicMatch::None);
        // duplicate mnemonics cycle highlight in order and wrap around
        assert_eq!(mnemonic_match(&items, None, 'z'), MnemonicMatch::Highlight(4));
        assert_eq!(mnemonic_match(&items, Some(4), 'z'), MnemonicMatch::Highlight(5));
        assert_eq!(mnemonic_match(&items, Some(5), 'z'), MnemonicMatch::Highlight(4));
    }

    #[test]
    fn mnemonic_candidates_handle_ime_alt_and_ignore_ctrl() {
        assert_eq!(mnemonic_candidates("g", Some("g"), false, false), [Some('g'), None]);
        assert_eq!(mnemonic_candidates("g", Some("ㅎ"), false, false), [Some('ㅎ'), Some('g')]);
        assert_eq!(mnemonic_candidates("7", Some("7"), false, false), [Some('7'), None]);
        assert_eq!(mnemonic_candidates("g", None, false, false), [Some('g'), None]);
        assert_eq!(mnemonic_candidates("g", Some("g"), true, false), [None, None]);
        assert_eq!(mnemonic_candidates("g", Some("g"), false, true), [None, None]);
        assert_eq!(mnemonic_candidates("enter", None, false, false), [None, None]);
    }

    #[test]
    fn menu_owner_is_not_reactivated_when_command_opens_a_new_window() {
        assert!(should_reactivate_menu_owner(false, &[1u64, 2], &[1]), "popup closed, no new window opened");
        assert!(should_reactivate_menu_owner(false, &[1u64], &[1]));
        assert!(!should_reactivate_menu_owner(true, &[1u64], &[1]), "another menu opened meanwhile");
        assert!(!should_reactivate_menu_owner(false, &[1u64, 2], &[1, 3]), "new window opened: keep focus on it");
    }

    #[test]
    fn monochrome_shell_mask_tints_foreground_and_keeps_background_transparent() {
        use super::tint_monochrome_bgra;
        use crate::theme::Palette;
        // 2 pixels: transparent background (1-bit white), opaque foreground (0-bit black)
        let mask = [0, 0, 0, 0, 0, 0, 0, 255];

        let dark = tint_monochrome_bgra(&mask, Palette::dark().text);
        assert_eq!(&dark[0..4], &[0, 0, 0, 0], "background stays transparent on dark menu");
        assert_eq!(&dark[4..7], &[255, 255, 255], "foreground takes dark menu white text colour");
        assert!(dark[7] > 200, "foreground stays visible");

        let light = tint_monochrome_bgra(&mask, Palette::light().text);
        assert_eq!(&light[0..4], &[0, 0, 0, 0], "background stays transparent on light menu");
        assert_eq!(&light[4..7], &[0, 0, 0], "foreground takes light menu dark text colour");
        assert!(light[7] > 200, "foreground stays visible");
    }
}
