//! Live layer-shell backend (feature `live`).
//!
//! Original implementation against the public protocols: `wl_compositor` /
//! `wl_shm` for SHM presentation, `zwlr_layer_shell_v1` (wlr) for background
//! surfaces, `zxdg_output_v1` (xdg-output) for connector names, `wl_output`
//! for sizes. One `Layer::Background` surface per output, ARGB8888 buffers
//! from an unlinked temp file.
//!
//! Frame pacing is the caller's job (wall-clock deadlines); this module only
//! guarantees it never overwrites a buffer the compositor is still sampling:
//! each `wl_buffer.release` marks its slot reusable, and `draw` picks a free
//! slot, waiting at most one frame period before reusing the oldest.

use std::os::unix::io::AsFd;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use wayland_client::{
    protocol::{wl_buffer, wl_compositor, wl_output, wl_registry, wl_shm, wl_shm_pool, wl_surface},
    Connection, Dispatch, QueueHandle,
};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::SurfaceBackend;

struct Output {
    /// Stable identity across registry churn (used by buffer-release tags, which
    /// must not follow a Vec index after an output is removed).
    id: u64,
    /// Registry name, so `global_remove` can find this output.
    global_name: u32,
    wl: wl_output::WlOutput,
    xdg: Option<zxdg_output_v1::ZxdgOutputV1>,
    name: Option<String>,
    width: u32,
    height: u32,
    surface: Option<wl_surface::WlSurface>,
    layer: Option<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1>,
    configured: bool,
    /// Persistent double-buffered SHM backing store. Creating a pool and buffer
    /// per animation frame is both slow (~2.5 s for a 21-frame slide) and
    /// incorrect: a buffer destroyed right after commit may be dropped by the
    /// compositor, so its frame callback never arrives.
    shm: Option<ShmSlots>,
    closed: bool,
}

/// Frame slots inside one shared-memory pool, reused across every animation.
const SLOTS: usize = 3;

/// How long `draw` waits for the compositor to release a slot before it
/// reuses the oldest one anyway. Short on purpose: the caller paces frames, and
/// blocking here stretches the animation past its configured duration.
const SLOT_WAIT: Duration = Duration::from_millis(3);

struct ShmSlots {
    file: std::fs::File,
    pool: wl_shm_pool::WlShmPool,
    buffers: [wl_buffer::WlBuffer; SLOTS],
    /// Slot is sampling-capable again (compositor sent `release`).
    released: [bool; SLOTS],
    next: usize,
    width: u32,
    height: u32,
    /// Bumped on every pool rebuild so late releases cannot free a new slot.
    generation: u64,
}

/// `wl_buffer` user data: which output/slot a release belongs to.
#[derive(Clone, Copy, Debug)]
struct SlotTag {
    /// [`Output::id`], not a Vec index: removing a global must not redirect a
    /// late release to whichever output now occupies that index.
    output_id: u64,
    slot: usize,
    generation: u64,
}

impl ShmSlots {
    fn stride(&self) -> usize {
        self.width as usize * 4
    }

    fn frame_bytes(&self) -> usize {
        self.stride() * self.height as usize
    }
}

struct State {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    xdg_mgr: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    outputs: Vec<Output>,
    next_output_id: u64,
}

pub struct WaylandBackend {
    inner: Mutex<Live>,
}

struct Live {
    conn: Connection,
    queue: wayland_client::EventQueue<State>,
    qh: QueueHandle<State>,
    state: State,
    ready: bool,
}

impl WaylandBackend {
    pub fn connect() -> Result<Self, String> {
        let conn = Connection::connect_to_env().map_err(|e| e.to_string())?;
        let mut queue: wayland_client::EventQueue<State> = conn.new_event_queue();
        let qh = queue.handle();
        let mut state = State {
            compositor: None,
            shm: None,
            layer_shell: None,
            xdg_mgr: None,
            outputs: Vec::new(),
            next_output_id: 1,
        };
        let display = conn.display();
        display.get_registry(&qh, ());
        queue
            .roundtrip(&mut state)
            .map_err(|e| format!("registry roundtrip: {e}"))?;
        queue
            .roundtrip(&mut state)
            .map_err(|e| format!("registry roundtrip: {e}"))?;
        if state.compositor.is_none() {
            return Err("compositor lacks wl_compositor".into());
        }
        if state.shm.is_none() {
            return Err("compositor lacks wl_shm".into());
        }
        if state.layer_shell.is_none() {
            return Err("compositor lacks zwlr_layer_shell_v1".into());
        }
        // Attach xdg-output objects so connector names arrive.
        if let Some(mgr) = state.xdg_mgr.clone() {
            for out in &mut state.outputs {
                out.xdg = Some(mgr.get_xdg_output(&out.wl, &qh, ()));
            }
            queue
                .roundtrip(&mut state)
                .map_err(|e| format!("xdg-output roundtrip: {e}"))?;
        }
        Ok(Self {
            inner: Mutex::new(Live {
                conn,
                queue,
                qh,
                state,
                ready: true,
            }),
        })
    }
}

