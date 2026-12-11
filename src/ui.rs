//! One layered, always-on-top card per project (GDI+, per-pixel alpha), a tray
//! icon with a project/spacing menu, edge snapping and collapse-to-arrow tabs.

use crate::state::{self, Attach, Rel, Collapsed, Corner, Edge, HSnap, Placement, Project, State, Status, VSnap};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU32, Ordering};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::GdiPlus::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const WM_TRAY: u32 = WM_APP + 1;
const WM_REFRESH: u32 = WM_APP + 2;
const TIMER_SPIN: usize = 1;
const WM_MOUSELEAVE: u32 = 0x02A3;

const CMD_HIDE_ALL: usize = 1;
const CMD_SHOW_ALL: usize = 2;
const CMD_CLICK_THROUGH: usize = 3;
const CMD_RESET_POS: usize = 4;
const CMD_QUIT: usize = 5;
const CMD_PROJECT_BASE: usize = 1000;
const CMD_SPACING_BASE: usize = 2000;
const SPACINGS: [i32; 8] = [0, 3, 5, 8, 12, 16, 24, 32];
const CMD_SNAP_BASE: usize = 3000;
const CMD_CARRY_LEFT: usize = 6;
const CMD_CARRY_RIGHT: usize = 7;
const SNAPS: [i32; 6] = [0, 7, 14, 21, 28, 42];

const PIXEL_FORMAT_32BPP_PARGB: i32 = 0x000E_200B;

static MAIN: AtomicIsize = AtomicIsize::new(0);
static ANGLE: AtomicI32 = AtomicI32::new(0);
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
static DRAGGING: AtomicBool = AtomicBool::new(false);

/// Which sides of a card are glued to a neighbour: (top, bottom, left, right).
type Merge = (bool, bool, bool, bool);
const NO_MERGE: Merge = (false, false, false, false);

thread_local! {
    /// project name -> card window handle (UI thread only)
    static CARDS: RefCell<Vec<(String, isize)>> = const { RefCell::new(Vec::new()) };
    /// project name -> (merged with a card above, merged with a card below)
    static FLAGS: RefCell<HashMap<String, Merge>> = RefCell::new(HashMap::new());
    static DRAG: RefCell<Option<Drag>> = const { RefCell::new(None) };
    /// the element under the mouse: (project name, element)
    static HOVER: RefCell<Option<(String, Hover)>> = const { RefCell::new(None) };
    /// project name -> action button rectangles (client px) from the last render
    static PILLS: RefCell<HashMap<String, Vec<RECT>>> = RefCell::new(HashMap::new());
    /// project name -> (item index, rectangle) of items that can be toggled (done <-> review)
    static ITEMS: RefCell<HashMap<String, Vec<(usize, RECT)>>> = RefCell::new(HashMap::new());
    /// reorder drag of a pending task: (project, current index, moved yet)
    static REORDER: RefCell<Option<(String, usize, bool)>> = const { RefCell::new(None) };
    static TRACKED: RefCell<Vec<isize>> = const { RefCell::new(Vec::new()) };
}

/// A clickable thing on a card.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Hover {
    Close,
    Tab,
    Action(usize),
    Item(usize),
}

/// State of a drag in progress: the cards carried along and the ones left behind.
#[derive(Clone)]
struct Drag {
    // name, hwnd, dx, dy (relative to the dragged card), width, height
    members: Vec<(String, isize, i32, i32, i32, i32)>,
    others: Vec<RECT>,
}

