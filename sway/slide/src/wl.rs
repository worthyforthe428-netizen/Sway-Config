//! The Wayland side: window capture, the overlay, and the animation.
use crate::gbm;
use crate::ipc::{self, Colors, Ipc, Rect, Win};
use crate::kitty::Kitty;
use crate::{read_request, Action};
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use std::collections::HashMap;
use std::error::Error;
use std::fs::File;
use std::io::Write;
use std::os::fd::AsFd;
use std::os::unix::net::UnixListener;
use std::process::Command;
use std::time::{Duration, Instant};
use wayland_client::backend::WaylandError;
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{
    wl_buffer::WlBuffer, wl_callback, wl_compositor::WlCompositor, wl_output, wl_region::WlRegion,
    wl_registry, wl_shm, wl_shm_pool::WlShmPool, wl_subcompositor::WlSubcompositor,
    wl_subsurface::WlSubsurface, wl_surface::WlSurface,
};
use wayland_client::{
    delegate_noop, event_created_child, Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
};
use wayland_protocols::ext::{
    foreign_toplevel_list::v1::client::{
        ext_foreign_toplevel_handle_v1::{self as handle, ExtForeignToplevelHandleV1 as Handle},
        ext_foreign_toplevel_list_v1::{self as list, ExtForeignToplevelListV1 as List},
    },
    image_capture_source::v1::client::{
        ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1 as Sources,
        ext_image_capture_source_v1::ExtImageCaptureSourceV1 as Source,
    },
    image_copy_capture::v1::client::{
        ext_image_copy_capture_frame_v1::{self as frame, ExtImageCopyCaptureFrameV1 as Frame},
        ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1 as Copier, Options},
        ext_image_copy_capture_session_v1::{self as session, ExtImageCopyCaptureSessionV1 as Session},
    },
};
use wayland_protocols::wp::{
    linux_dmabuf::zv1::client::{
        zwp_linux_buffer_params_v1::{Flags, ZwpLinuxBufferParamsV1 as Params},
        zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1 as Dmabuf,
    },
    single_pixel_buffer::v1::client::wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1 as Pixels,
    viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{self as shell, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self as layer, ZwlrLayerSurfaceV1},
};

type Res<T> = Result<T, Box<dyn Error>>;
/// A captured window: the buffer, and the part of it that shows the window.
type Shot = (WlBuffer, Rect);

/// How long to wait for window captures before sliding without the missing ones.
const CAPTURE_LIMIT: Duration = Duration::from_millis(200);
/// Time for a window to redraw at its new size after "take".
const RESIZE_WAIT: Duration = Duration::from_millis(60);
/// Where off-screen pieces are parked.
const PARKED: i32 = -30000;

#[derive(Default)]
struct Capture {
    size: (u32, u32),
    format: Option<wl_shm::Format>,
    /// GPU buffers: the device, and format -> modifiers.
    device: u64,
    gpu: HashMap<u32, Vec<u64>>,
    buffer: Option<WlBuffer>,
    /// Set for shm captures whose alpha must be restored.
    memory: Option<File>,
    frame: Option<Frame>,
    done: bool,
    failed: bool,
}

/// State filled in by Wayland events.
#[derive(Default)]
struct State {
    outputs: HashMap<String, wl_output::WlOutput>,
    toplevels: HashMap<String, Handle>,
    captures: HashMap<usize, Capture>,
    formats: Vec<wl_shm::Format>,
    configured: bool,
    frame_ready: bool,
    closed: bool,
}

struct Globals {
    compositor: WlCompositor,
    subcompositor: WlSubcompositor,
    shm: wl_shm::WlShm,
    viewporter: WpViewporter,
    pixels: Pixels,
    dmabuf: Dmabuf,
    shell: ZwlrLayerShellV1,
    sources: Sources,
    copier: Copier,
}

/// One rectangle on the overlay: a window, a border edge or the wallpaper.
struct Piece {
    surface: WlSurface,
    sub: WlSubsurface,
    viewport: WpViewport,
    buffer: Option<WlBuffer>, // owned, destroyed with the piece
    rect: Rect,
    /// Part of the buffer to show, or None for a solid colour.
    src: Option<Rect>,
    /// Position in the strip of workspaces; None stays still.
    slot: Option<i32>,
    over_bar: bool,
    last: Option<Rect>,
}