impl SurfaceBackend for WaylandBackend {
    fn name(&self) -> &'static str {
        "wayland"
    }

    fn available(&self) -> bool {
        crate::locks::lock(&self.inner).ready
    }

    fn show(&self, monitor: &str, frame: &[u8], width: u32, height: u32) {
        let mut live = crate::locks::lock(&self.inner);
        // Read whatever the compositor queued. Registry events (a monitor was
        // plugged in or removed) only arrive over the socket; without this pump
        // a newly added output stayed invisible until some unrelated frame
        // release happened to be read, and a removed one stayed in the list.
        live.pump();
        let find = |state: &State| {
            state
                .outputs
                .iter()
                .position(|o| o.name.as_deref() == Some(monitor))
        };
        let idx = match find(&live.state) {
            Some(i) => i,
            None => {
                // The name may arrive in a second registry batch (xdg-output).
                live.pump();
                match find(&live.state) {
                    Some(i) => i,
                    None => {
                        eprintln!("wallflux: no live output named '{monitor}'");
                        return;
                    }
                }
            }
        };
        if let Err(e) = live.ensure_surface(idx) {
            eprintln!("wallflux: cannot create surface on '{monitor}': {e}");
            return;
        }
        if let Err(e) = live.draw(idx, frame, width, height) {
            eprintln!("wallflux: cannot paint '{monitor}': {e}");
        }
    }
}

impl Live {
    fn flush(&mut self) -> Result<(), String> {
        // Pushing pending requests to the compositor without waiting.
        match self.conn.flush() {
            Ok(()) => Ok(()),
            Err(e) => {
                // The connection is gone (compositor restart, lost socket).
                // Report it: `status` must stop claiming the wallpaper engine is
                // ready. There is no reconnect; a restart re-creates the backend.
                self.ready = false;
                Err(format!("flush: {e}"))
            }
        }
    }

    /// Collect whatever the compositor already sent (buffer releases) without
    /// blocking. Used to find a free slot between animation frames.
    fn pump(&mut self) {
        // `dispatch_pending` only drains events that were already read from the
        // socket into the queue; buffer `release` events arrive over the socket,
        // so without this read every slot stayed "busy" forever and each frame
        // paid the full [`SLOT_WAIT`] timeout before reusing a buffer the
        // compositor might still be sampling. `ReadEventsGuard::read` returns
        // `WouldBlock` when nothing is pending, so this stays non-blocking.
        if let Some(guard) = self.conn.prepare_read() {
            if let Err(e) = guard.read() {
                if !matches!(&e, wayland_client::backend::WaylandError::Io(io)
                    if io.kind() == std::io::ErrorKind::WouldBlock)
                {
                    self.ready = false;
                }
            }
        }
        if self.queue.dispatch_pending(&mut self.state).is_err() {
            self.ready = false;
        }
        if self.conn.flush().is_err() {
            self.ready = false;
        }
    }

    fn ensure_surface(&mut self, idx: usize) -> Result<(), String> {
        if self.state.outputs[idx].surface.is_some() {
            return Ok(());
        }
        self.state.outputs[idx].closed = false;
        let compositor = self.state.compositor.clone().ok_or("no wl_compositor")?;
        let shell = self.state.layer_shell.clone().ok_or("no layer shell")?;
        let wl = self.state.outputs[idx].wl.clone();
        let surface = compositor.create_surface(&self.qh, ());
        let layer = shell.get_layer_surface(
            &surface,
            Some(&wl),
            zwlr_layer_shell_v1::Layer::Background,
            "wallflux".to_string(),
            &self.qh,
            (),
        );
        layer.set_anchor(zwlr_layer_surface_v1::Anchor::all());
        layer.set_exclusive_zone(-1);
        layer.set_size(0, 0);
        surface.commit();
        self.state.outputs[idx].surface = Some(surface);
        self.state.outputs[idx].layer = Some(layer);
        // Wait for the first configure (bounded: a broken compositor must not
        // hang the daemon thread forever).
        let deadline = Instant::now() + Duration::from_secs(3);
        while !self.state.outputs[idx].configured {
            if Instant::now() > deadline {
                return Err("timed out waiting for layer-surface configure".into());
            }
            self.queue
                .blocking_dispatch(&mut self.state)
                .map_err(|e| format!("dispatch: {e}"))?;
        }
        Ok(())
    }

