//! Scrolls a made-up file list one way of several, so bench/scroll/run.py can see what each costs
//! the compositor. scrollprobe OPTION STEP COUNT: STEP is rows per step. It prints "ready" when
//! the list is up, waits for a line on stdin, scrolls every 20 ms, then prints its CPU in ms.
//!
//! - all: draws the list and marks all of it changed.
//! - marked: draws it all, and marks only the columns that have something in them.
//! - columns: draws, and marks, only the columns that have something in them.
//! - surface: the list is a taller picture on its own surface, moved with a viewport.
//! - surface-marked: the same, marking only the columns in the rows that are new.
//! - udmabuf: draws it all into memory the graphics card reads for itself.
//! - still: commits the same picture each step, changing one pixel.
use std::io::{BufRead, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};
use wayland_client::protocol::*;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{zwp_linux_buffer_params_v1 as dparams, zwp_linux_dmabuf_v1 as dmabuf};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

const ROW: i32 = 32;
const SIDE: i32 = 220;
const TOP: i32 = 90;
const BASE: u32 = 0x1a1b26;

#[derive(Default)]
struct S {
    comp: Option<wl_compositor::WlCompositor>,
    sub: Option<wl_subcompositor::WlSubcompositor>,
    shm: Option<wl_shm::WlShm>,
    base: Option<xdg_wm_base::XdgWmBase>,
    vp: Option<wp_viewporter::WpViewporter>,
    dma: Option<dmabuf::ZwpLinuxDmabufV1>,
    size: (i32, i32),
    configured: bool,
    frame: bool,
    busy: [bool; 3],
    failed: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for S {
    fn event(s: &mut S, r: &wl_registry::WlRegistry, e: wl_registry::Event, _: &(), _: &Connection, q: &QueueHandle<S>) {
        if let wl_registry::Event::Global { name, interface, version } = e {
            match interface.as_str() {
                "wl_compositor" => s.comp = Some(r.bind(name, version.min(4), q, ())),
                "wl_subcompositor" => s.sub = Some(r.bind(name, 1, q, ())),
                "wl_shm" => s.shm = Some(r.bind(name, 1, q, ())),
                "xdg_wm_base" => s.base = Some(r.bind(name, 1, q, ())),
                "wp_viewporter" => s.vp = Some(r.bind(name, 1, q, ())),
                "zwp_linux_dmabuf_v1" => s.dma = Some(r.bind(name, version.min(3), q, ())),
                _ => {}
            }
        }
    }
}
impl Dispatch<xdg_wm_base::XdgWmBase, ()> for S {
    fn event(_: &mut S, b: &xdg_wm_base::XdgWmBase, e: xdg_wm_base::Event, _: &(), _: &Connection, _: &QueueHandle<S>) {
        if let xdg_wm_base::Event::Ping { serial } = e { b.pong(serial) }
    }
}
impl Dispatch<xdg_surface::XdgSurface, ()> for S {
    fn event(s: &mut S, b: &xdg_surface::XdgSurface, e: xdg_surface::Event, _: &(), _: &Connection, _: &QueueHandle<S>) {
        if let xdg_surface::Event::Configure { serial } = e { b.ack_configure(serial); s.configured = true }
    }
}
impl Dispatch<xdg_toplevel::XdgToplevel, ()> for S {
    fn event(s: &mut S, _: &xdg_toplevel::XdgToplevel, e: xdg_toplevel::Event, _: &(), _: &Connection, _: &QueueHandle<S>) {
        if let xdg_toplevel::Event::Configure { width, height, .. } = e && width > 0 { s.size = (width, height) }
    }
}
impl Dispatch<wl_callback::WlCallback, ()> for S {
    fn event(s: &mut S, _: &wl_callback::WlCallback, _: wl_callback::Event, _: &(), _: &Connection, _: &QueueHandle<S>) { s.frame = true }
}
impl Dispatch<wl_buffer::WlBuffer, usize> for S {
    fn event(s: &mut S, _: &wl_buffer::WlBuffer, _: wl_buffer::Event, i: &usize, _: &Connection, _: &QueueHandle<S>) { s.busy[*i] = false }
}
impl Dispatch<dparams::ZwpLinuxBufferParamsV1, ()> for S {
    fn event(s: &mut S, _: &dparams::ZwpLinuxBufferParamsV1, e: dparams::Event, _: &(), _: &Connection, _: &QueueHandle<S>) {
        if let dparams::Event::Failed = e { s.failed = true }
    }
    wayland_client::event_created_child!(S, dparams::ZwpLinuxBufferParamsV1, [dparams::EVT_CREATED_OPCODE => (wl_buffer::WlBuffer, 0usize)]);
}
macro_rules! quiet { ($($t:ty),*) => { $(impl Dispatch<$t, ()> for S { fn event(_: &mut S, _: &$t, _: <$t as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<S>) {} })* } }
quiet!(wl_compositor::WlCompositor, wl_subcompositor::WlSubcompositor, wl_subsurface::WlSubsurface, wl_shm::WlShm, wl_shm_pool::WlShmPool, wl_surface::WlSurface, wl_region::WlRegion, wp_viewporter::WpViewporter, wp_viewport::WpViewport, dmabuf::ZwpLinuxDmabufV1);

struct Buf { wl: wl_buffer::WlBuffer, px: &'static mut [u32], w: i32 }

fn memory(w: i32, h: i32, seal: bool) -> (OwnedFd, &'static mut [u32], usize) {
    let size = ((w * h * 4) as usize).next_multiple_of(4096);
    unsafe {
        let fd = libc::memfd_create(c"probe".as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING);
        assert!(fd >= 0 && libc::ftruncate(fd, size as i64) == 0);
        if seal { assert!(libc::fcntl(fd, libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) == 0); }
        let p = libc::mmap(std::ptr::null_mut(), size, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0);
        assert!(p != libc::MAP_FAILED);
        (OwnedFd::from_raw_fd(fd), std::slice::from_raw_parts_mut(p as *mut u32, (w * h) as usize), size)
    }
}

fn shm_buffer(s: &S, q: &QueueHandle<S>, w: i32, h: i32, i: usize) -> Buf {
    let (fd, px, size) = memory(w, h, false);
    let pool = s.shm.as_ref().unwrap().create_pool(fd.as_fd(), size as i32, q, ());
    Buf { wl: pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Xrgb8888, q, i), px, w }
}

fn dma_buffer(s: &S, q: &QueueHandle<S>, w: i32, h: i32, i: usize) -> Buf {
    #[repr(C)]
    struct Create { memfd: u32, flags: u32, offset: u64, size: u64 }
    let (fd, px, size) = memory(w, h, true);
    let dev = std::fs::File::options().read(true).write(true).open("/dev/udmabuf").expect("udmabuf");
    let c = Create { memfd: fd.as_raw_fd() as u32, flags: 1, offset: 0, size: size as u64 };
    let d = unsafe { libc::ioctl(dev.as_raw_fd(), 0x40187542, &c) };
    assert!(d >= 0, "udmabuf: {}", std::io::Error::last_os_error());
    let d = unsafe { OwnedFd::from_raw_fd(d) };
    let p = s.dma.as_ref().expect("no linux-dmabuf").create_params(q, ());
    p.add(d.as_fd(), 0, 0, (w * 4) as u32, 0, 0);
    Buf { wl: p.create_immed(w, h, 0x34325258, dparams::Flags::empty(), q, i), px, w }
}

/// The columns: where each starts, and how wide its widest text is.
fn columns(w: i32) -> [(i32, i32); 3] { [(12, 470), (w - 360, 90), (w - 200, 170)] }

fn hash(a: u32, b: u32) -> u32 { (a.wrapping_mul(2654435761) ^ b.wrapping_mul(40503)).wrapping_mul(2246822519) >> 7 }

fn text(b: &mut Buf, x: i32, y: i32, chars: i32, seed: u32) {
    for i in 0..chars {
        let h = hash(seed, i as u32);
        for gy in 0..14 {
            let o = ((y + gy) * b.w + x + i * 10) as usize;
            for gx in 0..8 {
                if h >> ((gx + gy * 3) % 25) & 1 == 1 { b.px[o + gx as usize] = 0x010101 * (110 + (h >> 9 & 127)) }
            }
        }
    }
}

/// One row of the list, `w` wide at `x`, `y`.
fn row(b: &mut Buf, x: i32, y: i32, w: i32, n: i32, cursor: bool) { part_row(b, x, y, w, n, cursor, &[(0, w)]) }

/// One row, with its background only in `parts`.
fn part_row(b: &mut Buf, x: i32, y: i32, w: i32, n: i32, cursor: bool, parts: &[(i32, i32)]) {
    let back = if cursor { 0x364a82 } else { BASE };
    for line in y..y + ROW {
        for &(px, pw) in parts { let o = (line * b.w + x + px) as usize; b.px[o..o + pw as usize].fill(back) }
    }
    let [name, size, date] = columns(w);
    for line in y + 6..y + 26 { let o = (line * b.w + x + name.0) as usize; b.px[o..o + 20].fill(0x7aa2f7) }
    text(b, x + name.0 + 30, y + 9, 12 + (hash(n as u32, 1) % 32) as i32, n as u32);
    text(b, x + size.0, y + 9, 7, n as u32 ^ 0x5555);
    text(b, x + date.0, y + 9, 16, n as u32 ^ 0xaaaa);
}

fn wait(q: &mut EventQueue<S>, s: &mut S, until: impl Fn(&S) -> bool) {
    while !until(s) { q.blocking_dispatch(s).unwrap(); }
}

fn cpu() -> f64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut t) };
    t.tv_sec as f64 * 1e3 + t.tv_nsec as f64 / 1e6
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (option, step, count) = (a[1].as_str(), a[2].parse::<i32>().unwrap(), a[3].parse::<i32>().unwrap());
    let conn = Connection::connect_to_env().unwrap();
    let mut q = conn.new_event_queue();
    let h = q.handle();
    conn.display().get_registry(&h, ());
    let mut s = S { size: (1280, 800), ..S::default() };
    q.roundtrip(&mut s).unwrap();
    let comp = s.comp.clone().unwrap();
    let win = comp.create_surface(&h, ());
    let xs = s.base.as_ref().unwrap().get_xdg_surface(&win, &h, ());
    let top = xs.get_toplevel(&h, ());
    top.set_title("scrollprobe".into());
    win.commit();
    wait(&mut q, &mut s, |s| s.configured);
    q.roundtrip(&mut s).unwrap();
    let (w, ht) = s.size;
    let (lw, rows) = (w - SIDE, (ht - TOP) / ROW);
    let lh = rows * ROW;
    let own = option.starts_with("surface");
    let mut main: Vec<Buf> = (0..if own { 1 } else { 2 }).map(|i| if option == "udmabuf" { dma_buffer(&s, &h, w, ht, i) } else { shm_buffer(&s, &h, w, ht, i) }).collect();
    for b in &mut main {
        b.px.fill(0x16161e);
        for n in 0..rows { row(b, SIDE, TOP + n * ROW, lw, n, n == rows - 1) }
    }
    win.attach(Some(&main[0].wl), 0, 0);
    win.damage_buffer(0, 0, w, ht);
    // The list's own surface, twice as tall as what shows of it.
    let tall = rows * 2;
    let mut list = own.then(|| {
        let mut b = shm_buffer(&s, &h, lw, tall * ROW, 2);
        for n in 0..rows { row(&mut b, 0, n * ROW, lw, n, n == rows - 1) }
        let surface = comp.create_surface(&h, ());
        let sub = s.sub.as_ref().unwrap().get_subsurface(&surface, &win, &h, ());
        sub.set_position(SIDE, TOP);
        sub.set_desync();
        let view = s.vp.as_ref().expect("no viewporter").get_viewport(&surface, &h, ());
        view.set_source(0.0, 0.0, lw as f64, lh as f64);
        view.set_destination(lw, lh);
        surface.attach(Some(&b.wl), 0, 0);
        surface.damage_buffer(0, 0, lw, tall * ROW);
        surface.commit();
        (b, surface, view)
    });
    win.commit();
    if option == "udmabuf" { s.busy[0] = true }
    q.roundtrip(&mut s).unwrap();
    if s.failed { println!("failed"); return }
    println!("ready");
    std::io::stdout().flush().unwrap();
    std::io::stdin().lock().lines().next();
    let began = cpu();
    let mut due = Instant::now();
    // The first row showing, and the row in the tall picture it's at.
    let (mut first, mut at) = (0, 0);
    let mut which = 0;
    for tick in 0..count {
        due += Duration::from_millis(20);
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        first += step;
        s.frame = false;
        let columns = columns(lw);
        if let Some((b, surface, view)) = &mut list {
            wait(&mut q, &mut s, |s| !s.busy[2]);
            let drawn: std::ops::Range<i32>;
            if at + step + rows > tall || step >= rows {
                // No room below: begin again at the top, or in the half that isn't showing.
                at = if step >= rows && at == 0 { rows } else { 0 };
                drawn = 0..rows;
            } else {
                at += step;
                // The row the cursor left, and those now in view.
                drawn = rows - step - 1..rows;
            }
            for n in drawn.clone() { row(b, 0, (at + n) * ROW, lw, first + n, n == rows - 1) }
            let (y, dh) = ((at + drawn.start) * ROW, (drawn.end - drawn.start) * ROW);
            if option == "surface-marked" && dh == lh {
                for (x, cw) in columns { surface.damage_buffer(x, y, cw, dh) }
                surface.damage_buffer(0, y + dh - ROW, lw, ROW);
                // What was the cursor's row there last time.
                surface.damage_buffer(0, y, lw, ROW * 2);
            } else {
                surface.damage_buffer(0, y, lw, dh);
            }
            view.set_source(0.0, (at * ROW) as f64, lw as f64, lh as f64);
            surface.attach(Some(&b.wl), 0, 0);
            surface.frame(&h, ());
            surface.commit();
            s.busy[2] = true;
        } else {
            which = if s.busy[0] && !s.busy[1] { 1 } else if !s.busy[0] { 0 } else { wait(&mut q, &mut s, |s| !s.busy[0] || !s.busy[1]); if s.busy[0] { 1 } else { 0 } };
            let b = &mut main[which];
            if option == "still" {
                b.px[0] = tick as u32;
                win.damage_buffer(0, 0, 1, 1);
            } else {
                for n in 0..rows {
                    if option == "columns" { part_row(b, SIDE, TOP + n * ROW, lw, first + n, n == rows - 1, &columns) } else { row(b, SIDE, TOP + n * ROW, lw, first + n, n == rows - 1) }
                }
                if option != "all" && option != "udmabuf" {
                    for (x, cw) in columns { win.damage_buffer(SIDE + x, TOP, cw, lh) }
                } else {
                    win.damage_buffer(SIDE, TOP, lw, lh);
                }
            }
            win.attach(Some(&b.wl), 0, 0);
            win.frame(&h, ());
            win.commit();
            s.busy[which] = true;
        }
        wait(&mut q, &mut s, |s| s.frame);
        if s.failed { println!("failed"); return }
    }
    let _ = which;
    println!("{:.3}", (cpu() - began) / count as f64);
    std::io::stdout().flush().unwrap();
    std::io::stdin().lock().lines().next();
}