/// Asks the UI thread to shut the overlay down (state is already saved).
pub fn request_quit() {
    let h = MAIN.load(Ordering::SeqCst);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(HWND(h as *mut c_void), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

/// Safe to call from any thread: asks the UI thread to redraw from the shared state.
pub fn request_refresh() {
    let h = MAIN.load(Ordering::SeqCst);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(HWND(h as *mut c_void), WM_REFRESH, WPARAM(0), LPARAM(0));
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}
fn wz(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
fn scale() -> f32 {
    unsafe { GetDpiForSystem() as f32 / 96.0 }
}
const fn argb(a: u32, r: u32, g: u32, b: u32) -> u32 {
    (a << 24) | (r << 16) | (g << 8) | b
}
fn margin_px(margin: i32) -> i32 {
    (margin as f32 * scale()).round() as i32
}

fn card_hwnd(name: &str) -> Option<HWND> {
    CARDS.with(|c| c.borrow().iter().find(|(n, _)| n == name).map(|(_, h)| HWND(*h as *mut c_void)))
}
fn name_of(h: HWND) -> Option<String> {
    CARDS.with(|c| c.borrow().iter().find(|(_, x)| *x == h.0 as isize).map(|(n, _)| n.clone()))
}

// ---------------------------------------------------------------- drawing

struct Canvas {
    g: *mut GpGraphics,
    family: *mut GpFontFamily,
    fmt: *mut GpStringFormat,
    s: f32,
    hover: Cell<Option<Hover>>,
    pills: RefCell<Vec<RECT>>,
    items: RefCell<Vec<(usize, RECT)>>,
}

impl Canvas {
    unsafe fn new(g: *mut GpGraphics, s: f32) -> Canvas {
        GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
        GdipSetTextRenderingHint(g, TextRenderingHintAntiAlias);
        let mut family = null_mut();
        GdipCreateFontFamilyFromName(w!("Consolas"), null_mut(), &mut family);
        let mut fmt = null_mut();
        GdipStringFormatGetGenericTypographic(&mut fmt);
        Canvas { g, family, fmt, s, hover: Cell::new(None), pills: RefCell::new(Vec::new()), items: RefCell::new(Vec::new()) }
    }

    unsafe fn free(self) {
        GdipDeleteFontFamily(self.family);
        GdipDeleteGraphics(self.g);
    }

    unsafe fn font(&self, px: f32, bold: bool) -> *mut GpFont {
        let mut f = null_mut();
        GdipCreateFont(self.family, px * self.s, if bold { 1 } else { 0 }, UnitPixel, &mut f);
        f
    }

    unsafe fn measure(&self, text: &str, f: *mut GpFont, max_w: f32) -> RectF {
        let t = wide(text);
        let rect = RectF { X: 0.0, Y: 0.0, Width: max_w, Height: 10000.0 };
        let mut bb = RectF::default();
        GdipMeasureString(self.g, PCWSTR(t.as_ptr()), t.len() as i32, f, &rect, self.fmt, &mut bb, null_mut(), null_mut());
        bb
    }

    /// Measures wrapped text and, when `draw`, paints it. Returns the height used.
    unsafe fn text(&self, text: &str, f: *mut GpFont, color: u32, x: f32, y: f32, max_w: f32, draw: bool) -> f32 {
        let h = self.measure(text, f, max_w).Height;
        if draw {
            let t = wide(text);
            let rect = RectF { X: x, Y: y, Width: max_w, Height: h + 4.0 };
            let mut brush = null_mut();
            GdipCreateSolidFill(color, &mut brush);
            GdipDrawString(self.g, PCWSTR(t.as_ptr()), t.len() as i32, f, &rect, self.fmt, brush as *mut GpBrush);
            GdipDeleteBrush(brush as *mut GpBrush);
        }
        h
    }

    unsafe fn line_height(&self, f: *mut GpFont) -> f32 {
        self.measure("Ag", f, 1000.0).Height
    }

    unsafe fn pen(&self, color: u32, width: f32) -> *mut GpPen {
        let mut p = null_mut();
        GdipCreatePen1(color, width * self.s, UnitPixel, &mut p);
        GdipSetPenStartCap(p, LineCapRound);
        GdipSetPenEndCap(p, LineCapRound);
        GdipSetPenLineJoin(p, LineJoinRound);
        p
    }

    unsafe fn fill_rect(&self, x: f32, y: f32, w: f32, h: f32, color: u32) {
        let mut brush = null_mut();
        GdipCreateSolidFill(color, &mut brush);
        GdipFillRectangle(self.g, brush as *mut GpBrush, x, y, w, h);
        GdipDeleteBrush(brush as *mut GpBrush);
    }

    unsafe fn fill_rounded(&self, x: f32, y: f32, w: f32, h: f32, r: f32, fill: u32, border: u32) {
        let mut path = null_mut();
        GdipCreatePath(FillModeAlternate, &mut path);
        let d = r * 2.0;
        GdipAddPathArc(path, x, y, d, d, 180.0, 90.0);
        GdipAddPathArc(path, x + w - d, y, d, d, 270.0, 90.0);
        GdipAddPathArc(path, x + w - d, y + h - d, d, d, 0.0, 90.0);
        GdipAddPathArc(path, x, y + h - d, d, d, 90.0, 90.0);
        GdipClosePathFigure(path);
        let mut brush = null_mut();
        GdipCreateSolidFill(fill, &mut brush);
        GdipFillPath(self.g, brush as *mut GpBrush, path);
        GdipDeleteBrush(brush as *mut GpBrush);
        let pen = self.pen(border, 1.0);
        GdipDrawPath(self.g, pen, path);
        GdipDeletePen(pen);
        GdipDeletePath(path);
    }

    unsafe fn icon(&self, status: Status, cx: f32, cy: f32, r: f32) {
        let s = self.s;
        match status {
            Status::Completed => {
                let mut brush = null_mut();
                GdipCreateSolidFill(argb(255, 166, 166, 166), &mut brush);
                GdipFillEllipse(self.g, brush as *mut GpBrush, cx - r, cy - r, r * 2.0, r * 2.0);
                GdipDeleteBrush(brush as *mut GpBrush);
                let pen = self.pen(argb(255, 0, 0, 0), 1.6);
                let pts = [
                    PointF { X: cx - 0.46 * r, Y: cy + 0.02 * r },
                    PointF { X: cx - 0.10 * r, Y: cy + 0.40 * r },
                    PointF { X: cx + 0.50 * r, Y: cy - 0.38 * r },
                ];
                GdipDrawLines(self.g, pen, pts.as_ptr(), 3);
                GdipDeletePen(pen);
            }
            Status::InProgress => {
                let pen = self.pen(argb(255, 255, 255, 255), 1.6);
                let a = ANGLE.load(Ordering::Relaxed) as f32;
                GdipDrawArc(self.g, pen, cx - r + s, cy - r + s, (r - s) * 2.0, (r - s) * 2.0, a, 270.0);
                GdipDeletePen(pen);
            }
            Status::Review => {
                let amber = argb(255, 255, 190, 60);
                let ring = self.pen(amber, 1.4);
                GdipDrawEllipse(self.g, ring, cx - r + s, cy - r + s, (r - s) * 2.0, (r - s) * 2.0);
                GdipDeletePen(ring);
                let mut br = null_mut();
                GdipCreateSolidFill(amber, &mut br);
                GdipFillEllipse(self.g, br as *mut GpBrush, cx - 0.9 * s, cy - 0.62 * r, 1.8 * s, 1.8 * s);
                GdipDeleteBrush(br as *mut GpBrush);
                let stem = self.pen(amber, 1.5);
                GdipDrawLine(self.g, stem, cx, cy - 0.12 * r, cx, cy + 0.5 * r);
                GdipDeletePen(stem);
            }
            Status::Pending => {
                let pen = self.pen(argb(255, 140, 140, 140), 1.3);
                for i in 0..8 {
                    GdipDrawArc(self.g, pen, cx - r + s, cy - r + s, (r - s) * 2.0, (r - s) * 2.0, i as f32 * 45.0, 24.0);
                }
                GdipDeletePen(pen);
            }
        }
    }

    /// Lays one project card out. With `draw == false` it only measures. Returns the total height.
    unsafe fn layout(&self, p: &Project, width: f32, draw: bool) -> f32 {
        let s = self.s;
        let pad = 10.0 * s;
        let icon_d = 11.0 * s;
        let text_x = pad + icon_d + 8.0 * s;
        let mut y = pad;

        let f_intro = self.font(12.0, false);
        let f_title = self.font(11.5, true);
        let f_item = self.font(12.0, false);
        let f_small = self.font(11.0, false);
        let f_ask = self.font(11.5, true);

        // header: project name on the left, close button on the right
        let lh_small = self.line_height(f_title);
        let close = close_rect(width as i32, s);
        let hh = lh_small.max((close.bottom - close.top) as f32);
        if draw {
            let shown = if p.title.is_empty() { &p.name } else { &p.title };
            let name: String = if shown.chars().count() > 24 {
                shown.chars().take(23).chain(Some('…')).collect()
            } else {
                shown.clone()
            };
            self.text(&name, f_title, argb(255, 255, 255, 255), pad, y + (hh - lh_small) / 2.0, width - 2.0 * pad - 20.0 * s, true);
            let hot = self.hover.get() == Some(Hover::Close);
            if hot {
                let mut hb = null_mut();
                GdipCreateSolidFill(argb(255, 75, 75, 75), &mut hb);
                GdipFillRectangle(self.g, hb as *mut GpBrush, close.left as f32, close.top as f32, (close.right - close.left) as f32, (close.bottom - close.top) as f32);
                GdipDeleteBrush(hb as *mut GpBrush);
            }
            let pen = self.pen(if hot { argb(255, 255, 255, 255) } else { argb(255, 200, 200, 200) }, 1.3);
            let inset = 3.5 * s;
            let (l, t, r, b) = (close.left as f32 + inset, close.top as f32 + inset, close.right as f32 - inset, close.bottom as f32 - inset);
            GdipDrawLine(self.g, pen, l, t, r, b);
            GdipDrawLine(self.g, pen, l, b, r, t);
            GdipDeletePen(pen);
        }
        y += hh + 8.0 * s;

        if !p.intro.is_empty() {
            y += self.text(&p.intro, f_intro, argb(255, 160, 160, 160), pad, y, width - 2.0 * pad, draw) + 8.0 * s;
        }

        let lh = self.line_height(f_item);
        for (idx, it) in p.items.iter().enumerate() {
            let toggle = matches!(it.status, Status::Completed | Status::Review | Status::Pending);
            if draw && toggle {
                let ih = self.measure(&it.content, f_item, width - text_x - pad).Height.max(lh);
                let rc = RECT { left: 0, top: (y - 2.0 * s) as i32, right: width as i32, bottom: (y + ih + 3.0 * s) as i32 };
                self.items.borrow_mut().push((idx, rc));
                if self.hover.get() == Some(Hover::Item(idx)) {
                    self.fill_rect(0.0, y - 2.0 * s, width, ih + 5.0 * s, argb(255, 48, 48, 48));
                }
            }
            let color = match it.status {
                Status::Completed => argb(255, 154, 154, 154),
                Status::InProgress => argb(255, 255, 255, 255),
                Status::Pending => argb(255, 140, 140, 140),
                Status::Review => argb(255, 255, 214, 150),
            };
            let h = self.text(&it.content, f_item, color, text_x, y, width - text_x - pad, draw);
            if draw {
                self.icon(it.status, pad + icon_d / 2.0, y + lh / 2.0, icon_d / 2.0 - s);
            }
            y += h.max(lh) + 6.0 * s;
        }
        if !p.items.is_empty() {
            y -= 2.0 * s;
        }

        if let Some(recap) = &p.recap {
            if !p.items.is_empty() {
                if draw {
                    let pen = self.pen(argb(255, 60, 60, 60), 1.0);
                    GdipDrawLine(self.g, pen, pad, y, width - pad, y);
                    GdipDeletePen(pen);
                }
                y += 7.0 * s;
            }
            y += self.text(recap, f_small, argb(255, 181, 181, 181), pad, y, width - 2.0 * pad, draw) + 6.0 * s;
            if p.ask.is_some() || (p.state_mode && !p.actions.is_empty()) {
                if let Some(ask) = &p.ask {
                    y += self.text(ask, f_ask, argb(255, 255, 255, 255), pad, y, width - 2.0 * pad, draw) + 6.0 * s;
                }
                let mut x = pad;
                let mut rows = 1;
                for (i, label) in p.actions.iter().enumerate() {
                    let tw = self.measure(label, f_small, 1000.0).Width;
                    let pw = tw + 14.0 * s;
                    let ph = lh_small + 6.0 * s;
                    if x > pad && x + pw > width - pad {
                        x = pad;
                        y += ph + 4.0 * s;
                        rows += 1;
                    }
                    if draw {
                        self.pills.borrow_mut().push(RECT { left: x as i32, top: y as i32, right: (x + pw) as i32, bottom: (y + ph) as i32 });
                        let primary = i == 0 && !p.state_mode;
                        let hot = self.hover.get() == Some(Hover::Action(i));
                        let chosen = if p.state_mode { p.selected.as_deref() == Some(label.as_str()) } else { p.answer.as_deref() == Some(label.as_str()) };
                        let (fill, border, fg) = if chosen {
                            (argb(255, 130, 220, 150), argb(255, 130, 220, 150), argb(255, 10, 30, 15))
                        } else if primary {
                            (if hot { argb(255, 255, 255, 255) } else { argb(255, 232, 232, 232) }, argb(255, 232, 232, 232), argb(255, 24, 24, 24))
                        } else {
                            (
                                if hot { argb(255, 70, 70, 70) } else { argb(255, 30, 30, 30) },
                                if hot { argb(255, 190, 190, 190) } else { argb(255, 70, 70, 70) },
                                argb(255, 235, 235, 235),
                            )
                        };
                        self.fill_rounded(x, y, pw, ph, 2.0 * s, fill, border);
                        self.text(label, f_small, fg, x + 7.0 * s, y + 3.0 * s, pw, true);
                    }
                    x += pw + 5.0 * s;
                }
                let _ = rows;
                if !p.actions.is_empty() {
                    y += lh_small + 6.0 * s + 6.0 * s;
                }
            }
        }

        GdipDeleteFont(f_intro);
        GdipDeleteFont(f_item);
        GdipDeleteFont(f_small);
        GdipDeleteFont(f_ask);
        y + pad - 4.0 * s
    }
}

fn close_rect(width_px: i32, s: f32) -> RECT {
    let pad = (10.0 * s).round() as i32;
    let size = (14.0 * s).round() as i32;
    RECT { left: width_px - pad - size, top: pad, right: width_px - pad, bottom: pad + size }
}

/// Renders into a premultiplied 32-bit DIB and pushes it as the window's surface.
unsafe fn with_surface(hwnd: HWND, wi: i32, hi: i32, s: f32, f: &dyn Fn(&Canvas)) {
    let screen = GetDC(HWND::default());
    let memdc = CreateCompatibleDC(screen);
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: wi,
            biHeight: -hi,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut c_void = null_mut();
    let dib = CreateDIBSection(memdc, &bmi, DIB_RGB_COLORS, &mut bits, HANDLE::default(), 0);
    let std::result::Result::Ok(dib) = dib else {
        let _ = DeleteDC(memdc);
        ReleaseDC(HWND::default(), screen);
        return;
    };
    let old = SelectObject(memdc, dib);

    let mut bmp = null_mut();
    GdipCreateBitmapFromScan0(wi, hi, wi * 4, PIXEL_FORMAT_32BPP_PARGB, Some(bits as *const u8), &mut bmp);
    let mut g = null_mut();
    GdipGetImageGraphicsContext(bmp as *mut GpImage, &mut g);
    let c = Canvas::new(g, s);
    f(&c);
    c.free();
    GdipDisposeImage(bmp as *mut GpImage);

    let size = SIZE { cx: wi, cy: hi };
    let src = POINT { x: 0, y: 0 };
    let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8 };
    let _ = UpdateLayeredWindow(hwnd, screen, None, Some(&size), memdc, Some(&src), COLORREF(0), Some(&blend), ULW_ALPHA);

    SelectObject(memdc, old);
    let _ = DeleteObject(dib);
    let _ = DeleteDC(memdc);
    ReleaseDC(HWND::default(), screen);
}

unsafe fn render_card(hwnd: HWND, p: &Project, merge: Merge) -> (i32, i32) {
    let s = scale();
    let width = (190.0 * s).round();
    let screen = GetDC(HWND::default());
    let mut mg = null_mut();
    GdipCreateFromHDC(screen, &mut mg);
    let mc = Canvas::new(mg, s);
    let height = mc.layout(p, width, false).ceil();
    mc.free();
    ReleaseDC(HWND::default(), screen);

    let name = name_of(hwnd).unwrap_or_default();
    let hover = hover_of(&name);
    with_surface(hwnd, width as i32, height as i32, s, &|c| {
        c.hover.set(hover);
        let mut bg = null_mut();
        GdipCreateSolidFill(argb(185, 0, 0, 0), &mut bg);
        GdipFillRectangle(c.g, bg as *mut GpBrush, 0.0, 0.0, width, height);
        GdipDeleteBrush(bg as *mut GpBrush);
        // No border at all on merged sides, so stacked cards read as one surface.
        let edge = c.pen(argb(150, 90, 90, 90), 1.0);
        let (l, r, t, b) = (0.5, width - 0.5, 0.5, height - 0.5);
        if !merge.2 {
            GdipDrawLine(c.g, edge, l, t, l, b);
        }
        if !merge.3 {
            GdipDrawLine(c.g, edge, r, t, r, b);
        }
        if !merge.0 {
            GdipDrawLine(c.g, edge, l, t, r, t);
        }
        if !merge.1 {
            GdipDrawLine(c.g, edge, l, b, r, b);
        }
        GdipDeletePen(edge);
        c.layout(p, width, true);
        PILLS.with(|m| m.borrow_mut().insert(name.clone(), c.pills.borrow().clone()));
        ITEMS.with(|m| m.borrow_mut().insert(name.clone(), c.items.borrow().clone()));
    });
    (width as i32, height as i32)
}

/// Pixel-art arrow cell test; the arrow points from `edge` into the screen.
fn arrow_filled(edge: Edge, x: i32, y: i32) -> bool {
    match edge {
        Edge::Right => x >= (y - 4).abs(),
        Edge::Left => (4 - x) >= (y - 4).abs(),
        Edge::Bottom => y >= (x - 4).abs(),
        Edge::Top => (4 - y) >= (x - 4).abs(),
    }
}

unsafe fn render_tab(hwnd: HWND, edge: Edge, review: bool) -> (i32, i32) {
    let s = scale();
    let hot = hover_of(&name_of(hwnd).unwrap_or_default()) == Some(Hover::Tab);
    let cell = ((1.25 * s).round() as i32).max(2);
    let (gw, gh) = if matches!(edge, Edge::Left | Edge::Right) { (5, 9) } else { (9, 5) };
    let pad = 2 * cell;
    let (tw, th) = (gw * cell + 2 * pad, gh * cell + 2 * pad);
    with_surface(hwnd, tw, th, s, &|c| {
        GdipSetSmoothingMode(c.g, SmoothingModeNone);
        let mut bg = null_mut();
        GdipCreateSolidFill(if hot { argb(240, 45, 45, 45) } else { argb(200, 0, 0, 0) }, &mut bg);
        GdipFillRectangleI(c.g, bg as *mut GpBrush, 0, 0, tw, th);
        GdipDeleteBrush(bg as *mut GpBrush);
        let pen = c.pen(if hot { argb(255, 255, 255, 255) } else { argb(200, 120, 120, 120) }, 1.0 / s);
        GdipDrawRectangleI(c.g, pen, 0, 0, tw - 1, th - 1);
        GdipDeletePen(pen);
        let mut fg = null_mut();
        GdipCreateSolidFill(if hot { argb(255, 255, 214, 120) } else { argb(255, 255, 255, 255) }, &mut fg);
        for gy in 0..gh {
            for gx in 0..gw {
                if arrow_filled(edge, gx, gy) {
                    GdipFillRectangleI(c.g, fg as *mut GpBrush, pad + gx * cell, pad + gy * cell, cell, cell);
                }
            }
        }
        GdipDeleteBrush(fg as *mut GpBrush);
        if review {
            // amber pixel in the corner: this project is waiting for you
            let mut am = null_mut();
            GdipCreateSolidFill(argb(255, 255, 190, 60), &mut am);
            GdipFillRectangleI(c.g, am as *mut GpBrush, 2, 2, cell, cell);
            GdipDeleteBrush(am as *mut GpBrush);
        }
    });
    (tw, th)
}

// ------------------------------------------------------------ placement

unsafe fn primary_wa() -> RECT {
    let mut r = RECT::default();
    let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut r as *mut RECT as *mut c_void), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
    r
}

unsafe fn monitor_work(m: HMONITOR) -> RECT {
    let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    if GetMonitorInfoW(m, &mut mi).as_bool() {
        mi.rcWork
    } else {
        primary_wa()
    }
}
unsafe fn wa_at(x: i32, y: i32) -> RECT {
    monitor_work(MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST))
}
unsafe fn wa_of_rect(r: &RECT) -> RECT {
    monitor_work(MonitorFromRect(r, MONITOR_DEFAULTTONEAREST))
}