    fn draw(&mut self, idx: usize, frame: &[u8], width: u32, height: u32) -> Result<(), String> {
        let expect = (width as usize) * (height as usize) * 4;
        if frame.len() != expect || width == 0 || height == 0 {
            return Err(format!(
                "bad frame: {} bytes for {width}x{height}",
                frame.len()
            ));
        }
        self.ensure_shm(idx, width, height)?;
        let slot = self.acquire_slot(idx)?;
        let buffer = {
            let shm = self.state.outputs[idx].shm.as_mut().ok_or("no shm")?;
            shm.released[slot] = false;
            let offset = slot * shm.frame_bytes();
            use std::os::unix::fs::FileExt;
            // The engine stores frames in ARGB8888 byte order already (see
            // `decode::Decoded`), so this is the only copy into the pool.
            shm.file
                .write_all_at(frame, offset as u64)
                .map_err(|e| format!("shm write: {e}"))?;
            shm.buffers[slot].clone()
        };
        let surface = self.state.outputs[idx]
            .surface
            .clone()
            .ok_or("no surface")?;
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, width as i32, height as i32);
        surface.commit();
        if let Some(shm) = self.state.outputs[idx].shm.as_mut() {
            shm.next = (slot + 1) % SLOTS;
        }
        self.flush()?;
        Ok(())
    }

    /// Pick a slot the compositor has released, preferring `next`. Waits at
    /// most [`SLOT_WAIT`] for a release event, then reuses the oldest slot —
    /// stalling longer would turn a short animation into visible latency.
    fn acquire_slot(&mut self, idx: usize) -> Result<usize, String> {
        let deadline = Instant::now() + SLOT_WAIT;
        loop {
            {
                let shm = self.state.outputs[idx].shm.as_ref().ok_or("no shm")?;
                for k in 0..SLOTS {
                    let s = (shm.next + k) % SLOTS;
                    if shm.released[s] {
                        return Ok(s);
                    }
                }
            }
            if Instant::now() >= deadline {
                let shm = self.state.outputs[idx].shm.as_ref().ok_or("no shm")?;
                return Ok(shm.next % SLOTS);
            }
            self.pump();
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Create (or recreate after a resize) the double-buffered pool.
    fn ensure_shm(&mut self, idx: usize, width: u32, height: u32) -> Result<(), String> {
        if let Some(shm) = &self.state.outputs[idx].shm {
            if shm.width == width && shm.height == height {
                return Ok(());
            }
        }
        // Read the generation of the pool being replaced *before* taking it:
        // probing after the `take()` always saw `None`, so every pool was
        // generation 0 and a late `wl_buffer.release` for an old buffer could
        // mark a slot of the newly created pool as free.
        let generation = self
            .state
            .outputs
            .get(idx)
            .and_then(|o| o.shm.as_ref().map(|s| s.generation + 1))
            .unwrap_or(0);
        if let Some(old) = self.state.outputs[idx].shm.take() {
            for b in old.buffers {
                b.destroy();
            }
            old.pool.destroy();
        }
        let shm_global = self.state.shm.clone().ok_or("no wl_shm")?;
        let bytes = width as usize * height as usize * 4;
        let file = tempfile::tempfile().map_err(|e| format!("shm file: {e}"))?;
        let total = bytes * SLOTS;
        file.set_len(total as u64)
            .map_err(|e| format!("shm size: {e}"))?;
        let pool = shm_global.create_pool(file.as_fd(), total as i32, &self.qh, ());
        let output_id = self.state.outputs[idx].id;
        let make = |slot: usize| {
            pool.create_buffer(
                (slot * bytes) as i32,
                width as i32,
                height as i32,
                (width * 4) as i32,
                wl_shm::Format::Argb8888,
                &self.qh,
                SlotTag {
                    output_id,
                    slot,
                    generation,
                },
            )
        };
        let buffers = [make(0), make(1), make(2)];
        self.state.outputs[idx].shm = Some(ShmSlots {
            file,
            pool,
            buffers,
            released: [true; SLOTS],
            next: 0,
            width,
            height,
            generation,
        });
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Protocol dispatch
// ---------------------------------------------------------------------------

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::GlobalRemove { name } = event {
            if let Some(pos) = state.outputs.iter().position(|o| o.global_name == name) {
                drop_output(state, pos);
            }
            return;
        }
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(registry.bind::<wl_compositor::WlCompositor, _, _>(
                        name,
                        version.min(6),
                        qh,
                        (),
                    ));
                }
                "wl_shm" => {
                    state.shm =
                        Some(registry.bind::<wl_shm::WlShm, _, _>(name, version.min(1), qh, ()));
                }
                "wl_output" => {
                    let wl =
                        registry.bind::<wl_output::WlOutput, _, _>(name, version.min(4), qh, ());
                    let id = state.next_output_id;
                    state.next_output_id += 1;
                    state.outputs.push(Output {
                        id,
                        global_name: name,
                        wl,
                        xdg: None,
                        name: None,
                        width: 0,
                        height: 0,
                        surface: None,
                        layer: None,
                        configured: false,
                        shm: None,
                        closed: false,
                    });
                }
                "zwlr_layer_shell_v1" => {
                    state.layer_shell = Some(
                        registry.bind::<zwlr_layer_shell_v1::ZwlrLayerShellV1, _, _>(
                            name,
                            version.min(4),
                            qh,
                            (),
                        ),
                    );
                }
                "zxdg_output_manager_v1" => {
                    state.xdg_mgr = Some(
                        registry.bind::<zxdg_output_manager_v1::ZxdgOutputManagerV1, _, _>(
                            name,
                            version.min(3),
                            qh,
                            (),
                        ),
                    );
                }
                _ => {}
            }
        }
    }
}

