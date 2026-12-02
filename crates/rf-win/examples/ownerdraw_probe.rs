//! The shell context menu of one file as rustyfiles reads it, with the owner-drawn rows (those a handler paints itself: Bandizip's
//! archive preview, Honeyview's thumbnail) painted into pictures. Prints the menu's rows and saves each picture as a PNG.
//!
//! Read-only: the menu is built and thrown away, no command is run. No window is shown.
//!
//!   cargo run -p rf-win --example ownerdraw_probe -- <file> <folder for the PNGs> [light|dark]

use std::path::PathBuf;

use rf_win::ctxmenu::{self, ShellItem, ShellTarget};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};

fn show(items: &[ShellItem], depth: usize, out: &std::path::Path, n: &mut usize) {
    for it in items {
        let pad = "  ".repeat(depth);
        if it.separator {
            println!("{pad}----");
        } else if let Some(p) = &it.picture {
            *n += 1;
            let file = out.join(format!("ownerdrawn-{n}.png"));
            // premultiplied BGRA to straight RGBA
            let mut rgba = Vec::with_capacity(p.bgra.len());
            for px in p.bgra.chunks_exact(4) {
                let a = px[3] as u32;
                let un = |c: u8| if a == 0 { 0 } else { ((c as u32 * 255 + a / 2) / a).min(255) as u8 };
                rgba.extend_from_slice(&[un(px[2]), un(px[1]), un(px[0]), px[3]]);
            }
            let opaque = p.bgra.chunks_exact(4).filter(|px| px[3] == 255).count();
            image::RgbaImage::from_raw(p.width, p.height, rgba).map(|img| img.save(&file));
            // also laid over a menu's background (light #F9F9F9, dark #2C2C2C), to see it as the menu shows it
            for (name, bg) in [("light", [0xF9u32, 0xF9, 0xF9]), ("dark", [0x2C, 0x2C, 0x2C])] {
                let mut over = Vec::with_capacity(p.bgra.len());
                for px in p.bgra.chunks_exact(4) {
                    let a = px[3] as u32;
                    let mix = |c: u8, b: u32| (c as u32 + b * (255 - a) / 255).min(255) as u8;
                    over.extend_from_slice(&[mix(px[2], bg[0]), mix(px[1], bg[1]), mix(px[0], bg[2]), 255]);
                }
                let f = out.join(format!("ownerdrawn-{n}-on-{name}.png"));
                image::RgbaImage::from_raw(p.width, p.height, over).map(|img| img.save(&f));
            }
            println!("{pad}[picture {}x{}, {opaque} opaque px, id {}] -> {}", p.width, p.height, it.id, file.display());
            for d in &it.drawn {
                match d {
                    rf_win::menu_look::Drawn::Text { x, top, bottom, text, centred, .. } => println!("{pad}    text {text:?} at {x} ({top}..{bottom}){}", if *centred { " centred" } else { "" }),
                    rf_win::menu_look::Drawn::Picture { x, y, picture } => {
                        let f = out.join(format!("piece-{n}-{x}-{y}.png"));
                        let mut rgba = Vec::with_capacity(picture.bgra.len());
                        for px in picture.bgra.chunks_exact(4) {
                            let a = px[3] as u32;
                            let un = |c: u8| if a == 0 { 0 } else { ((c as u32 * 255 + a / 2) / a).min(255) as u8 };
                            rgba.extend_from_slice(&[un(px[2]), un(px[1]), un(px[0]), px[3]]);
                        }
                        image::RgbaImage::from_raw(picture.width, picture.height, rgba).map(|img| img.save(&f));
                        println!("{pad}    picture {}x{} at ({x},{y}) -> {}", picture.width, picture.height, f.display());
                    }
                }
            }
        } else {
            println!("{pad}{} (id {}{}) verb {:?}", it.label, it.id, if it.children.is_empty() { "" } else { ", submenu" }, it.verb);
            show(&it.children, depth + 1, out, n);
        }
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let file = PathBuf::from(args.next().expect("a file"));
    let out = PathBuf::from(args.next().expect("a folder for the PNGs"));
    std::fs::create_dir_all(&out).unwrap();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    // a third argument, "light" or "dark": painted in rustyfiles' menu's look (Segoe UI 14 px, that theme's text colour)
    let theme = args.next();
    if let Some(t) = &theme {
        let dark = t == "dark";
        rf_win::menu_look::set_look(Some(rf_win::menu_look::MenuLook {
            font: "Segoe UI".into(),
            font_px: 14,
            line_px: 32,
            icon_gap_px: 12,
            icon_px: 16,
            text: if dark { 0x00FF_FFFF } else { 0x001A_1A1A },
            grey_text: if dark { 0x0080_8080 } else { 0x0080_8080 },
            back: if dark { 0x002C_2C2C } else { 0x00F9_F9F9 },
        }));
    }
    // built twice: the second time the extensions are loaded already (and so answered as rustyfiles' menu from the start)
    if std::env::var_os("TWICE").is_some() {
        let (s0, _) = ctxmenu::build(HWND::default(), &ShellTarget::Items(vec![file.clone()]), false).expect("menu");
        ctxmenu::release(s0);
    }
    let t = std::time::Instant::now();
    let (session, items) = ctxmenu::build(HWND::default(), &ShellTarget::Items(vec![file]), false).expect("menu");
    let built = t.elapsed();
    println!("== built in {built:?}");
    let mut n = 0;
    show(&items, 0, &out, &mut n);
    println!("== {n} owner-drawn pictures");
    // POLL=<ms>: have the extensions paint their rows again every that many ms, for 10 s, and say when a picture changes
    if let Some(ms) = std::env::var("POLL").ok().and_then(|v| v.parse::<u64>().ok()) {
        let mut last: Vec<(u32, u64)> = Vec::new();
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(10) {
            let t = std::time::Instant::now();
            let again = ctxmenu::repaint_owner_drawn(session).expect("repaint");
            let took = t.elapsed();
            let sig: Vec<(u32, u64)> = again
                .iter()
                .map(|(id, p, d)| {
                    use std::hash::{Hash, Hasher};
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    p.bgra.hash(&mut h);
                    d.len().hash(&mut h);
                    (*id, h.finish())
                })
                .collect();
            if sig != last {
                println!("== at {:?} after the menu was built: changed (this painting took {took:?})", start.elapsed() + built);
                last = sig;
            }
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }
    }
    // REPAINT=<ms>: wait that long, then have the extensions paint their rows again (an archive still being read the first time)
    if let Some(ms) = std::env::var("REPAINT").ok().and_then(|v| v.parse::<u64>().ok()) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
        let again = ctxmenu::repaint_owner_drawn(session).expect("repaint");
        let items: Vec<ShellItem> = again
            .into_iter()
            .map(|(id, picture, drawn)| ShellItem { id, label: String::new(), hint: None, mnemonic: None, verb: String::new(), icon: None, enabled: true, separator: false, children: Vec::new(), deferred: None, picture: Some(picture), drawn })
            .collect();
        println!("== painted again after {ms} ms");
        show(&items, 0, &out.join("again"), &mut 0);
    }
    ctxmenu::release(session);
}