/// Snaps one axis to `lo + m` or `hi - size - m` within `t` pixels. Returns the value and -1/0/1.
fn snap_axis(start: i32, size: i32, lo: i32, hi: i32, m: i32, t: i32) -> (i32, i32) {
    let low = lo + m;
    let high = hi - size - m;
    if (start - low).abs() <= t {
        (low, -1)
    } else if (start - high).abs() <= t {
        (high, 1)
    } else {
        (start, 0)
    }
}

unsafe fn standalone(st: &State, p: &Project, w: i32, h: i32, m: i32, wa0: &RECT, stack: &mut i32) -> (i32, i32) {
    if let Some(pl) = p.placement {
        let wa = wa_at(pl.x + w / 2, pl.y + h / 2);
        let px = match pl.h {
            HSnap::Left => wa.left + m,
            HSnap::Right => wa.right - w - m,
            HSnap::None => pl.x,
        };
        let py = match pl.v {
            VSnap::Top => wa.top + m,
            VSnap::Bottom => wa.bottom - h - m,
            VSnap::None => pl.y,
        };
        return (px.clamp(wa.left, (wa.right - w).max(wa.left)), py.clamp(wa.top, (wa.bottom - h).max(wa.top)));
    }
    // unplaced cards stack in the default corner, touching (so they merge)
    let x = match st.corner {
        Corner::TopLeft | Corner::BottomLeft => wa0.left + m,
        _ => wa0.right - w - m,
    };
    let y = match st.corner {
        Corner::TopLeft | Corner::TopRight => wa0.top + m + *stack,
        _ => wa0.bottom - h - m - *stack,
    };
    *stack += h;
    (x, y)
}

fn rect_at(x: i32, y: i32, w: i32, h: i32) -> RECT {
    RECT { left: x, top: y, right: x + w, bottom: y + h }
}