/// Destroy an output's protocol objects and forget it (global removed).
fn drop_output(state: &mut State, position: usize) {
    let mut out = state.outputs.remove(position);
    if let Some(layer) = out.layer.take() {
        layer.destroy();
    }
    if let Some(surface) = out.surface.take() {
        surface.destroy();
    }
    if let Some(old) = out.shm.take() {
        for buffer in old.buffers {
            buffer.destroy();
        }
        old.pool.destroy();
    }
    if let Some(xdg) = out.xdg.take() {
        xdg.destroy();
    }
    // The wl_output proxy is dropped here; late buffer releases carry its `id`
    // and are ignored because no output matches it any more.
}

impl Dispatch<wl_compositor::WlCompositor, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_compositor::WlCompositor,
        _: wl_compositor::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm::WlShm, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_shm::WlShm,
        _: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_shm_pool::WlShmPool,
        _: wl_shm_pool::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, SlotTag> for State {
    fn event(
        state: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        tag: &SlotTag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_buffer::Event::Release) {
            if let Some(shm) = state
                .outputs
                .iter_mut()
                .find(|o| o.id == tag.output_id)
                .and_then(|o| o.shm.as_mut())
            {
                // Ignore releases for a slot retired by a resize.
                if shm.generation == tag.generation && tag.slot < SLOTS {
                    shm.released[tag.slot] = true;
                }
            }
        }
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_surface::WlSurface,
        _: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(out) = state.outputs.iter_mut().find(|o| o.wl == *proxy) else {
            return;
        };
        match event {
            wl_output::Event::Mode { width, height, .. } => {
                if width > 0 && height > 0 {
                    out.width = width as u32;
                    out.height = height as u32;
                }
            }
            wl_output::Event::Name { name } => {
                out.name = Some(name);
            }
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_manager_v1::ZxdgOutputManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &zxdg_output_manager_v1::ZxdgOutputManagerV1,
        _: zxdg_output_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_output_v1::Event::Name { name } = event {
            if let Some(out) = state
                .outputs
                .iter_mut()
                .find(|o| o.xdg.as_ref().map(|x| x == proxy).unwrap_or(false))
            {
                out.name = Some(name);
            }
        }
    }
}

impl Dispatch<zwlr_layer_shell_v1::ZwlrLayerShellV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &zwlr_layer_shell_v1::ZwlrLayerShellV1,
        _: zwlr_layer_shell_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                if let Some(out) = state
                    .outputs
                    .iter_mut()
                    .find(|o| o.layer.as_ref().map(|l| l == proxy).unwrap_or(false))
                {
                    out.layer.as_ref().unwrap().ack_configure(serial);
                    out.configured = true;
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {
                if let Some(out) = state
                    .outputs
                    .iter_mut()
                    .find(|o| o.layer.as_ref().map(|l| l == proxy).unwrap_or(false))
                {
                    // The compositor closed the surface (output unplugged, mode
                    // change, protocol error). Drop it so the next paint
                    // recreates it instead of committing to a dead surface.
                    out.closed = true;
                    out.surface = None;
                    out.layer = None;
                    out.configured = false;
                    if let Some(old) = out.shm.take() {
                        for b in old.buffers {
                            b.destroy();
                        }
                        old.pool.destroy();
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    // The channel-order conversion moved to `decode` (once per decoded image),
    // so there is no per-frame swap left to test here.
}