impl Piece {
    /// Moves the piece for the given scroll offset and crops it to the screen,
    /// so nothing spills onto a neighbouring output or over the bar.
    fn place(&mut self, offset: i32, o: &Overlay) {
        let r = self.rect;
        let x = r.x + self.slot.map_or(0, |s| s * o.full.w - offset);
        let clip = if self.over_bar { o.full } else { o.area };
        let (l, t) = (x.max(clip.x), r.y.max(clip.y));
        let (right, bottom) = ((x + r.w).min(clip.x + clip.w), (r.y + r.h).min(clip.y + clip.h));
        let vis = Rect { x: l, y: t, w: right - l, h: bottom - t };
        if vis.w <= 0 || vis.h <= 0 {
            let parked = Rect { x: PARKED, y: 0, w: 1, h: 1 };
            if self.last != Some(parked) {
                self.last = Some(parked);
                self.sub.set_position(PARKED, 0);
                self.viewport.set_destination(1, 1);
                self.viewport.set_source(-1.0, -1.0, -1.0, -1.0);
                self.surface.commit();
            }
            return;
        }
        let crop = Rect { x: l - x, y: t - r.y, w: vis.w, h: vis.h };
        self.sub.set_position(vis.x, vis.y);
        if self.last == Some(crop) {
            return; // the position is applied by the parent's commit
        }
        self.last = Some(crop);
        if let Some(src) = self.src {
            let axis = |at: i32, len: i32, total: i32, from: i32, buf: i32| {
                let k = buf as f64 / total as f64 * 256.0;
                let start = (at as f64 * k).floor();
                let len = (len as f64 * k).floor().clamp(1.0, buf as f64 * 256.0 - start);
                (from as f64 + start / 256.0, len / 256.0)
            };
            let (sx, sw) = axis(crop.x, crop.w, r.w, src.x, src.w);
            let (sy, sh) = axis(crop.y, crop.h, r.h, src.y, src.h);
            self.viewport.set_source(sx, sy, sw, sh);
        }
        self.viewport.set_destination(vis.w, vis.h);
        self.surface.commit();
    }

    fn destroy(self) {
        self.viewport.destroy();
        self.sub.destroy();
        self.surface.destroy();
        if let Some(b) = self.buffer {
            b.destroy();
        }
    }
}

struct Overlay {
    output: String,
    surface: WlSurface,
    viewport: WpViewport,
    layer: ZwlrLayerSurfaceV1,
    clear: Option<WlBuffer>,
    /// The whole output, and the part of it below/above the bar.
    full: Rect,
    area: Rect,
    /// Workspace name -> slot.
    strip: HashMap<String, i32>,
    at: i32,
    pos: f64,
    vel: f64,
    tick: Option<Instant>,
    touched: Instant,
}

pub struct Daemon {
    conn: Connection,
    queue: EventQueue<State>,
    qh: QueueHandle<State>,
    state: State,
    globals: Globals,
    ipc: Ipc,
    colors: Colors,
    kitty: Option<Kitty>,
    speed: f64,
    wallpapers: HashMap<String, (WlBuffer, (u32, u32))>,
    wallpaper: String,
    overlay: Option<Overlay>,
    pieces: Vec<Piece>,
    next_id: usize,
    gpu: Option<gbm::Device>,
    /// Window -> capture size, window size and where the window was in it.
    origins: HashMap<String, ((u32, u32), (i32, i32), (i32, i32))>,
}

pub fn daemon(listener: UnixListener, wallpaper: &str, speed: f64) -> Res<()> {
    let conn = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let mut state = State::default();
    for g in globals.contents().clone_list() {
        if g.interface == "wl_output" {
            globals.registry().bind::<wl_output::WlOutput, _, _>(g.name, 4, &qh, ());
        }
    }
    let _list: List = globals.bind(&qh, 1..=1, ())?;
    let g = Globals {
        compositor: globals.bind(&qh, 4..=4, ())?,
        subcompositor: globals.bind(&qh, 1..=1, ())?,
        shm: globals.bind(&qh, 1..=1, ())?,
        viewporter: globals.bind(&qh, 1..=1, ())?,
        pixels: globals.bind(&qh, 1..=1, ())?,
        dmabuf: globals.bind(&qh, 3..=3, ())?,
        shell: globals.bind(&qh, 1..=4, ())?,
        sources: globals.bind(&qh, 1..=1, ())?,
        copier: globals.bind(&qh, 1..=1, ())?,
    };
    queue.roundtrip(&mut state)?;
    queue.roundtrip(&mut state)?;
    let mut ipc = Ipc::connect()?;
    let colors = Colors::load(&mut ipc);
    let mut d = Daemon {
        conn,
        queue,
        qh,
        state,
        globals: g,
        ipc,
        colors,
        kitty: Kitty::load(),
        speed,
        wallpapers: HashMap::new(),
        wallpaper: wallpaper.into(),
        overlay: None,
        pieces: vec![],
        next_id: 0,
        gpu: None,
        origins: HashMap::new(),
    };
    d.load_wallpapers()?;
    listener.set_nonblocking(true)?;
    loop {
        let limit = d.overlay.is_some().then(|| Duration::from_millis(100));
        if d.wait(limit, Some(&listener))? {
            if let Ok((s, _)) = listener.accept() {
                s.set_nonblocking(false)?;
                if let Some(action) = read_request(s) {
                    d.act(action)?;
                }
            }
        }
        d.step()?;
    }
}