/// Moves every card to where it belongs. Returns the rectangles of the non-collapsed cards.
unsafe fn position_all(st: &State, sizes: &[(String, i32, i32)]) -> HashMap<String, RECT> {
    let mut cards: HashMap<String, RECT> = HashMap::new();
    if DRAGGING.load(Ordering::Relaxed) {
        return cards;
    }
    let s = scale();
    let _ = s;
    let m = margin_px(st.margin);
    let wa0 = primary_wa();
    let mut stack = 0;
    let mut tabs: Vec<(String, RECT)> = Vec::new();
    let size_of = |n: &str| sizes.iter().find(|(x, _, _)| x == n).map(|(_, w, h)| (*w, *h));
    let mut pending: Vec<&Project> = Vec::new();

    // cards with a saved spot first; unplaced cards then stack in the default corner clear of them
    let order: Vec<&Project> = st.projects.iter().filter(|p| p.shown() && p.collapsed.is_none() && p.attach.is_none() && p.placement.is_none()).collect();
    for p in st.projects.iter().filter(|p| p.shown()).chain(order.iter().copied().filter(|_| false)) {
        let unplaced = p.collapsed.is_none() && p.attach.is_none() && p.placement.is_none();
        if unplaced {
            continue;
        }
        let Some((w, h)) = size_of(&p.name) else { continue };
        if let Some(c) = p.collapsed {
            let horiz = matches!(c.edge, Edge::Left | Edge::Right);
            let wa = wa_at(if horiz { c.pos } else { c.at }, if horiz { c.at } else { c.pos });
            let (x, y) = match c.edge {
                Edge::Left => (wa.left, (c.at - h / 2).clamp(wa.top, (wa.bottom - h).max(wa.top))),
                Edge::Right => (wa.right - w, (c.at - h / 2).clamp(wa.top, (wa.bottom - h).max(wa.top))),
                Edge::Top => ((c.at - w / 2).clamp(wa.left, (wa.right - w).max(wa.left)), wa.top),
                Edge::Bottom => ((c.at - w / 2).clamp(wa.left, (wa.right - w).max(wa.left)), wa.bottom - h),
            };
            tabs.push((p.name.clone(), rect_at(x, y, w, h)));
        } else if p.attach.is_some() {
            pending.push(p);
        } else {
            let (x, y) = standalone(st, p, w, h, m, &wa0, &mut stack);
            cards.insert(p.name.clone(), rect_at(x, y, w, h));
        }
    }

    for p in order {
        let Some((w, h)) = size_of(&p.name) else { continue };
        let nx = match st.corner {
            Corner::TopLeft | Corner::BottomLeft => wa0.left + m,
            _ => wa0.right - w - m,
        };
        for r in cards.values() {
            if r.left < nx + w && r.right > nx {
                let need = match st.corner {
                    Corner::TopLeft | Corner::TopRight => r.bottom - (wa0.top + m),
                    _ => (wa0.bottom - m) - r.top,
                };
                if need > stack {
                    stack = need;
                }
            }
        }
        let (x, y) = standalone(st, p, w, h, m, &wa0, &mut stack);
        cards.insert(p.name.clone(), rect_at(x, y, w, h));
    }

    // Glued cards follow their parent (so merged stacks stay merged when sizes or spacing change).
    let mut progress = true;
    while progress && !pending.is_empty() {
        progress = false;
        let mut next = Vec::new();
        for p in pending {
            let a = p.attach.as_ref().unwrap();
            let (w, h) = size_of(&p.name).unwrap_or((0, 0));
            match cards.get(&a.to).copied() {
                Some(pr) => {
                    let (x, y) = match a.rel {
                        Rel::Below => (pr.left, pr.bottom),
                        Rel::Above => (pr.left, pr.top - h),
                        Rel::Right => (pr.right, pr.top),
                        Rel::Left => (pr.left - w, pr.top),
                    };
                    cards.insert(p.name.clone(), rect_at(x, y, w, h));
                    progress = true;
                }
                None => next.push(p),
            }
        }
        pending = next;
    }
    for p in pending {
        // parent missing or hidden: fall back to the card's own spot
        let (w, h) = size_of(&p.name).unwrap_or((0, 0));
        let (x, y) = standalone(st, p, w, h, m, &wa0, &mut stack);
        cards.insert(p.name.clone(), rect_at(x, y, w, h));
    }

    for (name, r) in cards.iter().map(|(n, r)| (n, r)).chain(tabs.iter().map(|(n, r)| (n, r))) {
        if let Some(hwnd) = card_hwnd(name) {
            let _ = SetWindowPos(hwnd, HWND_TOPMOST, r.left, r.top, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
        }
    }
    cards
}

/// Which sides of each card touch a neighbour, from real geometry.
fn compute_flags(cards: &HashMap<String, RECT>) -> HashMap<String, Merge> {
    let mut f: HashMap<String, Merge> = cards.keys().map(|k| (k.clone(), NO_MERGE)).collect();
    for (an, a) in cards {
        for (bn, b) in cards {
            if an == bn {
                continue;
            }
            if (a.bottom - b.top).abs() <= 2 && (a.left - b.left).abs() <= 4 {
                f.get_mut(an).unwrap().1 = true; // a: bottom glued
                f.get_mut(bn).unwrap().0 = true; // b: top glued
            }
            if (a.right - b.left).abs() <= 2 && (a.top - b.top).abs() <= 4 {
                f.get_mut(an).unwrap().3 = true; // a: right glued
                f.get_mut(bn).unwrap().2 = true; // b: left glued
            }
        }
    }
    f
}

unsafe fn ensure_card(name: &str) -> HWND {
    if let Some(h) = card_hwnd(name) {
        return h;
    }
    let hinst = GetModuleHandleW(None).unwrap();
    let hwnd = CreateWindowExW(
        WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        w!("ClaudeOverlayWindow"),
        w!("Claude Overlay"),
        WS_POPUP,
        0,
        0,
        10,
        10,
        None,
        None,
        hinst,
        None,
    )
    .expect("create card window");
    CARDS.with(|c| c.borrow_mut().push((name.to_string(), hwnd.0 as isize)));
    hwnd
}

unsafe fn refresh_all() {
    state::normalize_order();
    let st = state::snapshot();
    let old = FLAGS.with(|f| f.borrow().clone());
    let mut sizes: Vec<(String, i32, i32)> = Vec::new();
    let mut spinning = false;
    for p in &st.projects {
        if !p.shown() {
            if let Some(h) = card_hwnd(&p.name) {
                let _ = ShowWindow(h, SW_HIDE);
            }
            continue;
        }
        let hwnd = ensure_card(&p.name);
        let (w, h) = match p.collapsed {
            Some(c) => render_tab(hwnd, c.edge, p.items.iter().any(|i| i.status == Status::Review)),
            None => {
                if p.items.iter().any(|i| i.status == Status::InProgress) {
                    spinning = true;
                }
                render_card(hwnd, p, old.get(&p.name).copied().unwrap_or(NO_MERGE))
            }
        };
        sizes.push((p.name.clone(), w, h));
        // click-through applies to cards, never to the arrow tab (it has to stay clickable)
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let want = if st.click_through && p.collapsed.is_none() { ex | WS_EX_TRANSPARENT.0 as isize } else { ex & !(WS_EX_TRANSPARENT.0 as isize) };
        if want != ex {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, want);
        }
    }
    let cards = position_all(&st, &sizes);
    if !DRAGGING.load(Ordering::Relaxed) {
        // Cards that now touch (or no longer touch) redraw so merged edges disappear/appear.
        let flags = compute_flags(&cards);
        for p in st.projects.iter().filter(|p| p.shown() && p.collapsed.is_none()) {
            let nf = flags.get(&p.name).copied().unwrap_or(NO_MERGE);
            if old.get(&p.name).copied().unwrap_or(NO_MERGE) != nf {
                if let Some(h) = card_hwnd(&p.name) {
                    render_card(h, p, nf);
                }
            }
        }
        FLAGS.with(|f| *f.borrow_mut() = flags);
    }
    let main = HWND(MAIN.load(Ordering::SeqCst) as *mut c_void);
    if spinning {
        SetTimer(main, TIMER_SPIN, 33, None);
    } else {
        let _ = KillTimer(main, TIMER_SPIN);
    }
}

unsafe fn tick() {
    ANGLE.store((ANGLE.load(Ordering::Relaxed) + 12) % 360, Ordering::Relaxed);
    let st = state::snapshot();
    let flags = FLAGS.with(|f| f.borrow().clone());
    for p in st.projects.iter().filter(|p| p.shown() && p.collapsed.is_none()) {
        if p.items.iter().any(|i| i.status == Status::InProgress) {
            if let Some(h) = card_hwnd(&p.name) {
                render_card(h, p, flags.get(&p.name).copied().unwrap_or(NO_MERGE));
            }
        }
    }
}

// ------------------------------------------------------------------- tray

fn taskbar_is_light() -> bool {
    use std::os::windows::process::CommandExt;
    std::process::Command::new("reg")
        .args(["query", r"HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize", "/v", "SystemUsesLightTheme"])
        .creation_flags(0x0800_0000)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("0x1"))
        .unwrap_or(false)
}

/// Claude's own tray icon (from the installed Claude app) with a bold check mark added in the middle.
/// Returns None when the Claude app is not installed, then the drawn star is used.
unsafe fn real_claude_icon(light: bool) -> Option<HICON> {
    const N: i32 = 32;
    let name = if light { "Tray-Win32.ico" } else { "Tray-Win32-Dark.ico" };
    // 1) next to the exe (copy Claude's two tray .ico files there), 2) the installed Claude app
    let beside = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join(name)));
    let installed = std::fs::read_dir(r"C:\Program Files\WindowsApps").ok().and_then(|rd| {
        rd.filter_map(|e| e.ok())
            .find(|e| e.file_name().to_string_lossy().starts_with("Claude_"))
            .map(|e| e.path().join("app").join("resources").join(name))
    });
    let file = [beside, installed].into_iter().flatten().find(|p| p.exists())?;
    let wide: Vec<u16> = file.to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
    let src = LoadImageW(None, PCWSTR(wide.as_ptr()), IMAGE_ICON, N, N, LR_LOADFROMFILE).ok()?;
    let src = HICON(src.0);
    let mut ii = ICONINFO::default();
    if GetIconInfo(src, &mut ii).is_err() {
        let _ = DestroyIcon(src);
        return None;
    }
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: N,
            biHeight: -N,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut buf = vec![0u32; (N * N) as usize];
    let dc = GetDC(None);
    let got = GetDIBits(dc, ii.hbmColor, 0, N as u32, Some(buf.as_mut_ptr() as *mut c_void), &bmi as *const _ as *mut BITMAPINFO, DIB_RGB_COLORS);
    let _ = ReleaseDC(None, dc);
    let _ = DeleteObject(ii.hbmColor);
    let _ = DeleteObject(ii.hbmMask);
    let _ = DestroyIcon(src);
    if got == 0 {
        return None;
    }
    let seg = |px_: f32, py: f32, a: (f32, f32), b: (f32, f32)| -> f32 {
        let (vx, vy) = (b.0 - a.0, b.1 - a.1);
        let t = (((px_ - a.0) * vx + (py - a.1) * vy) / (vx * vx + vy * vy)).clamp(0.0, 1.0);
        ((px_ - a.0 - t * vx).powi(2) + (py - a.1 - t * vy).powi(2)).sqrt()
    };
    // bold check: black core (white on a light taskbar) with a thin outline of the opposite colour so it stands out
    let (core, halo): (u32, u32) = if light { (255, 0) } else { (0, 255) };
    let over = |px: &mut u32, col: u32, cov: f32| {
        if cov <= 0.0 {
            return;
        }
        let (sa, sr, sg, sb) = ((*px >> 24) & 255, (*px >> 16) & 255, (*px >> 8) & 255, *px & 255);
        let a = (cov * 255.0) as u32;
        let ra = a + (255 - a) * sa / 255;
        let mix = |s: u32| ((col * a + s * (255 - a) * sa / 255) / ra.max(1)).min(255);
        *px = (ra.min(255) << 24) | (mix(sr) << 16) | (mix(sg) << 8) | mix(sb);
    };
    for y in 0..N {
        for x in 0..N {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            let d = seg(fx, fy, (7.3, 16.0), (13.5, 22.6)).min(seg(fx, fy, (13.5, 22.6), (25.2, 8.9)));
            let px = &mut buf[(y * N + x) as usize];
            over(px, halo, (4.0 - d + 0.5).clamp(0.0, 1.0));
            over(px, core, (2.95 - d + 0.5).clamp(0.0, 1.0));
        }
    }
    let mut bits: *mut c_void = null_mut();
    let color = CreateDIBSection(HDC::default(), &bmi, DIB_RGB_COLORS, &mut bits, HANDLE::default(), 0).ok()?;
    std::ptr::copy_nonoverlapping(buf.as_ptr(), bits as *mut u32, buf.len());
    let mask = CreateBitmap(N, N, 1, 1, None);
    let info = ICONINFO { fIcon: BOOL(1), xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
    let icon = CreateIconIndirect(&info).ok();
    let _ = DeleteObject(color);
    let _ = DeleteObject(mask);
    icon
}

