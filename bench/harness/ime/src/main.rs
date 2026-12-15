// A stand-in input method for the headless checks, with a magenta window of its own that the
// compositor puts by the caret. Stdin takes, with tabs between the parts:
//   step  COMPOSING  BEGIN  END  COMMIT  BEFORE  AFTER    one step, as an input method sends it
//   state
// Each prints what the window has told it, as a line of JSON, once the compositor has caught up.
use std::io::{BufRead, Write};
use std::os::fd::AsFd;
use wayland_client::protocol::{wl_buffer, wl_compositor, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_protocols_misc::zwp_input_method_v2::client::{zwp_input_method_manager_v2 as mgr, zwp_input_method_v2 as im, zwp_input_popup_surface_v2 as popup};

#[derive(Clone, Default)]
struct Told {
    active: bool,
    text: String,
    cursor: u32,
    anchor: u32,
    purpose: String,
    hint: String,
    cause: String,
}

#[derive(Default)]
struct S {
    seat: Option<wl_seat::WlSeat>,
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    mgr: Option<mgr::ZwpInputMethodManagerV2>,
    next: Told,
    now: Told,
    dones: u32,
    activations: u32,
    caret: (i32, i32, i32, i32),
}
impl Dispatch<wl_registry::WlRegistry, ()> for S {
    fn event(s: &mut S, r: &wl_registry::WlRegistry, e: wl_registry::Event, _: &(), _: &Connection, q: &QueueHandle<S>) {
        if let wl_registry::Event::Global { name, interface, .. } = e {
            match interface.as_str() {
                "wl_seat" => s.seat = Some(r.bind(name, 1, q, ())),
                "wl_compositor" => s.compositor = Some(r.bind(name, 4, q, ())),
                "wl_shm" => s.shm = Some(r.bind(name, 1, q, ())),
                "zwp_input_method_manager_v2" => s.mgr = Some(r.bind(name, 1, q, ())),
                _ => {}
            }
        }
    }
}
impl Dispatch<im::ZwpInputMethodV2, ()> for S {
    fn event(s: &mut S, _: &im::ZwpInputMethodV2, e: im::Event, _: &(), _: &Connection, _: &QueueHandle<S>) {
        match e {
            im::Event::Activate => {
                s.next = Told { active: true, ..Told::default() };
                s.activations += 1;
            }
            im::Event::Deactivate => s.next.active = false,
            im::Event::SurroundingText { text, cursor, anchor } => (s.next.text, s.next.cursor, s.next.anchor) = (text, cursor, anchor),
            im::Event::TextChangeCause { cause: WEnum::Value(cause) } => s.next.cause = format!("{cause:?}"),
            im::Event::ContentType { hint: WEnum::Value(hint), purpose: WEnum::Value(purpose) } => (s.next.hint, s.next.purpose) = (format!("{hint:?}"), format!("{purpose:?}")),
            im::Event::Done => {
                s.now = s.next.clone();
                s.dones += 1;
            }
            im::Event::Unavailable => panic!("another input method is running"),
            _ => {}
        }
    }
}
impl Dispatch<popup::ZwpInputPopupSurfaceV2, ()> for S {
    fn event(s: &mut S, _: &popup::ZwpInputPopupSurfaceV2, e: popup::Event, _: &(), _: &Connection, _: &QueueHandle<S>) {
        if let popup::Event::TextInputRectangle { x, y, width, height } = e {
            s.caret = (x, y, width, height);
        }
    }
}
macro_rules! noop { ($($t:ty),*) => { $(impl Dispatch<$t, ()> for S { fn event(_: &mut S, _: &$t, _: <$t as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<S>) {} })* } }
noop!(wl_seat::WlSeat, wl_compositor::WlCompositor, wl_shm::WlShm, wl_shm_pool::WlShmPool, wl_buffer::WlBuffer, wl_surface::WlSurface, mgr::ZwpInputMethodManagerV2);

fn hide(popup: &mut Option<popup::ZwpInputPopupSurfaceV2>, surface: &wl_surface::WlSurface) {
    if let Some(p) = popup.take() {
        p.destroy();
        surface.attach(None, 0, 0);
        surface.commit();
    }
}

const SIZE: (i32, i32) = (120, 30);

fn main() {
    let c = Connection::connect_to_env().expect("connect");
    let mut q = c.new_event_queue();
    let h = q.handle();
    let _r = c.display().get_registry(&h, ());
    let mut s = S::default();
    q.roundtrip(&mut s).unwrap();
    let method = s.mgr.as_ref().expect("no input method protocol").get_input_method(s.seat.as_ref().unwrap(), &h, ());
    let surface = s.compositor.as_ref().unwrap().create_surface(&h, ());
    let mut popup = None;
    let bytes = (SIZE.0 * SIZE.1 * 4) as usize;
    let mut file = std::fs::File::from(rustix::fs::memfd_create("ime", rustix::fs::MemfdFlags::CLOEXEC).unwrap());
    file.write_all(&0xffff00ffu32.to_ne_bytes().repeat(bytes / 4)).unwrap();
    let pool = s.shm.as_ref().unwrap().create_pool(file.as_fd(), bytes as i32, &h, ());
    let buffer = pool.create_buffer(0, SIZE.0, SIZE.1, SIZE.0 * 4, wl_shm::Format::Argb8888, &h, ());
    println!("ok");
    for line in std::io::stdin().lock().lines() {
        let line = line.unwrap();
        let f: Vec<&str> = line.split('\t').collect();
        q.roundtrip(&mut s).unwrap();
        if let ["step", composing, begin, end, commit, before, after] = f.as_slice() {
            let (before, after) = (before.parse().unwrap(), after.parse().unwrap());
            if (before, after) != (0, 0) {
                method.delete_surrounding_text(before, after);
            }
            if !commit.is_empty() {
                method.commit_string(commit.to_string());
            }
            if !composing.is_empty() {
                method.set_preedit_string(composing.to_string(), begin.parse().unwrap(), end.parse().unwrap());
            }
            method.commit(s.dones);
            q.roundtrip(&mut s).unwrap();
            // Its window shows only while it's composing, as real ones do. Besides, sway 1.12
            // crashes if one is still up when the program it's beside closes.
            if s.now.active && !composing.is_empty() {
                popup.get_or_insert_with(|| method.get_input_popup_surface(&surface, &h, ()));
                surface.attach(Some(&buffer), 0, 0);
                surface.damage(0, 0, SIZE.0, SIZE.1);
                surface.commit();
                q.roundtrip(&mut s).unwrap();
            } else {
                hide(&mut popup, &surface);
            }
        }
        if !s.now.active {
            hide(&mut popup, &surface);
        }
        q.roundtrip(&mut s).unwrap();
        let t = &s.now;
        println!(
            "{{\"active\":{},\"text\":{:?},\"cursor\":{},\"anchor\":{},\"purpose\":{:?},\"hint\":{:?},\"cause\":{:?},\"activations\":{},\"caret\":[{},{},{},{}]}}",
            t.active, t.text, t.cursor, t.anchor, t.purpose, t.hint, t.cause, s.activations, s.caret.0, s.caret.1, s.caret.2, s.caret.3
        );
    }
}