impl Daemon {
    /// Processes Wayland events, sleeping until there are some, the listener
    /// has a client (returns true) or the time is up.
    fn wait(&mut self, limit: Option<Duration>, listener: Option<&UnixListener>) -> Res<bool> {
        if self.queue.dispatch_pending(&mut self.state)? > 0 {
            return Ok(false);
        }
        // a full socket is no error: wait for room, then flush again next time
        let full = !retry_later(self.conn.flush())?;
        let Some(guard) = self.queue.prepare_read() else { return Ok(false) };
        let time = limit.map(|l| Timespec { tv_sec: l.as_secs() as _, tv_nsec: l.subsec_nanos() as _ });
        let (wl_ready, client) = {
            let fd = guard.connection_fd();
            let mut fds = vec![PollFd::new(&fd, if full { PollFlags::IN | PollFlags::OUT } else { PollFlags::IN })];
            if let Some(l) = listener {
                fds.push(PollFd::new(l, PollFlags::IN));
            }
            match poll(&mut fds, time.as_ref()) {
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(e) => return Err(e.into()),
            }
            (fds[0].revents().intersects(PollFlags::IN | PollFlags::ERR | PollFlags::HUP), fds.get(1).is_some_and(|f| !f.revents().is_empty()))
        };
        if wl_ready {
            retry_later(guard.read())?;
        } else {
            drop(guard);
        }
        self.queue.dispatch_pending(&mut self.state)?;
        Ok(client)
    }

    fn wait_until(&mut self, limit: Duration, done: impl Fn(&State) -> bool) -> Res<bool> {
        let end = Instant::now() + limit;
        while !done(&self.state) {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            self.wait(Some(left), None)?;
        }
        Ok(true)
    }

    fn shm_buffer(&self, size: (u32, u32), format: wl_shm::Format, data: Option<&[u8]>) -> Res<(WlBuffer, File)> {
        let mut file = File::from(rustix::fs::memfd_create("sway-slide", rustix::fs::MemfdFlags::CLOEXEC)?);
        file.set_len(size.0 as u64 * size.1 as u64 * 4)?;
        if let Some(d) = data {
            file.write_all(d)?;
        }
        Ok((self.wrap(&file, size, format), file))
    }

    fn wrap(&self, file: &File, (w, h): (u32, u32), format: wl_shm::Format) -> WlBuffer {
        let (w, h) = (w as i32, h as i32);
        let pool = self.globals.shm.create_pool(file.as_fd(), w * h * 4, &self.qh, ());
        let buf = pool.create_buffer(0, w, h, w * 4, format, &self.qh, ());
        pool.destroy();
        buf
    }

    /// Restores kitty's alpha in a finished shm capture and re-wraps the same
    /// memory in the matching format with alpha.
    fn see_through(&self, c: &mut Capture) -> Res<()> {
        use rustix::mm::{mmap, munmap, MapFlags, ProtFlags};
        use wl_shm::Format::*;
        let (Some(file), Some(kitty)) = (c.memory.take(), &self.kitty) else { return Ok(()) };
        let (format, bgr) = match c.format {
            Some(Xrgb8888 | Argb8888) => (Argb8888, true),
            Some(Xbgr8888 | Abgr8888) => (Abgr8888, false),
            _ => return Ok(()),
        };
        if !self.state.formats.contains(&format) {
            return Ok(());
        }
        let len = c.size.0 as usize * c.size.1 as usize * 4;
        // SAFETY: the file is ours and `len` long; sway is done writing to it.
        unsafe {
            let prot = ProtFlags::READ | ProtFlags::WRITE;
            let at = mmap(std::ptr::null_mut(), len, prot, MapFlags::SHARED, &file, 0)?;
            kitty.restore(std::slice::from_raw_parts_mut(at.cast(), len), bgr);
            munmap(at, len)?;
        }
        if let Some(old) = c.buffer.replace(self.wrap(&file, c.size, format)) {
            old.destroy();
        }
        Ok(())
    }