unsafe fn make_icon() -> HICON {
    if let Some(i) = real_claude_icon(taskbar_is_light()) {
        return i;
    }
    const N: i32 = 32;
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: N,
            biHeight: -N,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut c_void = null_mut();
    let color = CreateDIBSection(HDC::default(), &bmi, DIB_RGB_COLORS, &mut bits, HANDLE::default(), 0).unwrap();
    let px = std::slice::from_raw_parts_mut(bits as *mut u32, (N * N) as usize);
    let seg = |px_: f32, py: f32, a: (f32, f32), b: (f32, f32)| -> f32 {
        let (vx, vy) = (b.0 - a.0, b.1 - a.1);
        let t = (((px_ - a.0) * vx + (py - a.1) * vy) / (vx * vx + vy * vy)).clamp(0.0, 1.0);
        ((px_ - a.0 - t * vx).powi(2) + (py - a.1 - t * vy).powi(2)).sqrt()
    };
    // Claude starburst (12 tapered rays + solid centre) in white (dark on a light taskbar), no border.
    // The tick is cut out of the middle of the star.
    const ANG: [f32; 12] = [-118.0, -81.0, -50.0, -11.0, 11.0, 43.0, 61.0, 95.0, 123.0, 148.0, 183.0, 214.0];
    const LEN: [f32; 12] = [0.96, 0.85, 0.86, 0.86, 0.86, 0.82, 0.82, 0.86, 0.84, 0.80, 0.88, 0.89];
    let light = taskbar_is_light();
    let fg: u32 = if light { 30 } else { 250 };
    for y in 0..N {
        for x in 0..N {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            let (px_, py_) = (fx - 16.0, fy - 16.0);
            let mut star = (3.6 - (px_ * px_ + py_ * py_).sqrt() + 0.5).clamp(0.0, 1.0);
            for k in 0..12 {
                let a = ANG[k].to_radians();
                let len = LEN[k] * 15.6;
                let (dx, dy) = (a.cos() * len, a.sin() * len);
                let t = ((px_ * dx + py_ * dy) / (len * len)).clamp(0.0, 1.0);
                let d = ((px_ - t * dx).powi(2) + (py_ - t * dy).powi(2)).sqrt();
                let rad = 1.9 + (1.35 - 1.9) * t;
                star = star.max((rad - d + 0.5).clamp(0.0, 1.0));
            }
            let chk = seg(fx, fy, (8.8, 16.2), (13.6, 21.2)).min(seg(fx, fy, (13.6, 21.2), (23.6, 10.4)));
            let cut = (1.55 - chk + 0.5).clamp(0.0, 1.0);
            let a = (star * (1.0 - cut) * 255.0) as u32;
            px[(y * N + x) as usize] = (a << 24) | (fg << 16) | (fg << 8) | fg;
        }
    }
    let mask = CreateBitmap(N, N, 1, 1, None);
    let info = ICONINFO { fIcon: BOOL(1), xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
    let icon = CreateIconIndirect(&info).unwrap_or_default();
    let _ = DeleteObject(color);
    let _ = DeleteObject(mask);
    icon
}

unsafe fn add_tray(hwnd: HWND) {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: make_icon(),
        ..Default::default()
    };
    for (i, c) in "Claude Task Overlay".encode_utf16().enumerate() {
        nid.szTip[i] = c;
    }
    let _ = Shell_NotifyIconW(NIM_ADD, &nid);
    let _ = DestroyIcon(nid.hIcon);
}

unsafe fn remove_tray(hwnd: HWND) {
    let nid = NOTIFYICONDATAW { cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32, hWnd: hwnd, uID: 1, ..Default::default() };
    let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
}

// ----------------------------------------------------------- tray menu (own window, terminal style)

#[derive(Clone, PartialEq)]
enum MenuAct {
    Project(String),
    Unlist(String),
    ShowAll,
    HideAll,
    Spacing(i32),
    Snap(i32),
    Carry(bool),
    ClickThrough,
    Reset,
    Restart,
    Quit,
}

#[derive(Clone)]
enum MenuKind {
    Label(String),
    Project { name: String, shown: bool, review: bool },
    X,
    Chip(String, bool),
    Check(String, bool),
    Plain(String),
    Sep,
}

struct MenuItem {
    rc: RECT,
    act: Option<MenuAct>,
    kind: MenuKind,
}

thread_local! {
    static MENU: RefCell<Vec<MenuItem>> = const { RefCell::new(Vec::new()) };
    static MENU_HOVER: Cell<Option<usize>> = const { Cell::new(None) };
    static MENU_ANCHOR: Cell<(i32, i32)> = const { Cell::new((0, 0)) };
    static MENU_TRACKED: Cell<bool> = const { Cell::new(false) };
    static MENU_ACTIVE: Cell<bool> = const { Cell::new(false) };
}
static MENU_WND: AtomicIsize = AtomicIsize::new(0);

fn menu_items(st: &State, s: f32) -> (i32, i32, Vec<MenuItem>) {
    let w = (292.0 * s) as i32;
    let rh = (22.0 * s) as i32;
    let pad = (8.0 * s) as i32;
    let mut y = pad;
    let mut v: Vec<MenuItem> = Vec::new();
    let r = |l: i32, t: i32, rr: i32, b: i32| RECT { left: l, top: t, right: rr, bottom: b };
    let label = |v: &mut Vec<MenuItem>, y: &mut i32, t: &str| {
        v.push(MenuItem { rc: r(0, *y, w, *y + rh), act: None, kind: MenuKind::Label(t.to_string()) });
        *y += rh;
    };
    let sep = |v: &mut Vec<MenuItem>, y: &mut i32| {
        v.push(MenuItem { rc: r(pad, *y + pad / 2, w - pad, *y + pad / 2 + 1), act: None, kind: MenuKind::Sep });
        *y += pad;
    };

    label(&mut v, &mut y, "projects");
    let mut any = false;
    for p in st.projects.iter().filter(|p| p.listed && p.has_content()) {
        any = true;
        let review = p.items.iter().any(|i| i.status == Status::Review);
        let shown = if p.title.is_empty() { p.name.clone() } else { p.title.clone() };
        let name: String = if shown.chars().count() > 26 { shown.chars().take(25).chain(Some('…')).collect() } else { shown };
        v.push(MenuItem { rc: r(0, y, w - rh, y + rh), act: Some(MenuAct::Project(p.name.clone())), kind: MenuKind::Project { name, shown: !p.hidden, review } });
        v.push(MenuItem { rc: r(w - rh, y, w, y + rh), act: Some(MenuAct::Unlist(p.name.clone())), kind: MenuKind::X });
        y += rh;
    }
    if !any {
        label(&mut v, &mut y, "  (none)");
    }
    sep(&mut v, &mut y);
    v.push(MenuItem { rc: r(0, y, w / 2, y + rh), act: Some(MenuAct::ShowAll), kind: MenuKind::Plain("show all".into()) });
    v.push(MenuItem { rc: r(w / 2, y, w, y + rh), act: Some(MenuAct::HideAll), kind: MenuKind::Plain("hide all".into()) });
    y += rh;
    sep(&mut v, &mut y);

    let cw = (w - 2 * pad) / 8;
    let chips = |v: &mut Vec<MenuItem>, y: &mut i32, items: Vec<(String, MenuAct, bool)>, mult: i32| {
        for (i, (t, a, sel)) in items.into_iter().enumerate() {
            let l = pad + i as i32 * cw * mult;
            v.push(MenuItem { rc: r(l, *y, l + cw * mult - (3.0 * s) as i32, *y + rh), act: Some(a), kind: MenuKind::Chip(t, sel) });
        }
        *y += rh;
    };
    label(&mut v, &mut y, "edge spacing (px)");
    chips(&mut v, &mut y, SPACINGS.iter().map(|x| (x.to_string(), MenuAct::Spacing(*x), *x == st.margin)).collect(), 1);
    label(&mut v, &mut y, "snap radius (px)");
    chips(&mut v, &mut y, SNAPS.iter().map(|x| (x.to_string(), MenuAct::Snap(*x), *x == st.snap)).collect(), 1);
    label(&mut v, &mut y, "drag also carries");
    chips(
        &mut v,
        &mut y,
        vec![("left".into(), MenuAct::Carry(false), !st.carry_right), ("right".into(), MenuAct::Carry(true), st.carry_right)],
        2,
    );
    sep(&mut v, &mut y);
    v.push(MenuItem { rc: r(0, y, w, y + rh), act: Some(MenuAct::ClickThrough), kind: MenuKind::Check("click-through".into(), st.click_through) });
    y += rh;
    v.push(MenuItem { rc: r(0, y, w, y + rh), act: Some(MenuAct::Reset), kind: MenuKind::Plain("reset positions".into()) });
    y += rh;
    v.push(MenuItem { rc: r(0, y, w, y + rh), act: Some(MenuAct::Restart), kind: MenuKind::Plain("restart".into()) });
    y += rh;
    v.push(MenuItem { rc: r(0, y, w, y + rh), act: Some(MenuAct::Quit), kind: MenuKind::Plain("quit".into()) });
    y += rh;
    (w, y + pad, v)
}