    /// The part of a capture that shows the window itself. A capture covers all
    /// of the window's surfaces, and Firefox has invisible ones reaching past its
    /// edges; scaling all that to the window's size would shrink the window.
    /// The protocol does not tell the offset, so look for the empty margins.
    fn window_part(&mut self, win: &Win, c: &Capture) -> Res<Rect> {
        use rustix::mm::{mmap, munmap, MapFlags, ProtFlags};
        let (w, h) = (win.inner.w, win.inner.h);
        if !oversized(c.size, win.inner) {
            return Ok(Rect { x: 0, y: 0, w: c.size.0 as i32, h: c.size.1 as i32 });
        }
        let spare = (c.size.0 as i32 - w, c.size.1 as i32 - h);
        let mut found = (None, None);
        if let Some(file) = &c.memory {
            let len = c.size.0 as usize * c.size.1 as usize * 4;
            // SAFETY: the file is ours and `len` long; sway is done writing to it.
            let bounds = unsafe {
                let at = mmap(std::ptr::null_mut(), len, ProtFlags::READ, MapFlags::SHARED, file, 0)?;
                let b = drawn(std::slice::from_raw_parts(at.cast(), len / 4), c.size.0 as usize);
                munmap(at, len)?;
                b
            };
            if let Some((l, t, r, b)) = bounds {
                // certain only if both edges agree; black content leaves room
                found = ((r - l == w).then_some(l), (b - t == h).then_some(t));
            }
        }
        let known = self.origins.get(&win.ident).filter(|o| o.0 == c.size && o.1 == (w, h)).map(|o| o.2);
        let x = found.0.or(known.map(|k| k.0)).unwrap_or(spare.0 / 2);
        let y = found.1.or(known.map(|k| k.1)).unwrap_or(spare.1 / 2);
        if found.0.is_some() && found.1.is_some() {
            let open = &self.state.toplevels;
            self.origins.retain(|k, _| open.contains_key(k));
            self.origins.insert(win.ident.clone(), (c.size, (w, h), (x, y)));
        }
        Ok(Rect { x, y, w, h })
    }

    /// A GPU buffer for a capture, so that nothing is copied through the CPU.
    fn gpu_buffer(&mut self, c: &Capture) -> Option<WlBuffer> {
        let (format, mods) = [gbm::ARGB8888, gbm::XRGB8888].iter().find_map(|f| c.gpu.get_key_value(f))?;
        if self.gpu.as_ref().is_none_or(|d| d.id != c.device) {
            self.gpu = gbm::Device::open(c.device);
        }
        let (planes, modifier) = self.gpu.as_ref()?.alloc(c.size, *format, mods)?;
        let params = self.globals.dmabuf.create_params(&self.qh, ());
        for (i, p) in planes.iter().enumerate() {
            params.add(p.fd.as_fd(), i as u32, p.offset, p.stride, (modifier >> 32) as u32, modifier as u32);
        }
        let buf = params.create_immed(c.size.0 as i32, c.size.1 as i32, *format, Flags::empty(), &self.qh, ());
        params.destroy();
        Some(buf)
    }

    /// Prepares the wallpaper for every active output that lacks one.
    fn load_wallpapers(&mut self) -> Res<()> {
        let outs = self.ipc.ask(ipc::OUTPUTS, "")?;
        for o in outs.as_array().into_iter().flatten().filter(|o| o["active"] == true) {
            let name = o["name"].as_str().unwrap_or("").to_string();
            let (r, scale) = (ipc::rect(&o["rect"]), o["scale"].as_f64().unwrap_or(1.0));
            let size = ((r.w as f64 * scale).round() as u32, (r.h as f64 * scale).round() as u32);
            if self.wallpapers.get(&name).is_some_and(|w| w.1 == size) {
                continue;
            }
            let out = Command::new("python3")
                .args(["-c", include_str!("wallpaper.py"), &self.wallpaper])
                .args([size.0.to_string(), size.1.to_string()])
                .output()?;
            if !out.status.success() || out.stdout.len() != (size.0 * size.1 * 4) as usize {
                return Err(format!("cannot load wallpaper: {}", String::from_utf8_lossy(&out.stderr)).into());
            }
            let (buf, _) = self.shm_buffer(size, wl_shm::Format::Xrgb8888, Some(&out.stdout))?;
            if let Some((old, _)) = self.wallpapers.insert(name, (buf, size)) {
                old.destroy();
            }
        }
        Ok(())
    }

    /// Captures all the windows at once. The result lines up with `wins`.
    fn capture(&mut self, wins: &[Win]) -> Res<Vec<Option<Shot>>> {
        let end = Instant::now() + CAPTURE_LIMIT;
        let mut ids = vec![];
        let mut objects: Vec<(Source, Session)> = vec![];
        for w in wins {
            let Some(top) = self.state.toplevels.get(&w.ident) else {
                ids.push(None);
                continue;
            };
            let id = self.next_id;
            self.next_id += 1;
            self.state.captures.insert(id, Capture::default());
            let source = self.globals.sources.create_source(top, &self.qh, ());
            let sess = self.globals.copier.create_session(&source, Options::empty(), &self.qh, id);
            objects.push((source, sess));
            ids.push(Some((id, objects.len() - 1)));
        }
        // sizes and formats first, then the frames
        self.wait_until(end - Instant::now(), |s| s.captures.values().all(|c| c.done || c.failed))?;
        for (win, id) in wins.iter().zip(&ids) {
            let Some((id, obj)) = id else { continue };
            let mut c = self.state.captures.remove(id).unwrap_or_default();
            let size = c.size;
            let mut buf = None;
            if c.done && !c.failed && size.0 > 0 && size.1 > 0 {
                let kitty = self.kitty.is_some() && Kitty::owns(win.pid);
                // the CPU has to look at these
                let read = kitty || oversized(size, win.inner);
                if !read || c.format.is_none() {
                    buf = self.gpu_buffer(&c);
                }
                if let (None, Some(format)) = (&buf, c.format) {
                    let (b, file) = self.shm_buffer(size, format, None)?;
                    buf = Some(b);
                    c.memory = read.then_some(file);
                }
            }
            let Some(buf) = buf else {
                c.failed = true;
                self.state.captures.insert(*id, c);
                continue;
            };
            let frame = objects[*obj].1.create_frame(&self.qh, *id);
            frame.attach_buffer(&buf);
            frame.damage_buffer(0, 0, size.0 as i32, size.1 as i32);
            frame.capture();
            c.done = false;
            c.buffer = Some(buf);
            c.frame = Some(frame);
            self.state.captures.insert(*id, c);
        }
        let left = end.saturating_duration_since(Instant::now());
        self.wait_until(left, |s| s.captures.values().all(|c| c.done || c.failed))?;
        let mut out = vec![];
        for (win, id) in wins.iter().zip(ids) {
            let mut c = id.and_then(|(id, _)| self.state.captures.remove(&id)).unwrap_or_default();
            if let Some(f) = c.frame.take() {
                f.destroy();
            }
            let good = c.done && !c.failed;
            let mut part = win.inner;
            if good {
                part = self.window_part(win, &c)?;
                if Kitty::owns(win.pid) {
                    self.see_through(&mut c)?;
                }
            }
            out.push(match c.buffer.take() {
                Some(b) if good => Some((b, part)),
                Some(b) => {
                    b.destroy();
                    None
                }
                None => None,
            });
        }
        for (source, sess) in objects {
            sess.destroy();
            source.destroy();
        }
        Ok(out)
    }

    fn act(&mut self, action: Action) -> Res<()> {
        let tree = self.ipc.ask(ipc::TREE, "")?;
        if !self.slide(action, &tree)? {
            self.finish();
            self.ipc.run(&action.command())?;
        }
        Ok(())
    }

    /// Switches with an animation. False if there is nothing to animate or it
    /// is not possible; the caller then runs the plain command.
    fn slide(&mut self, action: Action, tree: &serde_json::Value) -> Res<bool> {
        let Some(scr) = ipc::focused_screen(tree) else { return Ok(false) };
        let (cur, count) = (&scr.workspaces[scr.current], scr.workspaces.len());
        let (name, dir) = match action {
            Action::Next => (scr.workspaces[(scr.current + 1) % count].name.to_string(), 1),
            Action::Prev => (scr.workspaces[(scr.current + count - 1) % count].name.to_string(), -1),
            Action::Go(n) | Action::Take(n) => {
                if ipc::elsewhere(tree, scr.output, n) {
                    return Ok(false);
                }
                let known = scr.workspaces.iter().find(|w| w.num == n);
                (known.map_or(n.to_string(), |w| w.name.into()), if n > cur.num { 1 } else { -1 })
            }
        };
        if name == cur.name {
            return Ok(false);
        }
        let out_name = scr.output["name"].as_str().unwrap_or("").to_string();
        let full = ipc::rect(&scr.output["rect"]);

        // The overlay must show exactly the current workspace, at rest or moving.
        let valid = self.overlay.as_ref().is_some_and(|o| {
            o.output == out_name && o.full.w == full.w && o.full.h == full.h && o.strip.get(cur.name) == Some(&o.at)
        });
        if !valid {
            self.finish();
        }
        let taken = matches!(action, Action::Take(_)).then(|| ipc::focused_leaf(cur.node));

        if self.overlay.is_none() {
            let mut wins = ipc::windows(cur.node, full, &self.colors);
            wins.retain(|w| Some(w.id) != taken);
            let split = wins.len();
            // Capture the target too, in the same go, unless "take" will change it.
            let target = scr.workspaces.iter().find(|w| w.name == name);
            if let (Some(t), None) = (target, taken) {
                wins.extend(ipc::windows(t.node, full, &self.colors));
            }
            let mut shots = self.capture(&wins)?;
            if !self.open(&out_name, full, ipc::rect(&cur.node["rect"]), cur.name)? {
                return Ok(false);
            }
            let (new_wins, new_shots) = (wins.split_off(split), shots.split_off(split));
            self.add(wins, shots, 0);
            if taken.is_none() {
                self.strip_add(&name, dir, new_wins, new_shots);
            }
            self.commit();
            // sway has the overlay once this returns, so the switch stays hidden
            self.queue.roundtrip(&mut self.state)?;
        }
        if let Action::Take(n) = action {
            self.ipc.run(&format!("move container to workspace number {n}"))?;
            let end = Instant::now() + RESIZE_WAIT;
            while Instant::now() < end {
                self.wait(Some(end - Instant::now()), None)?;
                self.step()?;
            }
            // the target may be on the strip already, with its old layout
            let old = self.overlay.as_mut().and_then(|o| o.strip.remove(&name));
            if let Some(slot) = old {
                let (gone, kept) = self.pieces.drain(..).partition(|p: &Piece| p.slot == Some(slot));
                self.pieces = kept;
                let gone: Vec<Piece> = gone;
                gone.into_iter().for_each(Piece::destroy);
            }
        }
        if self.overlay.as_ref().is_some_and(|o| !o.strip.contains_key(&name)) {
            let fresh = self.ipc.ask(ipc::TREE, "")?;
            let wins = ipc::focused_screen(&fresh)
                .and_then(|s| s.workspaces.iter().find(|w| w.name == name).map(|w| ipc::windows(w.node, full, &self.colors)))
                .unwrap_or_default();
            let shots = self.capture(&wins)?;
            self.strip_add(&name, dir, wins, shots);
            self.commit();
            self.queue.roundtrip(&mut self.state)?;
        }
        self.ipc.run(&match action {
            Action::Take(n) => format!("workspace number {n}"),
            a => a.command(),
        })?;
        if let Some(o) = &mut self.overlay {
            o.at = o.strip[&name];
            o.touched = Instant::now();
        }
        Ok(true)
    }