unsafe fn render_menu(hwnd: HWND) {
    let s = scale();
    let st = state::snapshot();
    let (w, h, items) = menu_items(&st, s);
    let (ax, ay) = MENU_ANCHOR.with(|a| a.get());
    let wa = wa_at(ax, ay);
    let x = (ax - w).clamp(wa.left, (wa.right - w).max(wa.left));
    let y = (ay - h).clamp(wa.top, (wa.bottom - h).max(wa.top));
    let _ = SetWindowPos(hwnd, HWND_TOPMOST, x, y, w, h, SWP_NOACTIVATE);
    let hover = MENU_HOVER.with(|c| c.get());
    with_surface(hwnd, w, h, s, &|c| {
        c.fill_rect(0.0, 0.0, w as f32, h as f32, argb(246, 12, 12, 12));
        let bpen = c.pen(argb(255, 95, 95, 95), 1.0);
        GdipDrawRectangle(c.g, bpen, 0.0, 0.0, w as f32 - 1.0, h as f32 - 1.0);
        GdipDeletePen(bpen);
        let f = c.font(11.5, false);
        let lh = c.line_height(f);
        let px = 8.0 * s;
        for (i, it) in items.iter().enumerate() {
            let hot = hover == Some(i) && it.act.is_some();
            let (l, t, rr, b) = (it.rc.left as f32, it.rc.top as f32, it.rc.right as f32, it.rc.bottom as f32);
            let ty = t + ((b - t) - lh) / 2.0;
            let row_bg = |col: u32| c.fill_rect(l, t, rr - l, b - t, col);
            match &it.kind {
                MenuKind::Label(tx) => {
                    c.text(tx, f, argb(255, 125, 125, 125), l + px, ty, rr - l, true);
                }
                MenuKind::Project { name, shown, review } => {
                    if hot {
                        row_bg(argb(255, 48, 48, 48));
                    }
                    let tx = format!("[{}] {}{}", if *shown { "x" } else { " " }, name, if *review { "  (i)" } else { "" });
                    let col = if *shown { argb(255, 240, 240, 240) } else { argb(255, 135, 135, 135) };
                    c.text(&tx, f, col, l + px, ty, rr - l - px, true);
                }
                MenuKind::X => {
                    if hot {
                        row_bg(argb(255, 80, 80, 80));
                    }
                    let pen = c.pen(if hot { argb(255, 255, 255, 255) } else { argb(255, 190, 190, 190) }, 1.3);
                    let (cx, cy, d) = ((l + rr) / 2.0, (t + b) / 2.0, 4.0 * s);
                    GdipDrawLine(c.g, pen, cx - d, cy - d, cx + d, cy + d);
                    GdipDrawLine(c.g, pen, cx - d, cy + d, cx + d, cy - d);
                    GdipDeletePen(pen);
                }
                MenuKind::Chip(tx, sel) => {
                    let fill = if *sel { argb(255, 232, 232, 232) } else if hot { argb(255, 62, 62, 62) } else { argb(255, 26, 26, 26) };
                    let border = if *sel { argb(255, 232, 232, 232) } else { argb(255, 75, 75, 75) };
                    c.fill_rounded(l, t + 2.0 * s, rr - l, b - t - 4.0 * s, 1.0 * s, fill, border);
                    let tw = c.measure(tx, f, 1000.0).Width;
                    let fg = if *sel { argb(255, 20, 20, 20) } else { argb(255, 225, 225, 225) };
                    c.text(tx, f, fg, l + ((rr - l) - tw) / 2.0, ty, rr - l, true);
                }
                MenuKind::Check(tx, on) => {
                    if hot {
                        row_bg(argb(255, 48, 48, 48));
                    }
                    c.text(&format!("[{}] {}", if *on { "x" } else { " " }, tx), f, argb(255, 235, 235, 235), l + px, ty, rr - l, true);
                }
                MenuKind::Plain(tx) => {
                    if hot {
                        row_bg(argb(255, 48, 48, 48));
                    }
                    c.text(tx, f, argb(255, 235, 235, 235), l + px, ty, rr - l, true);
                }
                MenuKind::Sep => {
                    let pen = c.pen(argb(255, 60, 60, 60), 1.0);
                    GdipDrawLine(c.g, pen, l, t, rr, t);
                    GdipDeletePen(pen);
                }
            }
        }
    });
    MENU.with(|m| *m.borrow_mut() = items);
}

unsafe fn menu_act(hwnd: HWND, a: MenuAct) {
    let mut quit = false;
    let mut restart = false;
    {
        let mut s = state::lock();
        match a {
            MenuAct::Project(n) => {
                if let Some(hidden) = s.projects.iter().find(|p| p.name == n).map(|p| p.hidden) {
                    if hidden {
                        let p = s.project_mut(&n);
                        p.hidden = false;
                        p.collapsed = None;
                    } else {
                        state::close_project(&mut s, &n, true);
                    }
                }
            }
            MenuAct::Unlist(n) => {
                // removed from the list, but kept in the background; a session using it brings it back
                state::close_project(&mut s, &n, true);
                s.project_mut(&n).listed = false;
            }
            MenuAct::ShowAll => s.projects.iter_mut().filter(|p| p.listed).for_each(|p| {
                p.hidden = false;
                p.collapsed = None;
            }),
            MenuAct::HideAll => s.projects.iter_mut().filter(|p| p.listed).for_each(|p| p.hidden = true),
            MenuAct::Spacing(v) => s.margin = v,
            MenuAct::Snap(v) => s.snap = v,
            MenuAct::Carry(b) => s.carry_right = b,
            MenuAct::ClickThrough => s.click_through = !s.click_through,
            MenuAct::Reset => {
                for p in s.projects.iter_mut() {
                    p.placement = None;
                    p.collapsed = None;
                    p.attach = None;
                }
            }
            MenuAct::Restart => restart = true,
            MenuAct::Quit => quit = true,
        }
    }
    state::save();
    if restart {
        // start a fresh copy with --replace: it takes over losslessly and asks this one to quit
        if let std::result::Result::Ok(exe) = std::env::current_exe() {
            use std::os::windows::process::CommandExt;
            let _ = std::process::Command::new(exe).arg("--replace").creation_flags(0x0800_0000 | 0x0000_0008).spawn();
        }
        let _ = DestroyWindow(hwnd);
        return;
    }
    if quit {
        let _ = DestroyWindow(hwnd);
        let _ = DestroyWindow(HWND(MAIN.load(Ordering::SeqCst) as *mut c_void));
        return;
    }
    refresh_all();
    render_menu(hwnd);
}