    /// Maps the overlay with the wallpaper, leaving the bar uncovered.
    fn open(&mut self, name: &str, full: Rect, ws: Rect, current: &str) -> Res<bool> {
        self.load_wallpapers()?;
        let (Some(output), Some((paper, size))) =
            (self.state.outputs.get(name).cloned(), self.wallpapers.get(name).cloned())
        else {
            return Ok(false);
        };
        let (g, qh) = (&self.globals, &self.qh);
        let surface = g.compositor.create_surface(qh, ());
        let viewport = g.viewporter.get_viewport(&surface, qh, ());
        let layer = g.shell.get_layer_surface(
            &surface, Some(&output), shell::Layer::Overlay, "sway-slide".into(), qh, (),
        );
        layer.set_anchor(layer::Anchor::all());
        layer.set_exclusive_zone(-1);
        let region = g.compositor.create_region(qh, ());
        surface.set_input_region(Some(&region)); // empty: clicks fall through
        region.destroy();
        surface.commit();
        self.state.configured = false;
        self.state.closed = false;
        let area = Rect { x: ws.x - full.x, y: ws.y - full.y, ..ws };
        self.overlay = Some(Overlay {
            output: name.into(),
            surface,
            viewport,
            layer,
            clear: None,
            full: Rect { x: 0, y: 0, ..full },
            area: grow(area, full),
            strip: HashMap::from([(current.to_string(), 0)]),
            at: 0,
            pos: 0.0,
            vel: 0.0,
            tick: None,
            touched: Instant::now(),
        });
        if !self.wait_until(Duration::from_millis(200), |s| s.configured)? {
            self.finish();
            return Ok(false);
        }
        let clear = self.globals.pixels.create_u32_rgba_buffer(0, 0, 0, 0, &self.qh, ());
        let o = self.overlay.as_ref().unwrap();
        o.surface.attach(Some(&clear), 0, 0);
        o.viewport.set_destination(full.w, full.h);
        self.overlay.as_mut().unwrap().clear = Some(clear);
        self.piece(paper, Some(Rect { x: 0, y: 0, w: size.0 as i32, h: size.1 as i32 }), Rect { x: 0, y: 0, ..full }, None, false, false);
        Ok(true)
    }

    fn piece(&mut self, buf: WlBuffer, src: Option<Rect>, rect: Rect, slot: Option<i32>, over_bar: bool, own: bool) {
        let Some(o) = &self.overlay else { return };
        let (g, qh) = (&self.globals, &self.qh);
        let surface = g.compositor.create_surface(qh, ());
        let sub = g.subcompositor.get_subsurface(&surface, &o.surface, qh, ());
        let viewport = g.viewporter.get_viewport(&surface, qh, ());
        let region = g.compositor.create_region(qh, ());
        surface.set_input_region(Some(&region));
        region.destroy();
        surface.attach(Some(&buf), 0, 0);
        surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
        // keep pinned windows above workspaces that join the strip later
        if slot.is_some() {
            if let Some(p) = self.pieces.iter().skip(1).find(|p| p.slot.is_none()) {
                sub.place_below(&p.surface);
            }
        }
        let mut p = Piece { surface, sub, viewport, buffer: own.then_some(buf), rect, src, slot, over_bar, last: None };
        p.place(o.pos.round() as i32, o);
        self.pieces.push(p);
    }

    fn solid(&mut self, rgb: u32, rect: Rect, slot: Option<i32>) {
        if rect.w <= 0 || rect.h <= 0 {
            return;
        }
        let c = |shift: u32| (rgb >> shift & 0xff) * 0x01010101;
        let buf = self.globals.pixels.create_u32_rgba_buffer(c(16), c(8), c(0), u32::MAX, &self.qh, ());
        self.piece(buf, None, rect, slot, false, true);
    }

    fn add(&mut self, wins: Vec<Win>, shots: Vec<Option<Shot>>, slot: i32) {
        for (w, shot) in wins.into_iter().zip(shots) {
            let slot = (!w.sticky).then_some(slot);
            if !w.fullscreen {
                let (o, i) = (w.outer, w.inner);
                let (right, bottom) = (i.x + i.w, i.y + i.h);
                self.solid(w.color, Rect { h: i.y - o.y, ..o }, slot);
                self.solid(w.color, Rect { y: bottom, h: o.y + o.h - bottom, ..o }, slot);
                self.solid(w.color, Rect { y: i.y, h: i.h, w: i.x - o.x, ..o }, slot);
                self.solid(w.color, Rect { x: right, y: i.y, w: o.x + o.w - right, h: i.h }, slot);
                if let Some(t) = w.title {
                    self.solid(w.color, t, slot);
                }
            }
            if let Some((buf, part)) = shot {
                if w.inner.w > 0 && w.inner.h > 0 {
                    self.piece(buf, Some(part), w.inner, slot, w.fullscreen, true);
                } else {
                    buf.destroy();
                }
            }
        }
    }

    /// Puts a workspace on the strip next to the current one, or past the end
    /// if that place is taken by one that is still sliding by.
    fn strip_add(&mut self, name: &str, dir: i32, wins: Vec<Win>, shots: Vec<Option<Shot>>) {
        let Some(o) = &mut self.overlay else { return };
        let mut slot = o.at + dir;
        while o.strip.values().any(|s| *s == slot) {
            slot += dir;
        }
        o.strip.insert(name.into(), slot);
        self.add(wins, shots, slot);
    }

    fn commit(&mut self) {
        if let Some(o) = &self.overlay {
            self.state.frame_ready = false;
            o.surface.frame(&self.qh, ());
            o.surface.commit();
        }
    }

    /// Advances the animation by one frame, if sway is ready for it.
    fn step(&mut self) -> Res<()> {
        let Some(o) = &mut self.overlay else { return Ok(()) };
        // a screen that is off sends no frames; do not keep the overlay forever
        if self.state.closed || o.touched.elapsed() > Duration::from_secs(2) {
            self.finish();
            return Ok(());
        }
        if !self.state.frame_ready {
            return Ok(());
        }
        let now = Instant::now();
        let dt = o.tick.map_or(0.0, |t| (now - t).as_secs_f64()).min(0.033);
        o.tick = Some(now);
        // Critically damped spring: no overshoot, and a new target picked
        // mid-flight keeps the current speed.
        let (target, k) = ((o.at * o.full.w) as f64, self.speed);
        let x = o.pos - target;
        let j = o.vel + k * x;
        let decay = (-k * dt).exp();
        o.pos = target + (x + j * dt) * decay;
        o.vel = (o.vel - k * j * dt) * decay;
        if (o.pos - target).abs() < 0.5 && o.vel.abs() < 60.0 {
            // the overlay now matches the real workspace below it
            if dt > 0.0 {
                self.finish();
                return Ok(());
            }
        }
        let offset = o.pos.round() as i32;
        let o = self.overlay.as_ref().unwrap();
        for p in self.pieces.iter_mut().filter(|p| p.slot.is_some()) {
            p.place(offset, o);
        }
        self.commit();
        Ok(())
    }

    fn finish(&mut self) {
        // unmap everything in one go by dropping the parent first
        if let Some(o) = self.overlay.take() {
            o.viewport.destroy();
            o.layer.destroy();
            o.surface.destroy();
            if let Some(b) = o.clear {
                b.destroy();
            }
        }
        self.pieces.drain(..).for_each(Piece::destroy);
        self.state.frame_ready = false;
        let _ = self.conn.flush();
    }
}

/// Does the capture hold more than the window?
fn oversized(size: (u32, u32), win: Rect) -> bool {
    let (w, h) = (size.0 as i32, size.1 as i32);
    w >= win.w && h >= win.h && (w, h) != (win.w, win.h)
}

/// Bounds (left, top, right, bottom) of everything that is not black; empty
/// parts of a capture are black.
fn drawn(px: &[u32], width: usize) -> Option<(i32, i32, i32, i32)> {
    let lit = |p: &u32| u32::from_ne_bytes([255, 255, 255, 0]) & p != 0;
    let mut b: Option<(i32, i32, i32, i32)> = None;
    for (y, row) in px.chunks_exact(width).enumerate() {
        let Some(l) = row.iter().position(lit) else { continue };
        let (l, r, y) = (l as i32, row.iter().rposition(lit).unwrap_or(l) as i32 + 1, y as i32);
        b = Some(b.map_or((l, y, r, y + 1), |b| (b.0.min(l), b.1, b.2.max(r), y + 1)));
    }
    b
}