unsafe extern "system" fn menu_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEMOVE => {
            let pt = POINT { x: lo16(lparam.0), y: hi16(lparam.0) };
            let idx = MENU.with(|m| m.borrow().iter().position(|it| it.act.is_some() && PtInRect(&it.rc, pt).as_bool()));
            if !MENU_TRACKED.with(|t| t.replace(true)) {
                let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                let _ = TrackMouseEvent(&mut tme);
            }
            if MENU_HOVER.with(|h| h.replace(idx)) != idx {
                render_menu(hwnd);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            MENU_TRACKED.with(|t| t.set(false));
            if MENU_HOVER.with(|h| h.replace(None)).is_some() {
                render_menu(hwnd);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let pt = POINT { x: lo16(lparam.0), y: hi16(lparam.0) };
            let act = MENU.with(|m| m.borrow().iter().find(|it| it.act.is_some() && PtInRect(&it.rc, pt).as_bool()).and_then(|it| it.act.clone()));
            if let Some(a) = act {
                menu_act(hwnd, a);
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            if (wparam.0 & 0xFFFF) == 0 {
                if MENU_ACTIVE.with(|a| a.get()) {
                    let _ = DestroyWindow(hwnd); // clicked elsewhere: close
                }
            } else {
                MENU_ACTIVE.with(|a| a.set(true));
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if wparam.0 == 0x1B {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            MENU_WND.store(0, Ordering::SeqCst);
            MENU_HOVER.with(|h| h.set(None));
            MENU_TRACKED.with(|t| t.set(false));
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn show_menu(_main: HWND) {
    let old = MENU_WND.load(Ordering::SeqCst);
    if old != 0 {
        let _ = DestroyWindow(HWND(old as *mut c_void));
    }
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    MENU_ANCHOR.with(|a| a.set((pt.x, pt.y)));
    MENU_ACTIVE.with(|a| a.set(false));
    MENU_HOVER.with(|h| h.set(None));
    let hinst = GetModuleHandleW(None).unwrap();
    let std::result::Result::Ok(h) = CreateWindowExW(WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW, w!("ClaudeOverlayMenu"), w!(""), WS_POPUP, 0, 0, 10, 10, None, None, hinst, None) else { return };
    MENU_WND.store(h.0 as isize, Ordering::SeqCst);
    render_menu(h);
    let _ = ShowWindow(h, SW_SHOW);
    let _ = SetForegroundWindow(h);
}

// ----------------------------------------------------------- card events

fn lo16(l: isize) -> i32 {
    (l & 0xFFFF) as u16 as i16 as i32
}
fn hi16(l: isize) -> i32 {
    ((l >> 16) & 0xFFFF) as u16 as i16 as i32
}

unsafe fn visible_cards() -> Vec<(String, isize, RECT)> {
    let st = state::snapshot();
    let mut v = Vec::new();
    for p in st.projects.iter().filter(|p| p.shown() && p.collapsed.is_none()) {
        if let Some(h) = card_hwnd(&p.name) {
            let mut r = RECT::default();
            let _ = GetWindowRect(h, &mut r);
            v.push((p.name.clone(), h.0 as isize, r));
        }
    }
    v
}

/// Works out which cards ride along with the dragged one: everything glued below it, plus
/// cards glued sideways on the configured side (default: to the left). The rest stay behind.
unsafe fn begin_drag(hwnd: HWND) {
    let Some(name) = name_of(hwnd) else { return };
    let cards = visible_cards();
    let Some((_, _, me)) = cards.iter().find(|c| c.0 == name).cloned() else { return };
    // Fixed direction (a setting), not dependent on where the card is on screen.
    let carry_right = state::lock().carry_right;

    let mut in_group = vec![name.clone()];
    let mut members = Vec::new();
    let mut queue = vec![me];
    while let Some(cur) = queue.pop() {
        for c in cards.iter() {
            if in_group.contains(&c.0) {
                continue;
            }
            let below = (c.2.top - cur.bottom).abs() <= 2 && (c.2.left - cur.left).abs() <= 4;
            let side = (c.2.top - cur.top).abs() <= 4
                && if carry_right { (c.2.left - cur.right).abs() <= 2 } else { (cur.left - c.2.right).abs() <= 2 };
            if below || side {
                members.push((c.0.clone(), c.1, c.2.left - me.left, c.2.top - me.top, c.2.right - c.2.left, c.2.bottom - c.2.top));
                in_group.push(c.0.clone());
                queue.push(c.2);
            }
        }
    }
    // Bring the carried cards, then the dragged card itself, above every other overlay window.
    for m in &members {
        let _ = SetWindowPos(HWND(m.1 as *mut c_void), HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    }
    let _ = SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    let others = cards.iter().filter(|c| !in_group.contains(&c.0)).map(|c| c.2).collect();
    DRAG.with(|d| *d.borrow_mut() = Some(Drag { members, others }));
}

/// After a move: re-derive which cards are glued together (vertically and side by side)
/// and store the result. Each glued group hangs off its top-left card.
unsafe fn rebuild_chains(touched: &[String]) {
    let st = state::snapshot();
    let m = margin_px(st.margin);
    let cards = visible_cards();
    let n = cards.len();
    let vert = |a: &RECT, b: &RECT| (a.bottom - b.top).abs() <= 2 && (a.left - b.left).abs() <= 4; // b below a
    let horiz = |a: &RECT, b: &RECT| (a.right - b.left).abs() <= 2 && (a.top - b.top).abs() <= 4; // b right of a

    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by_key(|&i| (cards[i].2.top, cards[i].2.left));
    let mut seen = vec![false; n];
    let mut updates: Vec<(String, Option<Attach>, Placement)> = Vec::new();

    for &root in &order {
        if seen[root] {
            continue;
        }
        seen[root] = true;
        let mut comp: Vec<(usize, Option<(usize, Rel)>)> = vec![(root, None)];
        let mut qi = 0;
        while qi < comp.len() {
            let parent = comp[qi].0;
            qi += 1;
            let pr = cards[parent].2;
            for j in 0..n {
                if seen[j] {
                    continue;
                }
                let r = cards[j].2;
                let rel = if vert(&pr, &r) {
                    Some(Rel::Below)
                } else if vert(&r, &pr) {
                    Some(Rel::Above)
                } else if horiz(&pr, &r) {
                    Some(Rel::Right)
                } else if horiz(&r, &pr) {
                    Some(Rel::Left)
                } else {
                    None
                };
                if let Some(rel) = rel {
                    seen[j] = true;
                    comp.push((j, Some((parent, rel))));
                }
            }
        }
        if !comp.iter().any(|(i, _)| touched.contains(&cards[*i].0)) {
            continue;
        }
        for (i, par) in comp {
            let (name, _, r) = &cards[i];
            let (w, h) = (r.right - r.left, r.bottom - r.top);
            let wa = wa_of_rect(r);
            let (x, sx) = snap_axis(r.left, w, wa.left, wa.right, m, 1);
            let (y, sy) = snap_axis(r.top, h, wa.top, wa.bottom, m, 1);
            let pl = Placement {
                x,
                y,
                h: match sx {
                    -1 => HSnap::Left,
                    1 => HSnap::Right,
                    _ => HSnap::None,
                },
                v: match sy {
                    -1 => VSnap::Top,
                    1 => VSnap::Bottom,
                    _ => VSnap::None,
                },
            };
            let attach = par.map(|(p, rel)| Attach { to: cards[p].0.clone(), rel });
            updates.push((name.clone(), attach, pl));
        }
    }
    let mut s = state::lock();
    for (name, attach, pl) in updates {
        let p = s.project_mut(&name);
        p.placement = Some(pl);
        p.attach = attach;
        p.collapsed = None;
    }
}

unsafe fn finish_drag(hwnd: HWND) {
    let Some(name) = name_of(hwnd) else { return };
    let drag = DRAG.with(|d| d.borrow_mut().take());
    let mut group = vec![name.clone()];
    if let Some(d) = &drag {
        group.extend(d.members.iter().map(|m| m.0.clone()));
    }
    let mut rects: Vec<(String, RECT)> = Vec::new();
    for n in &group {
        if let Some(h) = card_hwnd(n) {
            let mut r = RECT::default();
            let _ = GetWindowRect(h, &mut r);
            rects.push((n.clone(), r));
        }
    }
    let Some((_, r)) = rects.first().cloned() else { return };
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    let wa = wa_of_rect(&r);
    let m = margin_px(state::snapshot().margin);

    // How far past each screen edge did the user drag it?
    let over = [
        (Edge::Left, (wa.left - r.left).max(0) as f32 / w as f32),
        (Edge::Right, (r.right - wa.right).max(0) as f32 / w as f32),
        (Edge::Top, (wa.top - r.top).max(0) as f32 / h as f32),
        (Edge::Bottom, (r.bottom - wa.bottom).max(0) as f32 / h as f32),
    ];
    let (edge, ratio) = over.iter().copied().fold((Edge::Left, 0.0f32), |a, b| if b.1 > a.1 { b } else { a });

    let collapse = ratio > 0.45;
    if collapse {
        // Keep the group exactly as it was: shift it as one block until it fits on screen again.
        let (mut l, mut t, mut rt, mut b) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
        for (_, rr) in &rects {
            l = l.min(rr.left);
            t = t.min(rr.top);
            rt = rt.max(rr.right);
            b = b.max(rr.bottom);
        }
        let dx = if rt - l > wa.right - wa.left { wa.left - l } else if l < wa.left { wa.left - l } else if rt > wa.right { wa.right - rt } else { 0 };
        let dy = if b - t > wa.bottom - wa.top { wa.top - t } else if t < wa.top { wa.top - t } else if b > wa.bottom { wa.bottom - b } else { 0 };
        for (n, rr) in &rects {
            if let Some(h) = card_hwnd(n) {
                let _ = SetWindowPos(h, HWND_TOPMOST, rr.left + dx, rr.top + dy, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE);
            }
        }
    }
    {
        // Re-derive every card that was chained (in either direction) to a dragged card, so
        // cards left behind lose any stale attachment to it instead of jumping after it.
        let st = state::snapshot();
        let mut touched = group.clone();
        let mut i = 0;
        while i < touched.len() {
            let cur = touched[i].clone();
            i += 1;
            for p in &st.projects {
                let linked = p.attach.as_ref().map_or(false, |a| a.to == cur)
                    || (p.name == cur && p.attach.is_some());
                if linked && !touched.contains(&p.name) {
                    touched.push(p.name.clone());
                }
                if p.name == cur {
                    if let Some(a) = &p.attach {
                        if !touched.contains(&a.to) {
                            touched.push(a.to.clone());
                        }
                    }
                }
            }
        }
        rebuild_chains(&touched);
    }
    if collapse {
        // One arrow for the whole group, placed where the cursor left the screen; the rest hide
        // behind it and come back, linked as they were, when it is clicked.
        let mut cur = POINT::default();
        let _ = GetCursorPos(&mut cur);
        let at = match edge {
            Edge::Left | Edge::Right => cur.y,
            _ => cur.x,
        };
        let pos = match edge {
            Edge::Left => wa.left,
            Edge::Right => wa.right,
            Edge::Top => wa.top,
            Edge::Bottom => wa.bottom,
        };
        let mut s = state::lock();
        for n in &group {
            let p = s.project_mut(n);
            if *n == name {
                p.collapsed = Some(Collapsed { edge, at, pos });
                p.collapsed_with = None;
            } else {
                p.collapsed = None;
                p.collapsed_with = Some(name.clone());
            }
        }
    }
    state::save();
}


fn hover_of(name: &str) -> Option<Hover> {
    HOVER.with(|h| h.borrow().as_ref().filter(|(n, _)| n == name).map(|(_, e)| *e))
}

/// What clickable thing (if any) is at `pt` (client pixels) on this card?
unsafe fn hit_element(hwnd: HWND, pt: POINT) -> Option<Hover> {
    let name = name_of(hwnd)?;
    let collapsed = state::lock().projects.iter().find(|p| p.name == name).map(|p| p.collapsed.is_some()).unwrap_or(false);
    if collapsed {
        return Some(Hover::Tab);
    }
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    if PtInRect(&close_rect(rc.right, scale()), pt).as_bool() {
        return Some(Hover::Close);
    }
    if let Some(i) = PILLS.with(|m| m.borrow().get(&name).and_then(|v| v.iter().position(|r| PtInRect(r, pt).as_bool()))) {
        return Some(Hover::Action(i));
    }
    ITEMS.with(|m| m.borrow().get(&name).and_then(|v| v.iter().find(|(_, r)| PtInRect(r, pt).as_bool()).map(|(i, _)| Hover::Item(*i))))
}

/// Redraw one card (hover changed).
unsafe fn rerender(hwnd: HWND) {
    let Some(name) = name_of(hwnd) else { return };
    let st = state::snapshot();
    let Some(p) = st.projects.iter().find(|p| p.name == name) else { return };
    match p.collapsed {
        Some(c) => {
            render_tab(hwnd, c.edge, p.items.iter().any(|i| i.status == Status::Review));
        }
        None => {
            let f = FLAGS.with(|f| f.borrow().get(&name).copied()).unwrap_or(NO_MERGE);
            render_card(hwnd, p, f);
        }
    }
}

unsafe fn click_card(hwnd: HWND, x: i32, y: i32) {
    let Some(name) = name_of(hwnd) else { return };
    let Some(el) = hit_element(hwnd, POINT { x, y }) else { return };
    {
        let mut s = state::lock();
        match el {
            Hover::Tab => s.project_mut(&name).collapsed = None, // arrow clicked: bring the card back
            Hover::Close => state::close_project(&mut s, &name, true), // X clicked: hide; cards glued to it close the gap
            Hover::Item(i) => {
                // done <-> orange (needs review)
                let p = s.project_mut(&name);
                let mut note = None;
                if let Some(it) = p.items.get_mut(i) {
                    let before = it.status;
                    it.status = match it.status {
                        Status::Completed => Status::Review,
                        Status::Review => Status::Completed,
                        o => o,
                    };
                    if before != it.status {
                        let what = if it.status == Status::Review { "orange (needs review)" } else { "done" };
                        note = Some(format!("The user marked \"{}\" as {what} in the overlay. This is deliberate: take it as given and do not ask about it again.", it.content));
                    }
                }
                if let Some(n) = note {
                    p.notes.push(n);
                    p.user_dirty = true;
                }
            }
            Hover::Action(i) => {
                // button clicked: Claude gets the label with its next update_plan/wrap_up result
                let p = s.project_mut(&name);
                if let Some(label) = p.actions.get(i).cloned() {
                    let keep = p.keep.get(i).copied().unwrap_or(false) || p.state_mode;
                    if p.state_mode {
                        p.selected = Some(label.clone());
                    }
                    p.answer = Some(label);
                    if !keep {
                        p.ask = None;
                        p.actions.clear();
                        p.keep.clear();
                    }
                }
            }
        }
    }
    HOVER.with(|h| *h.borrow_mut() = None);
    state::save();
    refresh_all();
}

// ----------------------------------------------------------------- window

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let is_main = hwnd.0 as isize == MAIN.load(Ordering::SeqCst);
    match msg {
        WM_REFRESH if is_main => {
            refresh_all();
            LRESULT(0)
        }
        WM_TIMER if is_main && wparam.0 == TIMER_SPIN => {
            tick();
            LRESULT(0)
        }
        WM_TRAY if is_main => {
            match (lparam.0 & 0xFFFF) as u32 {
                WM_LBUTTONUP => {
                    {
                        let mut s = state::lock();
                        let any_shown = s.projects.iter().any(|p| p.shown());
                        for p in s.projects.iter_mut().filter(|p| p.listed) {
                            if any_shown {
                                p.hidden = true;
                            } else {
                                p.hidden = false;
                                p.collapsed = None;
                            }
                        }
                    }
                    state::save();
                    refresh_all();
                }
                WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd),
                _ => {}
            }
            LRESULT(0)
        }
        WM_NCHITTEST if !is_main => {
            let mut pt = POINT { x: lo16(lparam.0), y: hi16(lparam.0) };
            let _ = ScreenToClient(hwnd, &mut pt);
            if hit_element(hwnd, pt).is_some() {
                LRESULT(HTCLIENT as isize)
            } else {
                LRESULT(HTCAPTION as isize)
            }
        }
        WM_MOUSEMOVE if !is_main => {
            if let Some((name, idx, _)) = REORDER.with(|r| r.borrow().clone()) {
                let y = hi16(lparam.0);
                let target = ITEMS.with(|m| m.borrow().get(&name).and_then(|v| v.iter().find(|(_, rc)| y >= rc.top && y < rc.bottom).map(|(i, _)| *i)));
                if let Some(t) = target {
                    if t != idx {
                        let moved = {
                            let mut s = state::lock();
                            let p = s.project_mut(&name);
                            if p.items.get(t).map(|i| i.status) == Some(Status::Pending) && idx < p.items.len() {
                                let it = p.items.remove(idx);
                                p.items.insert(t, it);
                                true
                            } else {
                                false
                            }
                        };
                        if moved {
                            REORDER.with(|r| *r.borrow_mut() = Some((name, t, true)));
                            rerender(hwnd);
                        }
                    }
                }
                return LRESULT(0);
            }
            let el = hit_element(hwnd, POINT { x: lo16(lparam.0), y: hi16(lparam.0) });
            let name = name_of(hwnd).unwrap_or_default();
            let new = el.map(|e| (name, e));
            let changed = HOVER.with(|h| {
                let ch = *h.borrow() != new;
                *h.borrow_mut() = new;
                ch
            });
            let key = hwnd.0 as isize;
            if !TRACKED.with(|t| t.borrow().contains(&key)) {
                let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                let _ = TrackMouseEvent(&mut tme);
                TRACKED.with(|t| t.borrow_mut().push(key));
            }
            if changed {
                rerender(hwnd);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP if !is_main => {
            if let Some((name, _, moved)) = REORDER.with(|r| r.borrow_mut().take()) {
                let _ = ReleaseCapture();
                if moved {
                    {
                        let mut s = state::lock();
                        let p = s.project_mut(&name);
                        let note = format!("The user reordered the not-yet-started tasks in the overlay (deliberate). Current plan:\n{}", state::plan_text(p));
                        p.notes.push(note);
                        p.user_dirty = true;
                    }
                    state::save();
                    refresh_all();
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE if !is_main => {
            let key = hwnd.0 as isize;
            TRACKED.with(|t| t.borrow_mut().retain(|k| *k != key));
            let name = name_of(hwnd).unwrap_or_default();
            if hover_of(&name).is_some() {
                HOVER.with(|h| *h.borrow_mut() = None);
                rerender(hwnd);
            }
            LRESULT(0)
        }
        WM_SETCURSOR if !is_main => {
            let name = name_of(hwnd).unwrap_or_default();
            if (lparam.0 & 0xFFFF) as u32 == HTCLIENT && hover_of(&name).is_some() {
                if let std::result::Result::Ok(c) = LoadCursorW(None, IDC_HAND) {
                    SetCursor(c);
                }
                return LRESULT(1);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_LBUTTONDOWN if !is_main => {
            {
                let pt = POINT { x: lo16(lparam.0), y: hi16(lparam.0) };
                if let Some(Hover::Item(i)) = hit_element(hwnd, pt) {
                    let name = name_of(hwnd).unwrap_or_default();
                    let pending = state::lock().projects.iter().find(|p| p.name == name).and_then(|p| p.items.get(i).map(|it| it.status == Status::Pending)).unwrap_or(false);
                    if pending {
                        REORDER.with(|r| *r.borrow_mut() = Some((name, i, false)));
                        let _ = SetCapture(hwnd);
                        return LRESULT(0);
                    }
                }
            }
            click_card(hwnd, lo16(lparam.0), hi16(lparam.0));
            LRESULT(0)
        }
        WM_ENTERSIZEMOVE if !is_main => {
            DRAGGING.store(true, Ordering::Relaxed);
            begin_drag(hwnd);
            LRESULT(0)
        }
        WM_MOVING if !is_main => {
            // live snapping: screen edges/corners (by the whole carried group) and other cards
            let r = &mut *(lparam.0 as *mut RECT);
            let (m, t) = {
                let st = state::lock();
                (margin_px(st.margin), (st.snap as f32 * scale()).round() as i32)
            };
            let drag = DRAG.with(|d| d.borrow().clone());
            let (w, h) = (r.right - r.left, r.bottom - r.top);
            let (mut gl, mut gt, mut gr, mut gb) = (r.left, r.top, r.right, r.bottom);
            if let Some(d) = &drag {
                for (_, _, dx, dy, mw, mh) in &d.members {
                    gl = gl.min(r.left + dx);
                    gt = gt.min(r.top + dy);
                    gr = gr.max(r.left + dx + mw);
                    gb = gb.max(r.top + dy + mh);
                }
            }
            let wa = wa_of_rect(r);
            // every edge of the dragged card and of the cards it carries may snap to the screen
            // edges (keeping the margin) or to any edge of any other card (abutting or aligned)
            let mut rects: Vec<(i32, i32, i32, i32)> = vec![(0, 0, w, h)];
            if let Some(d) = &drag {
                for (_, _, dx, dy, mw, mh) in &d.members {
                    rects.push((*dx, *dy, *dx + *mw, *dy + *mh));
                }
            }
            fn consider(best: &mut Option<i32>, d: i32, t: i32) {
                if d.abs() <= t && best.map_or(true, |b| d.abs() < b.abs()) {
                    *best = Some(d);
                }
            }
            let (mut bx, mut by): (Option<i32>, Option<i32>) = (None, None);
            consider(&mut bx, wa.left + m - gl, t);
            consider(&mut bx, wa.right - m - gr, t);
            consider(&mut by, wa.top + m - gt, t);
            consider(&mut by, wa.bottom - m - gb, t);
            if let (Some(d), true) = (&drag, t > 0) {
                for o in &d.others {
                    for &(x0, y0, x1, y1) in &rects {
                        let (l, tp, rr, b) = (r.left + x0, r.top + y0, r.left + x1, r.top + y1);
                        for ox in [o.left, o.right] {
                            consider(&mut bx, ox - l, t);
                            consider(&mut bx, ox - rr, t);
                        }
                        for oy in [o.top, o.bottom] {
                            consider(&mut by, oy - tp, t);
                            consider(&mut by, oy - b, t);
                        }
                    }
                }
            }
            let (ddx, ddy) = (bx.unwrap_or(0), by.unwrap_or(0));
            *r = RECT { left: r.left + ddx, top: r.top + ddy, right: r.left + ddx + w, bottom: r.top + ddy + h };
            if let Some(d) = &drag {
                for (_, hh, dx, dy, _, _) in &d.members {
                    let _ = SetWindowPos(HWND(*hh as *mut c_void), HWND::default(), r.left + dx, r.top + dy, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER);
                }
            }
            LRESULT(1)
        }
        WM_EXITSIZEMOVE if !is_main => {
            DRAGGING.store(false, Ordering::Relaxed);
            finish_drag(hwnd);
            refresh_all();
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_DESTROY if is_main => {
            remove_tray(hwnd);
            PostQuitMessage(0);
            LRESULT(0)
        }
        m if is_main && m != 0 && m == TASKBAR_CREATED.load(Ordering::Relaxed) => {
            add_tray(hwnd); // Explorer restarted
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

pub fn run() {
    unsafe {
        let _ = SetProcessDPIAware();
        let input = GdiplusStartupInput { GdiplusVersion: 1, ..Default::default() };
        let mut token = 0usize;
        GdiplusStartup(&mut token, &input, null_mut());

        let hinst = GetModuleHandleW(None).unwrap();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            lpszClassName: w!("ClaudeOverlayWindow"),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let wcm = WNDCLASSW {
            lpfnWndProc: Some(menu_proc),
            hInstance: hinst.into(),
            lpszClassName: w!("ClaudeOverlayMenu"),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wcm);
        TASKBAR_CREATED.store(RegisterWindowMessageW(w!("TaskbarCreated")), Ordering::Relaxed);

        // Hidden window that owns the tray icon and the animation timer.
        let main = CreateWindowExW(WS_EX_TOOLWINDOW, w!("ClaudeOverlayWindow"), w!("Claude Overlay"), WS_POPUP, 0, 0, 0, 0, None, None, hinst, None)
            .expect("create main window");
        MAIN.store(main.0 as isize, Ordering::SeqCst);
        add_tray(main);
        refresh_all();

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        GdiplusShutdown(token);
    }
}