/// Turns "would block" into Ok(false).
fn retry_later<T>(r: Result<T, WaylandError>) -> Result<bool, WaylandError> {
    match r {
        Ok(_) => Ok(true),
        Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(false),
        Err(e) => Err(e),
    }
}

/// sway reports the workspace without its outer gaps. A side with only a small
/// gap has no bar, so extend the area to the edge there.
fn grow(a: Rect, full: Rect) -> Rect {
    const BAR: i32 = 16;
    let (mut l, mut t, mut r, mut b) = (a.x, a.y, a.x + a.w, a.y + a.h);
    if l < BAR { l = 0 }
    if t < BAR { t = 0 }
    if full.w - r < BAR { r = full.w }
    if full.h - b < BAR { b = full.h }
    Rect { x: l, y: t, w: r - l, h: b - t }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(_: &mut Self, reg: &wl_registry::WlRegistry, e: wl_registry::Event, _: &GlobalListContents, _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, .. } = e {
            if interface == "wl_output" {
                reg.bind::<wl_output::WlOutput, _, _>(name, 4, qh, ());
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(s: &mut Self, o: &wl_output::WlOutput, e: wl_output::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_output::Event::Name { name } = e {
            s.outputs.insert(name, o.clone());
        }
    }
}

impl Dispatch<wl_shm::WlShm, ()> for State {
    fn event(s: &mut Self, _: &wl_shm::WlShm, e: wl_shm::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_shm::Event::Format { format: WEnum::Value(f) } = e {
            s.formats.push(f);
        }
    }
}

impl Dispatch<List, ()> for State {
    fn event(_: &mut Self, _: &List, _: list::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
    event_created_child!(State, List, [list::EVT_TOPLEVEL_OPCODE => (Handle, ())]);
}

impl Dispatch<Handle, ()> for State {
    fn event(s: &mut Self, h: &Handle, e: handle::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            handle::Event::Identifier { identifier } => {
                s.toplevels.insert(identifier, h.clone());
            }
            handle::Event::Closed => {
                s.toplevels.retain(|_, v| v.id() != h.id());
                h.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<Session, usize> for State {
    fn event(s: &mut Self, _: &Session, e: session::Event, id: &usize, _: &Connection, _: &QueueHandle<Self>) {
        let Some(c) = s.captures.get_mut(id) else { return };
        match e {
            // once the buffer exists, a changed size shows up as a failed frame
            _ if c.buffer.is_some() && !matches!(e, session::Event::Stopped) => {}
            session::Event::BufferSize { width, height } => c.size = (width, height),
            session::Event::ShmFormat { format: WEnum::Value(f) } => {
                use wl_shm::Format::*; // the 4-byte ones; alpha preferred
                if matches!(f, Argb8888 | Abgr8888) || (matches!(f, Xrgb8888 | Xbgr8888) && c.format.is_none()) {
                    c.format = Some(f);
                }
            }
            session::Event::DmabufDevice { device } => {
                c.device = device.try_into().map_or(0, u64::from_ne_bytes);
            }
            session::Event::DmabufFormat { format, modifiers } => {
                let mods = modifiers.chunks_exact(8).map(|m| u64::from_ne_bytes(m.try_into().unwrap()));
                c.gpu.insert(format, mods.collect());
            }
            session::Event::Done => c.done = true,
            session::Event::Stopped => c.failed = true,
            _ => {}
        }
    }
}

impl Dispatch<Frame, usize> for State {
    fn event(s: &mut Self, _: &Frame, e: frame::Event, id: &usize, _: &Connection, _: &QueueHandle<Self>) {
        let Some(c) = s.captures.get_mut(id) else { return };
        match e {
            frame::Event::Ready => c.done = true,
            frame::Event::Failed { .. } => c.failed = true,
            _ => {}
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for State {
    fn event(s: &mut Self, l: &ZwlrLayerSurfaceV1, e: layer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            layer::Event::Configure { serial, .. } => {
                l.ack_configure(serial);
                s.configured = true;
            }
            layer::Event::Closed => s.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(s: &mut Self, _: &wl_callback::WlCallback, _: wl_callback::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        s.frame_ready = true;
    }
}

delegate_noop!(State: WlCompositor);
delegate_noop!(State: WlSubcompositor);
delegate_noop!(State: WlSubsurface);
delegate_noop!(State: WlRegion);
delegate_noop!(State: WlShmPool);
delegate_noop!(State: WpViewporter);
delegate_noop!(State: WpViewport);
delegate_noop!(State: Pixels);
delegate_noop!(State: ignore Dmabuf);
delegate_noop!(State: ignore Params);
delegate_noop!(State: ZwlrLayerShellV1);
delegate_noop!(State: Sources);
delegate_noop!(State: Source);
delegate_noop!(State: Copier);
delegate_noop!(State: ignore WlBuffer);
delegate_noop!(State: ignore WlSurface);
