use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, FrameCallbackData},
    delegate_registry,
    output::{OutputHandler, OutputState},
    reexports::{calloop::EventLoop, calloop_wayland_source::WaylandSource},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers},
        pointer::{
            CursorIcon, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec, ThemedPointer,
        },
    },
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
    },
    shm::{
        Shm, ShmHandler,
        slot::{Buffer, SlotPool},
    },
};
use wayland_client::{
    Connection, QueueHandle,
    globals::registry_queue_init,
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
    zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1,
    zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1,
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};

use crate::{
    backend::{CaptureSource, OutputInfo},
    error::{Error, Result},
    imagebuf::{ImageBuffer, Region},
    integration,
    stitch::{Stitcher, duplicate_frame},
};

const LEFT_BUTTON: u32 = 0x110;
const SCROLL_SEAM_TICKS: u8 = 4;
const LOUPE_SIZE: u32 = 60;
const LOUPE_OFFSET: u32 = 20;
const LOUPE_RADIUS: u32 = 10;
type PixelRect = (u32, u32, u32, u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColorFormat {
    Hex,
    Rgb,
    Hsl,
}

impl ColorFormat {
    fn next(self) -> Self {
        match self {
            Self::Hex => Self::Rgb,
            Self::Rgb => Self::Hsl,
            Self::Hsl => Self::Hex,
        }
    }
}

pub struct Background {
    pub info: OutputInfo,
    pub with_cursor: ImageBuffer,
    pub without_cursor: ImageBuffer,
}

pub struct SelectorOptions {
    pub mode: SelectorMode,
    pub float: FloatMode,
    pub no_confirm: bool,
    pub scroll: bool,
    pub interval: Duration,
    pub initial: Region,
    pub show_cursor: bool,
    pub magnifier: bool,
    pub zoom: u8,
    pub theme_source: ThemeSource,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SelectorMode {
    Screenshot,
    Magnifier,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FloatMode {
    Unavailable,
    Available,
    Requested,
}

impl FloatMode {
    fn hint(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Unavailable => None,
            Self::Available => Some(("f", "float")),
            Self::Requested => Some(("f", "float on")),
        }
    }
}

pub struct SelectedCapture {
    pub image: ImageBuffer,
    pub float: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum ThemeSource {
    Gtk,
    Qt,
}

impl ThemeSource {
    pub(crate) fn for_desktop(desktop: Option<&str>) -> Self {
        if desktop.is_some_and(|value| value.to_ascii_lowercase().contains("kde")) {
            Self::Qt
        } else {
            Self::Gtk
        }
    }
}

struct Surface {
    name: String,
    layer: LayerSurface,
    viewport: WpViewport,
    logical_width: u32,
    logical_height: u32,
    configured: bool,
    frame_pending: Option<Phase>,
    redraw_pending: bool,
    with_cursor: ImageBuffer,
    without_cursor: ImageBuffer,
    with_cursor_preview: Option<Preview>,
    without_cursor_preview: Option<Preview>,
    render_buffer: Vec<u8>,
    buffers: VecDeque<Buffer>,
}

struct Preview {
    width: u32,
    height: u32,
    normal: Vec<u8>,
    dimmed: Vec<u8>,
}

#[derive(Default)]
struct Selection {
    surface: Option<usize>,
    anchor: (f64, f64),
    current: (f64, f64),
    dragging: bool,
    present: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Select,
    Magnifier,
    Scroll,
}

struct ScrollState {
    region: Region,
    local_region: Region,
    bar: Option<PixelRect>,
    output: OutputInfo,
    interval: Duration,
    next_tick: Option<Instant>,
    stitcher: Option<Stitcher>,
    kept: usize,
    previous_signature: Vec<f32>,
    previous_placed: bool,
    unmatched: bool,
    unmatched_ticks: u8,
    failures: u8,
}

struct SelectorState {
    registry_state: RegistryState,
    output_state: OutputState,
    seat_state: SeatState,
    compositor: CompositorState,
    shm: Shm,
    pool: SlotPool,
    surfaces: Vec<Surface>,
    outputs: Vec<OutputInfo>,
    pointer: Option<ThemedPointer<()>>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    shortcut_seat: Option<wl_seat::WlSeat>,
    shortcuts_manager: ZwpKeyboardShortcutsInhibitManagerV1,
    shortcuts_inhibitors: Vec<ZwpKeyboardShortcutsInhibitorV1>,
    _viewporter: WpViewporter,
    active_surface: Option<usize>,
    pointer_position: (f64, f64),
    pointer_color_text: String,
    selection: Selection,
    shift: bool,
    show_cursor: bool,
    magnifier: bool,
    zoom: u8,
    color_format: ColorFormat,
    float: FloatMode,
    no_confirm: bool,
    phase: Phase,
    scroll: Option<ScrollState>,
    scroll_requested: bool,
    interval: Duration,
    running: bool,
    cancelled: bool,
    result: Option<ImageBuffer>,
    error: Option<Error>,
    theme: Theme,
}

pub fn select_region(
    backgrounds: Vec<Background>,
    options: SelectorOptions,
    capture: &mut dyn CaptureSource,
) -> Result<Option<SelectedCapture>> {
    let connection = Connection::connect_to_env()
        .map_err(|err| Error::Wayland(format!("selector connect: {err}")))?;
    let (globals, mut event_queue) = registry_queue_init::<SelectorState>(&connection)
        .map_err(|err| Error::Wayland(format!("selector registry: {err}")))?;
    let qh = event_queue.handle();
    let compositor = CompositorState::bind(&globals, &qh)
        .map_err(|_| Error::MissingProtocol("wl_compositor"))?;
    let layer_shell = LayerShell::bind(&globals, &qh)
        .map_err(|_| Error::MissingProtocol("wlr-layer-shell-unstable-v1"))?;
    let shm = Shm::bind(&globals, &qh).map_err(|_| Error::MissingProtocol("wl_shm"))?;
    let shortcuts_manager = globals
        .bind::<ZwpKeyboardShortcutsInhibitManagerV1, _, _>(&qh, 1..=1, ())
        .map_err(|_| Error::MissingProtocol("keyboard-shortcuts-inhibit-unstable-v1"))?;
    let viewporter = globals
        .bind::<WpViewporter, _, _>(&qh, 1..=1, ())
        .map_err(|_| Error::MissingProtocol("wp_viewporter"))?;
    let mut state = SelectorState {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        seat_state: SeatState::new(&globals, &qh),
        compositor,
        pool: SlotPool::new(4, &shm)
            .map_err(|err| Error::Wayland(format!("selector shared memory: {err}")))?,
        shm,
        surfaces: Vec::new(),
        outputs: backgrounds.iter().map(|item| item.info.clone()).collect(),
        pointer: None,
        keyboard: None,
        shortcut_seat: None,
        shortcuts_manager,
        shortcuts_inhibitors: Vec::new(),
        _viewporter: viewporter.clone(),
        active_surface: None,
        pointer_position: (0.0, 0.0),
        pointer_color_text: format_color([0, 0, 0, 255], ColorFormat::Hex, false),
        selection: Selection::default(),
        shift: false,
        show_cursor: options.show_cursor,
        magnifier: options.magnifier || options.mode == SelectorMode::Magnifier,
        zoom: options.zoom.clamp(1, 5),
        color_format: ColorFormat::Hex,
        float: options.float,
        no_confirm: options.no_confirm,
        phase: match options.mode {
            SelectorMode::Screenshot => Phase::Select,
            SelectorMode::Magnifier => Phase::Magnifier,
        },
        scroll: None,
        scroll_requested: options.scroll && options.mode == SelectorMode::Screenshot,
        interval: options.interval,
        running: true,
        cancelled: false,
        result: None,
        error: None,
        theme: Theme::load(options.theme_source),
    };
    event_queue
        .roundtrip(&mut state)
        .map_err(|err| Error::Wayland(format!("selector output roundtrip: {err}")))?;

    for background in backgrounds {
        let output = state
            .output_state
            .outputs()
            .find(|output| {
                state
                    .output_state
                    .info(output)
                    .and_then(|info| info.name)
                    .as_deref()
                    == Some(background.info.name.as_str())
            })
            .ok_or_else(|| Error::OutputNotFound(background.info.name.clone()))?;
        let wl_surface = state.compositor.create_surface(&qh);
        let viewport = viewporter.get_viewport(&wl_surface, &qh, ());
        let layer = layer_shell.create_layer_surface(
            &qh,
            wl_surface,
            Layer::Overlay,
            Some("dms-screenshot"),
            Some(&output),
        );
        layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        layer.commit();
        state.surfaces.push(Surface {
            name: background.info.name,
            layer,
            viewport,
            logical_width: background.info.logical_width,
            logical_height: background.info.logical_height,
            configured: false,
            frame_pending: None,
            redraw_pending: true,
            with_cursor: background.with_cursor,
            without_cursor: background.without_cursor,
            with_cursor_preview: None,
            without_cursor_preview: None,
            render_buffer: Vec::new(),
            buffers: VecDeque::new(),
        });
    }
    state.install_shortcut_inhibitors(&qh);
    if options.mode == SelectorMode::Screenshot {
        state.apply_initial(options.initial);
    }

    let mut event_loop: EventLoop<SelectorState> =
        EventLoop::try_new().map_err(|err| Error::Wayland(format!("event loop: {err}")))?;
    WaylandSource::new(connection, event_queue)
        .insert(event_loop.handle())
        .map_err(|err| Error::Wayland(format!("event source: {err}")))?;

    while state.running {
        let timeout = state.dispatch_timeout();
        event_loop
            .dispatch(timeout, &mut state)
            .map_err(|err| Error::Wayland(format!("selector dispatch: {err}")))?;
        if state
            .next_scroll_tick()
            .is_some_and(|tick| Instant::now() >= tick)
        {
            state.capture_scroll_frame(capture, &qh);
        }
    }
    if let Some(error) = state.error {
        return Err(error);
    }
    if state.cancelled {
        return Ok(None);
    }
    Ok(state.result.map(|image| SelectedCapture {
        image,
        float: state.float == FloatMode::Requested,
    }))
}

impl SelectorState {
    fn install_shortcut_inhibitors(&mut self, qh: &QueueHandle<Self>) {
        if !self.shortcuts_inhibitors.is_empty() {
            return;
        }
        let Some(seat) = self.shortcut_seat.as_ref() else {
            return;
        };
        self.shortcuts_inhibitors = self
            .surfaces
            .iter()
            .map(|surface| {
                self.shortcuts_manager
                    .inhibit_shortcuts(surface.layer.wl_surface(), seat, qh, ())
            })
            .collect();
    }

    fn apply_initial(&mut self, initial: Region) {
        if initial.is_empty() {
            return;
        }
        let Some(index) = self
            .surfaces
            .iter()
            .position(|surface| surface.name == initial.output)
        else {
            return;
        };
        let info = &self.outputs[index];
        self.selection = Selection {
            surface: Some(index),
            anchor: ((initial.x - info.x) as f64, (initial.y - info.y) as f64),
            current: (
                (initial.x - info.x + initial.width - 1) as f64,
                (initial.y - info.y + initial.height - 1) as f64,
            ),
            dragging: false,
            present: true,
        };
    }

    fn redraw_all(&mut self, qh: &QueueHandle<Self>) {
        for index in 0..self.surfaces.len() {
            self.redraw(index, qh);
        }
    }

    fn redraw(&mut self, index: usize, qh: &QueueHandle<Self>) {
        if !self.surfaces[index].configured {
            self.surfaces[index].redraw_pending = true;
            return;
        }
        // Pointer motion can arrive much faster than a full-screen software render.  Submitting
        // one buffer for every event starves the event queue and can make the compositor close
        // the client.  Keep only the newest state and render it on the next compositor frame.
        if self.surfaces[index].frame_pending.is_some() {
            self.surfaces[index].redraw_pending = true;
            return;
        }
        let width = self.surfaces[index].logical_width.max(1);
        let height = self.surfaces[index].logical_height.max(1);
        let rgba = self.render(index, width, height);
        let Ok((buffer, canvas)) = self.pool.create_buffer(
            width as i32,
            height as i32,
            width as i32 * 4,
            wl_shm::Format::Argb8888,
        ) else {
            self.error = Some(Error::Wayland("unable to allocate overlay buffer".into()));
            self.running = false;
            return;
        };
        for (source, target) in rgba.chunks_exact(4).zip(canvas.chunks_exact_mut(4)) {
            let alpha = source[3] as u16;
            target.copy_from_slice(&[
                (source[2] as u16 * alpha / 255) as u8,
                (source[1] as u16 * alpha / 255) as u8,
                (source[0] as u16 * alpha / 255) as u8,
                source[3],
            ]);
        }
        self.surfaces[index].render_buffer = rgba;
        let surface = &mut self.surfaces[index];
        surface
            .layer
            .wl_surface()
            .damage_buffer(0, 0, width as i32, height as i32);
        surface
            .viewport
            .set_destination(width as i32, height as i32);
        if let Err(error) = buffer.attach_to(surface.layer.wl_surface()) {
            self.error = Some(Error::Wayland(format!(
                "unable to attach overlay buffer: {error}"
            )));
            self.running = false;
            return;
        }
        surface
            .layer
            .wl_surface()
            .frame(qh, FrameCallbackData(surface.layer.wl_surface().clone()));
        surface.layer.commit();
        surface.frame_pending = Some(self.phase);
        surface.redraw_pending = false;
        surface.buffers.push_back(buffer);
        while surface.buffers.len() > 3 {
            surface.buffers.pop_front();
        }
    }

    fn render(&mut self, index: usize, width: u32, height: u32) -> Vec<u8> {
        match self.phase {
            Phase::Select => {
                // 选择阶段
                let rect = (self.selection.present && self.selection.surface == Some(index))
                    .then(|| selection_rect(&self.selection, width, height));
                let show_cursor = self.show_cursor;
                let mut rgba = {
                    let surface = &mut self.surfaces[index];
                    let preview = if show_cursor {
                        prepare_preview(
                            &surface.with_cursor,
                            &mut surface.with_cursor_preview,
                            width,
                            height,
                        )
                    } else {
                        prepare_preview(
                            &surface.without_cursor,
                            &mut surface.without_cursor_preview,
                            width,
                            height,
                        )
                    };
                    let mut rgba = std::mem::take(&mut surface.render_buffer);
                    rgba.clone_from(&preview.dimmed);
                    if let Some(rect) = rect {
                        let row_bytes = rect.2 as usize * 4;
                        for y in rect.1..rect.1 + rect.3 {
                            let start = (y as usize * width as usize + rect.0 as usize) * 4;
                            let end = start + row_bytes;
                            rgba[start..end].copy_from_slice(&preview.normal[start..end]);
                        }
                    }
                    rgba
                };
                if let Some(rect) = rect {
                    draw_selection_border(&mut rgba, width, height, rect, self.theme);
                    draw_label(
                        &mut rgba,
                        width,
                        height,
                        rect,
                        &format!("{}x{}", rect.2, rect.3),
                        self.theme,
                    );
                }
                if !self.selection.dragging {
                    draw_hud(
                        &mut rgba,
                        width,
                        height,
                        self.show_cursor,
                        self.no_confirm,
                        self.scroll_requested,
                        self.magnifier,
                        self.float,
                        self.theme,
                    );
                }
                // 放大镜只属于指针当前所在的输出，避免用一块屏幕的坐标渲染另一块屏幕。
                if self.magnifier && self.active_surface == Some(index) {
                    self.draw_follow_mouse_rect(&mut rgba, width, height, index);
                }
                rgba
            }
            Phase::Magnifier => {
                let show_cursor = self.show_cursor;
                let mut rgba = {
                    let surface = &mut self.surfaces[index];
                    let preview = if show_cursor {
                        prepare_preview(
                            &surface.with_cursor,
                            &mut surface.with_cursor_preview,
                            width,
                            height,
                        )
                    } else {
                        prepare_preview(
                            &surface.without_cursor,
                            &mut surface.without_cursor_preview,
                            width,
                            height,
                        )
                    };
                    let mut rgba = std::mem::take(&mut surface.render_buffer);
                    rgba.clone_from(&preview.normal);
                    rgba
                };
                draw_magnifier_hud(&mut rgba, width, height, self.theme);
                if self.active_surface == Some(index) {
                    self.draw_follow_mouse_rect(&mut rgba, width, height, index);
                }
                rgba
            }
            Phase::Scroll => {
                let mut rgba = std::mem::take(&mut self.surfaces[index].render_buffer);
                rgba.resize(width as usize * height as usize * 4, 0);
                for pixel in rgba.chunks_exact_mut(4) {
                    pixel.copy_from_slice(&[0, 0, 0, 102]);
                }
                if let Some(scroll) = &self.scroll
                    && self.selection.surface == Some(index)
                {
                    let rect = (
                        scroll.local_region.x.max(0) as u32,
                        scroll.local_region.y.max(0) as u32,
                        scroll.local_region.width.max(1) as u32,
                        scroll.local_region.height.max(1) as u32,
                    );
                    clear_rect(&mut rgba, width, height, rect);
                    draw_outside_border(&mut rgba, width, height, rect, self.theme.accent);
                    if let Some(bar) = scroll.bar {
                        draw_scroll_bar(
                            &mut rgba,
                            width,
                            height,
                            bar,
                            scroll.kept,
                            scroll.stitcher.as_ref().map_or(0, Stitcher::rows),
                            self.float,
                            self.theme,
                        );
                    }
                }
                rgba
            }
        }
    }

    fn selected_rect(&self) -> Option<(usize, Region, Region)> {
        let index = self.selection.surface?;
        let surface = &self.surfaces[index];
        let (x, y, width, height) = selection_rect(
            &self.selection,
            surface.logical_width,
            surface.logical_height,
        );
        let source = if self.show_cursor {
            &surface.with_cursor
        } else {
            &surface.without_cursor
        };
        let sx = source.width as f64 / surface.logical_width.max(1) as f64;
        let sy = source.height as f64 / surface.logical_height.max(1) as f64;
        let physical = Region {
            x: (x as f64 * sx).round() as i32,
            y: (y as f64 * sy).round() as i32,
            width: (width as f64 * sx).round().max(1.0) as i32,
            height: (height as f64 * sy).round().max(1.0) as i32,
            output: surface.name.clone(),
        };
        let info = &self.outputs[index];
        let logical = Region {
            x: x as i32,
            y: y as i32,
            width: width as i32,
            height: height as i32,
            output: surface.name.clone(),
        };
        let global = Region {
            x: info.x + logical.x,
            y: info.y + logical.y,
            ..logical.clone()
        };
        Some((index, physical, global))
    }

    fn confirm_selection(&mut self, qh: &QueueHandle<Self>) {
        if !self.scroll_requested {
            self.capture_static_selection();
            return;
        }
        let Some((index, _, global)) = self.selected_rect() else {
            return;
        };
        if self.outputs[index].transform != 0 {
            self.error = Some(Error::RotatedScroll);
            self.running = false;
            return;
        }
        let local_region = Region {
            x: global.x - self.outputs[index].x,
            y: global.y - self.outputs[index].y,
            ..global.clone()
        };
        let surface = &self.surfaces[index];
        let bar = scroll_bar_geometry(
            surface.logical_width,
            surface.logical_height,
            (
                local_region.x.max(0) as u32,
                local_region.y.max(0) as u32,
                local_region.width.max(1) as u32,
                local_region.height.max(1) as u32,
            ),
            self.float,
        );
        self.scroll = Some(ScrollState {
            region: global,
            local_region,
            bar,
            output: self.outputs[index].clone(),
            interval: self.interval,
            next_tick: None,
            stitcher: None,
            kept: 0,
            previous_signature: Vec::new(),
            previous_placed: false,
            unmatched: false,
            unmatched_ticks: 0,
            failures: 0,
        });
        self.phase = Phase::Scroll;
        self.set_scroll_input_region(index, qh);
        self.redraw_all(qh);
    }

    fn capture_static_selection(&mut self) {
        let Some((index, physical, global)) = self.selected_rect() else {
            return;
        };
        let source = if self.show_cursor {
            &self.surfaces[index].with_cursor
        } else {
            &self.surfaces[index].without_cursor
        };
        match source.crop(physical.x, physical.y, physical.width, physical.height) {
            Ok(mut image) => {
                image.region = global;
                image.scale = self.outputs[index].scale;
                self.result = Some(image);
            }
            Err(error) => self.error = Some(error),
        }
        self.running = false;
    }

    fn set_scroll_input_region(&self, selected: usize, qh: &QueueHandle<Self>) {
        for (index, surface) in self.surfaces.iter().enumerate() {
            let region = self.compositor.wl_compositor().create_region(qh, ());
            if index == selected
                && let Some((x, y, width, height)) =
                    self.scroll.as_ref().and_then(|scroll| scroll.bar)
            {
                region.add(x as i32, y as i32, width as i32, height as i32);
            }
            surface.layer.wl_surface().set_input_region(Some(&region));
            region.destroy();
            surface.layer.commit();
        }
    }

    fn next_scroll_tick(&self) -> Option<Instant> {
        let scroll = self.scroll.as_ref()?;
        if scroll.stitcher.as_ref().is_some_and(Stitcher::is_full) {
            return None;
        }
        scroll.next_tick
    }

    fn dispatch_timeout(&self) -> Duration {
        let default = Duration::from_millis(10);
        self.next_scroll_tick().map_or(default, |tick| {
            tick.saturating_duration_since(Instant::now()).min(default)
        })
    }

    fn capture_scroll_frame(&mut self, capture: &mut dyn CaptureSource, qh: &QueueHandle<Self>) {
        let Some(scroll) = &mut self.scroll else {
            return;
        };
        let image = match capture.capture_region(
            &scroll.output,
            scroll.local_region.x,
            scroll.local_region.y,
            scroll.local_region.width,
            scroll.local_region.height,
            false,
        ) {
            Ok(image) => {
                scroll.failures = 0;
                image
            }
            Err(error) => {
                scroll.failures += 1;
                scroll.next_tick = Some(Instant::now() + scroll.interval);
                if scroll.failures >= 5 {
                    self.error = Some(error);
                    self.running = false;
                }
                return;
            }
        };
        scroll.next_tick = Some(Instant::now() + scroll.interval);

        let stitcher = scroll
            .stitcher
            .get_or_insert_with(|| Stitcher::new(image.width));
        let analysis = match stitcher.analyze(&image) {
            Ok(analysis) => analysis,
            Err(error) => {
                self.error = Some(error);
                self.running = false;
                return;
            }
        };
        let signature = analysis.signature().to_vec();
        let duplicate = duplicate_frame(&signature, &scroll.previous_signature);
        scroll.previous_signature = signature;

        // Match DMS: while content is moving, capture again at compositor speed. The configured
        // interval only paces frames while the page is idle.
        if !duplicate {
            scroll.next_tick = Some(Instant::now());
        }

        let added = if duplicate && scroll.unmatched {
            scroll.unmatched_ticks += 1;
            if scroll.unmatched_ticks < SCROLL_SEAM_TICKS {
                return;
            }
            let result = match stitcher.push_analyzed(&image, &analysis) {
                Ok(result) => result,
                Err(error) => {
                    self.error = Some(error);
                    self.running = false;
                    return;
                }
            };
            let added = if result.placed {
                result.added_rows
            } else {
                match stitcher.seam_append_analyzed(&image, &analysis) {
                    Ok(added) => added,
                    Err(error) => {
                        self.error = Some(error);
                        self.running = false;
                        return;
                    }
                }
            };
            scroll.previous_placed = true;
            scroll.unmatched = false;
            scroll.unmatched_ticks = 0;
            added
        } else if duplicate && scroll.previous_placed {
            return;
        } else {
            let result = match stitcher.push_analyzed(&image, &analysis) {
                Ok(result) => result,
                Err(error) => {
                    self.error = Some(error);
                    self.running = false;
                    return;
                }
            };
            scroll.previous_placed = result.placed;
            scroll.unmatched = !result.placed;
            scroll.unmatched_ticks = 0;
            result.added_rows
        };

        if added > 0 {
            scroll.kept += 1;
            if let Some(index) = self.selection.surface {
                self.redraw(index, qh);
            }
        }
    }

    fn request_float(&mut self, qh: &QueueHandle<Self>) {
        if self.float == FloatMode::Unavailable {
            return;
        }
        self.float = FloatMode::Requested;
        if self.phase == Phase::Scroll {
            self.finish_scroll();
        } else if self.selection.present
            && !self.selection.dragging
            && !self.scroll_requested
            && !self.no_confirm
        {
            self.capture_static_selection();
        } else {
            self.redraw_all(qh);
        }
    }

    fn finish_scroll(&mut self) {
        let Some(scroll) = self.scroll.take() else {
            self.capture_static_selection();
            return;
        };
        let Some(stitcher) = scroll.stitcher.filter(|stitcher| stitcher.rows() > 0) else {
            self.capture_static_selection();
            return;
        };
        match stitcher.finish() {
            Ok(mut image) => {
                image.scale = scroll.output.scale;
                image.region = scroll.region;
                self.result = Some(image);
            }
            Err(error) => self.error = Some(error),
        }
        self.running = false;
    }

    // 绘制跟随鼠标的矩形
    fn draw_follow_mouse_rect(&mut self, data: &mut [u8], width: u32, height: u32, index: usize) {
        if !self.magnifier || self.active_surface != Some(index) {
            return;
        }
        let size = LOUPE_SIZE;
        let offset = LOUPE_OFFSET;
        let radius = LOUPE_RADIUS;
        let Some(rect) = magnifier_rect(self.pointer_position, width, height, size, offset) else {
            return;
        };

        // 先读取指针对应的像素，再绘制放大镜，避免边缘夹取后读到放大镜自身。
        let pointer_x = self
            .pointer_position
            .0
            .clamp(0.0, width.saturating_sub(1) as f64) as u32;
        let pointer_y = self
            .pointer_position
            .1
            .clamp(0.0, height.saturating_sub(1) as f64) as u32;
        let Some(pixel) = self
            .source_pixel_at(index, pointer_x, pointer_y)
            .or_else(|| pixel_at(data, width, height, pointer_x, pointer_y))
        else {
            return;
        };
        let mouse_pixel = [pixel[0], pixel[1], pixel[2], 255];
        let source_size = magnifier_source_size(size, self.zoom);
        if let Some(captured) = self.capture_around_mouse(index, source_size) {
            let src_w: usize = captured.width as usize;
            let src_h: usize = captured.height as usize;
            let scale_x: f32 = size as f32 / src_w as f32;
            let scale_y: f32 = size as f32 / src_h as f32;

            // 遍历矩形
            for dst_y in 0..size {
                // 当前行到上下边的距离
                let dy = if dst_y < radius {
                    radius - dst_y
                } else if dst_y >= size - radius {
                    dst_y - (size - radius - 1)
                } else {
                    0
                };

                // 当前行左侧该缩进多少
                let mut inset = 0;
                if dy > 0 {
                    inset = radius;
                    for candidate in 0..=radius {
                        let dx = radius - candidate;
                        if dx * dx + dy * dy <= radius * radius {
                            inset = candidate;
                            break;
                        }
                    }
                }

                for dst_x in inset..(size - inset) {
                    // 在屏幕上的坐标
                    let px = rect.0 + dst_x;
                    let py = rect.1 + dst_y;
                    if px >= width || py >= height {
                        continue;
                    }

                    let src_x: usize = (dst_x as f32 / scale_x).min(src_w as f32 - 1.0) as usize;
                    let src_y: usize = (dst_y as f32 / scale_y).min(src_h as f32 - 1.0) as usize;
                    let src_idx: usize = (src_y * src_w + src_x) * 4;
                    let dst_idx: usize = ((py * width + px) * 4) as usize;

                    data[dst_idx..dst_idx + 4]
                        .copy_from_slice(&captured.pixels[src_idx..src_idx + 4]);
                }
            }
        } else {
            fill_rounded_rect(data, width, height, rect, 5, self.theme.accent);
        }
        let full_text = format_color(mouse_pixel, self.color_format, false);
        let color_text = if color_badge_fits(rect, width, &full_text) {
            full_text
        } else {
            format_color(mouse_pixel, self.color_format, true)
        };
        self.pointer_color_text.clone_from(&color_text);
        let (color_block, label) = color_badge_layout(rect, width, height, &color_text);

        fill_rounded_rect(data, width, height, color_block, 5, mouse_pixel);
        fill_rounded_rect(
            data,
            width,
            height,
            label.background,
            4,
            self.theme.background,
        );
        draw_text(
            data,
            width,
            height,
            label.text.0,
            label.text.1,
            &color_text,
            self.theme.text,
        );

        draw_pos_line(data, width, height, rect, 1, [0, 255, 0, 128]);
    }

    fn capture_around_mouse(&self, index: usize, size: u32) -> Option<ImageBuffer> {
        let surface = self.surfaces.get(index)?;
        let source = if self.show_cursor {
            &surface.with_cursor
        } else {
            &surface.without_cursor
        };
        let rect = capture_rect(
            self.pointer_position,
            size,
            surface.logical_width,
            surface.logical_height,
            source.width,
            source.height,
        )?;
        let mut image = source
            .crop(
                rect.x as i32,
                rect.y as i32,
                rect.width as i32,
                rect.height as i32,
            )
            .ok()?;
        for pixel in image.pixels.chunks_exact_mut(4) {
            pixel[3] = 255;
        }
        Some(image)
    }

    fn source_pixel_at(&self, index: usize, x: u32, y: u32) -> Option<[u8; 4]> {
        let surface = self.surfaces.get(index)?;
        let source = if self.show_cursor {
            &surface.with_cursor
        } else {
            &surface.without_cursor
        };
        let (source_x, source_y) = map_pointer_to_source(
            x,
            y,
            surface.logical_width,
            surface.logical_height,
            source.width,
            source.height,
        )?;
        pixel_at(
            &source.pixels,
            source.width,
            source.height,
            source_x,
            source_y,
        )
    }

    fn copy_color_at_pointer(&self) -> bool {
        match integration::copy_text(&self.pointer_color_text) {
            Ok(()) => true,
            Err(err) => {
                eprintln!("Failed to copy color: {err}");
                false
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CaptureRect {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

fn magnifier_rect(
    pointer: (f64, f64),
    width: u32,
    height: u32,
    size: u32,
    offset: u32,
) -> Option<PixelRect> {
    if size == 0 || width < size || height < size {
        return None;
    }
    let pointer_x = if pointer.0.is_finite() {
        pointer.0.clamp(0.0, width.saturating_sub(1) as f64)
    } else {
        0.0
    };
    let pointer_y = if pointer.1.is_finite() {
        pointer.1.clamp(0.0, height.saturating_sub(1) as f64)
    } else {
        0.0
    };

    let preferred_x = if pointer_x + offset as f64 + size as f64 <= width as f64 {
        pointer_x + offset as f64
    } else {
        pointer_x - offset as f64 - size as f64
    };
    let preferred_y = if pointer_y + offset as f64 + size as f64 <= height as f64 {
        pointer_y + offset as f64
    } else {
        pointer_y - offset as f64 - size as f64
    };

    let x = preferred_x
        .round()
        .clamp(0.0, width.saturating_sub(size) as f64) as u32;
    let y = preferred_y
        .round()
        .clamp(0.0, height.saturating_sub(size) as f64) as u32;
    Some((x, y, size, size))
}

fn magnifier_source_size(size: u32, zoom: u8) -> u32 {
    (size / u32::from(zoom.clamp(1, 5))).max(1)
}

fn capture_rect(
    pointer: (f64, f64),
    logical_size: u32,
    logical_width: u32,
    logical_height: u32,
    source_width: u32,
    source_height: u32,
) -> Option<CaptureRect> {
    if logical_size == 0
        || logical_width == 0
        || logical_height == 0
        || source_width == 0
        || source_height == 0
        || !pointer.0.is_finite()
        || !pointer.1.is_finite()
    {
        return None;
    }

    let scale_x = source_width as f64 / logical_width as f64;
    let scale_y = source_height as f64 / logical_height as f64;
    let pointer_x = pointer.0.clamp(0.0, logical_width.saturating_sub(1) as f64);
    let pointer_y = pointer
        .1
        .clamp(0.0, logical_height.saturating_sub(1) as f64);

    let width = (logical_size as f64 * scale_x)
        .round()
        .max(1.0)
        .min(source_width as f64) as u32;
    let height = (logical_size as f64 * scale_y)
        .round()
        .max(1.0)
        .min(source_height as f64) as u32;
    let max_x = (source_width - width) as f64;
    let max_y = (source_height - height) as f64;
    let x = (pointer_x * scale_x - width as f64 / 2.0)
        .round()
        .clamp(0.0, max_x) as u32;
    let y = (pointer_y * scale_y - height as f64 / 2.0)
        .round()
        .clamp(0.0, max_y) as u32;

    Some(CaptureRect {
        x,
        y,
        width,
        height,
    })
}

fn map_pointer_to_source(
    x: u32,
    y: u32,
    logical_width: u32,
    logical_height: u32,
    source_width: u32,
    source_height: u32,
) -> Option<(u32, u32)> {
    if logical_width == 0 || logical_height == 0 || source_width == 0 || source_height == 0 {
        return None;
    }
    let source_x =
        (x.min(logical_width - 1) as u64 * source_width as u64 / logical_width as u64) as u32;
    let source_y =
        (y.min(logical_height - 1) as u64 * source_height as u64 / logical_height as u64) as u32;
    Some((
        source_x.min(source_width - 1),
        source_y.min(source_height - 1),
    ))
}

fn pixel_at(data: &[u8], width: u32, height: u32, x: u32, y: u32) -> Option<[u8; 4]> {
    if x >= width || y >= height {
        return None;
    }
    let index = (y as usize)
        .checked_mul(width as usize)?
        .checked_add(x as usize)?
        .checked_mul(4)?;
    let pixel = data.get(index..index.checked_add(4)?)?;
    Some([pixel[0], pixel[1], pixel[2], pixel[3]])
}

struct ColorLabelLayout {
    background: PixelRect,
    text: (u32, u32),
}

const COLOR_BLOCK_SIZE: u32 = 20;
const COLOR_BADGE_GAP: u32 = 4;
const COLOR_BADGE_PADDING: u32 = 4;
const COLOR_TEXT_HEIGHT: u32 = 7;

fn color_badge_layout(
    magnifier: PixelRect,
    width: u32,
    height: u32,
    text: &str,
) -> (PixelRect, ColorLabelLayout) {
    let (magnifier_x, magnifier_y, _, magnifier_height) = magnifier;
    let block_x = magnifier_x.min(width.saturating_sub(COLOR_BLOCK_SIZE));
    let below = magnifier_y
        .saturating_add(magnifier_height)
        .saturating_add(COLOR_BADGE_GAP);
    let block_y = if below.saturating_add(COLOR_BLOCK_SIZE) <= height {
        below
    } else {
        magnifier_y.saturating_sub(COLOR_BADGE_GAP.saturating_add(COLOR_BLOCK_SIZE))
    };
    let block_y = block_y.min(height.saturating_sub(COLOR_BLOCK_SIZE));
    let block = (block_x, block_y, COLOR_BLOCK_SIZE, COLOR_BLOCK_SIZE);

    let label_width = color_label_width(text);
    let label_height = COLOR_TEXT_HEIGHT.saturating_add(COLOR_BADGE_PADDING * 2);
    let right = block_x
        .saturating_add(COLOR_BLOCK_SIZE)
        .saturating_add(COLOR_BADGE_GAP);
    let label_x = if right.saturating_add(label_width) <= width {
        right
    } else {
        block_x.saturating_sub(COLOR_BADGE_GAP.saturating_add(label_width))
    };
    let label_x = label_x.min(width.saturating_sub(label_width));
    let label_y = block_y
        .saturating_add(COLOR_BLOCK_SIZE.saturating_sub(label_height) / 2)
        .min(height.saturating_sub(label_height));

    (
        block,
        ColorLabelLayout {
            background: (label_x, label_y, label_width, label_height),
            text: (
                label_x.saturating_add(COLOR_BADGE_PADDING),
                label_y.saturating_add(COLOR_BADGE_PADDING),
            ),
        },
    )
}

fn color_label_width(text: &str) -> u32 {
    text_width(text).saturating_add(COLOR_BADGE_PADDING * 2)
}

fn color_badge_fits(magnifier: PixelRect, width: u32, text: &str) -> bool {
    let (magnifier_x, _, _, _) = magnifier;
    let block_x = magnifier_x.min(width.saturating_sub(COLOR_BLOCK_SIZE));
    let label_width = color_label_width(text);
    let right = block_x
        .saturating_add(COLOR_BLOCK_SIZE)
        .saturating_add(COLOR_BADGE_GAP);
    let fits_right = right.saturating_add(label_width) <= width;
    let fits_left = block_x >= COLOR_BADGE_GAP.saturating_add(label_width);
    fits_right || fits_left
}

fn format_color(color: [u8; 4], format: ColorFormat, compact: bool) -> String {
    match format {
        ColorFormat::Hex => hex_color(color),
        ColorFormat::Rgb => rgb_color(color, compact),
        ColorFormat::Hsl => hsl_color(color, compact),
    }
}

fn rgb_color(color: [u8; 4], compact: bool) -> String {
    let [red, green, blue, _] = color;
    if compact {
        format!("RGB({red},{green},{blue})")
    } else {
        format!("RGB({red}, {green}, {blue})")
    }
}

fn hsl_color(color: [u8; 4], compact: bool) -> String {
    let [red, green, blue, _] = color;
    let (hue, saturation, lightness) = rgb_to_hsl([red, green, blue]);
    if compact {
        format!("HSL({hue:.2},{saturation:.2}%,{lightness:.2}%)")
    } else {
        format!("HSL({hue:.2}, {saturation:.2}%, {lightness:.2}%)")
    }
}

fn rgb_to_hsl([red, green, blue]: [u8; 3]) -> (f64, f64, f64) {
    let red = red as f64 / 255.0;
    let green = green as f64 / 255.0;
    let blue = blue as f64 / 255.0;

    let max = red.max(green).max(blue);
    let min = red.min(green).min(blue);
    let delta = max - min;
    let lightness = (max + min) / 2.0;

    if delta == 0.0 {
        return (0.0, 0.0, lightness * 100.0);
    }

    let saturation = if lightness > 0.5 {
        delta / (2.0 - max - min)
    } else {
        delta / (max + min)
    };
    let hue = if max == red {
        ((green - blue) / delta).rem_euclid(6.0)
    } else if max == green {
        (blue - red) / delta + 2.0
    } else {
        (red - green) / delta + 4.0
    };
    let hue = (hue * 60.0).rem_euclid(360.0);

    (hue, saturation * 100.0, lightness * 100.0)
}

fn hex_color(color: [u8; 4]) -> String {
    let [red, green, blue, _] = color;
    format!("#{red:02X}{green:02X}{blue:02X}")
}

impl CompositorHandler for SelectorState {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: i32,
    ) {
    }
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }
    fn frame(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _: u32,
    ) {
        let Some(index) = self
            .surfaces
            .iter()
            .position(|item| item.layer.wl_surface() == surface)
        else {
            return;
        };
        let drawn_phase = self.surfaces[index].frame_pending.take();
        if drawn_phase == Some(Phase::Scroll)
            && self.selection.surface == Some(index)
            && let Some(scroll) = &mut self.scroll
        {
            // Start sampling only after the compositor has drawn the transparent selection.
            scroll.next_tick.get_or_insert_with(Instant::now);
        }
        if self.surfaces[index].redraw_pending {
            self.redraw(index, qh);
        }
    }
    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl LayerShellHandler for SelectorState {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.cancelled = true;
        self.running = false;
    }

    fn configure(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
        if let Some(index) = self
            .surfaces
            .iter()
            .position(|surface| surface.layer.wl_surface() == layer.wl_surface())
        {
            if configure.new_size.0 > 0 {
                self.surfaces[index].logical_width = configure.new_size.0;
            }
            if configure.new_size.1 > 0 {
                self.surfaces[index].logical_height = configure.new_size.1;
            }
            self.surfaces[index].configured = true;
            self.redraw(index, qh);
        }
    }
}

impl SeatHandler for SelectorState {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer && self.pointer.is_none() {
            let surface = self.compositor.create_surface(qh);
            self.pointer = self
                .seat_state
                .get_pointer_with_theme::<SelectorState, ()>(
                    qh,
                    &seat,
                    self.shm.wl_shm(),
                    surface,
                    ThemeSpec::System,
                )
                .ok();
        }
        if capability == Capability::Keyboard && self.keyboard.is_none() {
            self.shortcut_seat = Some(seat.clone());
            self.keyboard = self.seat_state.get_keyboard(qh, &seat, None).ok();
            self.install_shortcut_inhibitors(qh);
        }
    }
    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer {
            self.pointer.take();
        }
        if capability == Capability::Keyboard {
            self.keyboard.take();
            self.shortcut_seat.take();
            for inhibitor in self.shortcuts_inhibitors.drain(..) {
                inhibitor.destroy();
            }
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl PointerHandler for SelectorState {
    fn pointer_frame(
        &mut self,
        connection: &Connection,
        qh: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            let Some(index) = self
                .surfaces
                .iter()
                .position(|surface| surface.layer.wl_surface() == &event.surface)
            else {
                continue;
            };
            if matches!(&event.kind, PointerEventKind::Leave { .. }) {
                if self.active_surface == Some(index) {
                    self.active_surface = None;
                    self.redraw(index, qh);
                }
                continue;
            }
            let previous_surface = self.active_surface;
            self.active_surface = Some(index);
            self.pointer_position = event.position;
            if let Some(previous) = previous_surface
                && previous != index
            {
                self.redraw(previous, qh);
            }
            match event.kind {
                PointerEventKind::Enter { .. } => {
                    if let Some(pointer) = &self.pointer {
                        let _ = pointer.set_cursor(connection, CursorIcon::Crosshair);
                    }
                    self.redraw(index, qh);
                }
                PointerEventKind::Motion { .. } => {
                    if self.phase == Phase::Select && self.selection.dragging {
                        let mut current = event.position;
                        if self.shift {
                            let dx = current.0 - self.selection.anchor.0;
                            let dy = current.1 - self.selection.anchor.1;
                            let size = dx.abs().max(dy.abs());
                            current.0 = self.selection.anchor.0 + size.copysign(dx);
                            current.1 = self.selection.anchor.1 + size.copysign(dy);
                        }
                        self.selection.current = current;
                    }
                    self.redraw(index, qh);
                }
                PointerEventKind::Press { button, .. } if button == LEFT_BUTTON => {
                    match self.phase {
                        Phase::Scroll => {
                            let action =
                                self.scroll.as_ref().and_then(|scroll| scroll.bar).and_then(
                                    |bar| scroll_bar_hit(bar, event.position, self.float),
                                );
                            match action {
                                Some(ScrollAction::Done) => self.finish_scroll(),
                                Some(ScrollAction::Float) => self.request_float(qh),
                                Some(ScrollAction::Cancel) => {
                                    self.cancelled = true;
                                    self.running = false;
                                }
                                None => {}
                            }
                        }
                        Phase::Select => {
                            self.selection = Selection {
                                surface: Some(index),
                                anchor: event.position,
                                current: event.position,
                                dragging: true,
                                present: true,
                            };
                            self.redraw_all(qh);
                        }
                        Phase::Magnifier => {
                            if self.copy_color_at_pointer() {
                                self.running = false;
                            }
                        }
                    }
                }
                PointerEventKind::Release { button, .. }
                    if button == LEFT_BUTTON
                        && self.phase == Phase::Select
                        && self.selection.dragging =>
                {
                    self.selection.dragging = false;
                    if self.no_confirm {
                        self.confirm_selection(qh);
                    } else {
                        self.redraw_all(qh);
                    }
                }
                PointerEventKind::Press { .. } if self.phase == Phase::Select => {
                    self.cancelled = true;
                    self.running = false;
                }
                _ => {}
            }
        }
    }
}

impl KeyboardHandler for SelectorState {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
    }
    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
    }
    fn press_key(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        match event.keysym {
            Keysym::Escape => {
                self.cancelled = true;
                self.running = false;
            }
            Keysym::Return | Keysym::KP_Enter | Keysym::space => {
                if self.phase == Phase::Scroll {
                    self.finish_scroll();
                } else if self.selection.present {
                    self.confirm_selection(qh);
                }
            }
            Keysym::p | Keysym::P if self.phase == Phase::Select => {
                self.show_cursor = !self.show_cursor;
                self.redraw_all(qh);
            }
            Keysym::f | Keysym::F => self.request_float(qh),
            Keysym::Tab if self.magnifier => {
                self.color_format = self.color_format.next();
                self.redraw_all(qh);
            }
            Keysym::c | Keysym::C if self.magnifier => {
                let exit_after_copy =
                    self.copy_color_at_pointer() && self.phase == Phase::Magnifier;
                self.running &= !exit_after_copy;
            }
            _ => {}
        }
    }
    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: KeyEvent,
    ) {
    }
    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: KeyEvent,
    ) {
        // The key that launched the selector may still be held when it gains focus.
        // A release on its own must not confirm a restored selection.
    }
    fn update_modifiers(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        modifiers: Modifiers,
        _: RawModifiers,
        _: u32,
    ) {
        if self.shift != modifiers.shift {
            self.shift = modifiers.shift;
            if self.selection.dragging {
                if let Some(index) = self.selection.surface {
                    self.redraw(index, qh);
                }
            } else {
                self.redraw_all(qh);
            }
        }
    }
}

impl OutputHandler for SelectorState {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl ShmHandler for SelectorState {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}
impl ProvidesRegistryState for SelectorState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

delegate_registry!(SelectorState);
smithay_client_toolkit::delegate_dispatch2!(SelectorState);
wayland_client::delegate_noop!(SelectorState: ignore wayland_client::protocol::wl_region::WlRegion);
wayland_client::delegate_noop!(SelectorState: ignore ZwpKeyboardShortcutsInhibitManagerV1);
wayland_client::delegate_noop!(SelectorState: ignore ZwpKeyboardShortcutsInhibitorV1);
wayland_client::delegate_noop!(SelectorState: ignore WpViewporter);
wayland_client::delegate_noop!(SelectorState: ignore WpViewport);

fn prepare_preview<'a>(
    source: &ImageBuffer,
    cache: &'a mut Option<Preview>,
    width: u32,
    height: u32,
) -> &'a Preview {
    let needs_rebuild = cache
        .as_ref()
        .is_none_or(|preview| preview.width != width || preview.height != height);
    if needs_rebuild {
        let mut normal = vec![0; width as usize * height as usize * 4];
        for y in 0..height {
            let sy = y as usize * source.height as usize / height as usize;
            for x in 0..width {
                let sx = x as usize * source.width as usize / width as usize;
                let source_index = (sy * source.width as usize + sx) * 4;
                let target_index = (y as usize * width as usize + x as usize) * 4;
                normal[target_index..target_index + 4]
                    .copy_from_slice(&source.pixels[source_index..source_index + 4]);
            }
        }
        for pixel in normal.chunks_exact_mut(4) {
            pixel[3] = 255;
        }
        let mut dimmed = normal.clone();
        for pixel in dimmed.chunks_exact_mut(4) {
            // Match DMS' Material scrim (black at alpha 118).
            pixel[0] = (pixel[0] as u16 * 137 / 255) as u8;
            pixel[1] = (pixel[1] as u16 * 137 / 255) as u8;
            pixel[2] = (pixel[2] as u16 * 137 / 255) as u8;
            pixel[3] = 255;
        }
        *cache = Some(Preview {
            width,
            height,
            normal,
            dimmed,
        });
    }
    cache.as_ref().expect("preview cache was populated")
}

fn selection_rect(selection: &Selection, width: u32, height: u32) -> (u32, u32, u32, u32) {
    let x0 = selection
        .anchor
        .0
        .min(selection.current.0)
        .floor()
        .clamp(0.0, width.saturating_sub(1) as f64) as u32;
    let y0 = selection
        .anchor
        .1
        .min(selection.current.1)
        .floor()
        .clamp(0.0, height.saturating_sub(1) as f64) as u32;
    let x1 = selection
        .anchor
        .0
        .max(selection.current.0)
        .ceil()
        .clamp(0.0, width.saturating_sub(1) as f64) as u32;
    let y1 = selection
        .anchor
        .1
        .max(selection.current.1)
        .ceil()
        .clamp(0.0, height.saturating_sub(1) as f64) as u32;
    (x0, y0, x1 - x0 + 1, y1 - y0 + 1)
}

#[derive(Clone, Copy)]
pub(crate) struct Theme {
    pub(crate) background: [u8; 4],
    pub(crate) text: [u8; 4],
    pub(crate) accent: [u8; 4],
}
impl Default for Theme {
    fn default() -> Self {
        Self {
            background: [30, 30, 30, 245],
            text: [255, 255, 255, 255],
            accent: [100, 180, 255, 255],
        }
    }
}
impl Theme {
    pub(crate) fn load(source: ThemeSource) -> Self {
        match source {
            ThemeSource::Gtk => gtk_theme_colors(),
            ThemeSource::Qt => qt_theme_colors(),
        }
        .unwrap_or_default()
    }
}

fn gtk_theme_colors() -> Option<Theme> {
    let mut definitions = HashMap::new();
    let mut visited = HashSet::new();
    for path in gtk_css_paths() {
        load_gtk_css(&path, &mut definitions, &mut visited);
    }
    let background = resolve_first(
        &definitions,
        &["window_bg_color", "theme_bg_color", "view_bg_color"],
    )?;
    let text = resolve_first(
        &definitions,
        &["window_fg_color", "theme_fg_color", "view_fg_color"],
    )?;
    let accent = resolve_first(
        &definitions,
        &["accent_color", "accent_bg_color", "theme_selected_bg_color"],
    )?;
    Some(Theme {
        background: [background[0], background[1], background[2], 245],
        text: [text[0], text[1], text[2], 255],
        accent: [accent[0], accent[1], accent[2], 255],
    })
}

type Ini = HashMap<String, HashMap<String, String>>;

fn qt_theme_colors() -> Option<Theme> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|path| path.join(".config")))?;

    for toolkit in ["qt6ct", "qt5ct"] {
        let config_path = config_home.join(toolkit).join(format!("{toolkit}.conf"));
        let Some(ini) = load_ini(&config_path) else {
            continue;
        };
        if let Some(path) = ini_value(&ini, "appearance", "color_scheme_path")
            .and_then(|value| resolve_qtct_palette_path(value, &config_path, home.as_deref()))
            && let Some(theme) = load_qt_theme(&path)
        {
            return Some(theme);
        }
        if let Some(theme) = theme_from_qt_ini(&ini) {
            return Some(theme);
        }
    }

    let kdeglobals = config_home.join("kdeglobals");
    let ini = load_ini(&kdeglobals)?;
    if let Some(theme) = theme_from_qt_ini(&ini) {
        return Some(theme);
    }
    let scheme = ini_value(&ini, "general", "colorscheme")?;
    kde_color_scheme_paths(scheme, home.as_deref())
        .into_iter()
        .find_map(|path| load_qt_theme(&path))
}

fn load_qt_theme(path: &Path) -> Option<Theme> {
    theme_from_qt_ini(&load_ini(path)?)
}

fn load_ini(path: &Path) -> Option<Ini> {
    fs::read_to_string(path)
        .ok()
        .map(|contents| parse_ini(&contents))
}

fn parse_ini(contents: &str) -> Ini {
    let mut ini = Ini::new();
    let mut section = String::new();
    for line in contents.lines() {
        let line = line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(name) = line
            .strip_prefix('[')
            .and_then(|line| line.strip_suffix(']'))
        {
            section = name.trim().to_ascii_lowercase();
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        ini.entry(section.clone())
            .or_default()
            .insert(key.trim().to_ascii_lowercase(), value.trim().to_owned());
    }
    ini
}

fn ini_value<'a>(ini: &'a Ini, section: &str, key: &str) -> Option<&'a str> {
    ini.get(&section.to_ascii_lowercase())?
        .get(&key.to_ascii_lowercase())
        .map(String::as_str)
}

fn theme_from_qt_ini(ini: &Ini) -> Option<Theme> {
    let kde_background = ini_color(ini, "colors:window", "backgroundnormal")
        .or_else(|| ini_color(ini, "colors:view", "backgroundnormal"));
    let kde_text = ini_color(ini, "colors:window", "foregroundnormal")
        .or_else(|| ini_color(ini, "colors:view", "foregroundnormal"));
    let kde_accent = ini_color(ini, "colors:selection", "backgroundnormal");
    if let (Some(background), Some(text), Some(accent)) = (kde_background, kde_text, kde_accent) {
        return Some(theme_from_colors(background, text, accent));
    }

    let active = ini_value(ini, "colorscheme", "active_colors")?;
    let colors: Vec<_> = active.split(',').filter_map(parse_qt_color).collect();
    if colors.len() <= 12 {
        return None;
    }
    Some(theme_from_colors(colors[10], colors[0], colors[12]))
}

fn ini_color(ini: &Ini, section: &str, key: &str) -> Option<[u8; 3]> {
    parse_qt_color(ini_value(ini, section, key)?)
}

fn theme_from_colors(background: [u8; 3], text: [u8; 3], accent: [u8; 3]) -> Theme {
    Theme {
        background: [background[0], background[1], background[2], 245],
        text: [text[0], text[1], text[2], 255],
        accent: [accent[0], accent[1], accent[2], 255],
    }
}

fn parse_qt_color(value: &str) -> Option<[u8; 3]> {
    let value = value.trim().trim_matches(['\'', '"']);
    if value.starts_with("rgb(") || value.starts_with("rgba(") {
        return parse_css_color(value);
    }
    if let Some(hex) = value.strip_prefix('#') {
        return match hex.len() {
            // QColor serializes alpha first: #AARRGGBB.
            8 => Some([
                u8::from_str_radix(&hex[2..4], 16).ok()?,
                u8::from_str_radix(&hex[4..6], 16).ok()?,
                u8::from_str_radix(&hex[6..8], 16).ok()?,
            ]),
            6 => Some([
                u8::from_str_radix(&hex[0..2], 16).ok()?,
                u8::from_str_radix(&hex[2..4], 16).ok()?,
                u8::from_str_radix(&hex[4..6], 16).ok()?,
            ]),
            3 => parse_css_color(value),
            _ => None,
        };
    }
    let components = value
        .split(',')
        .map(|part| part.trim().parse::<u8>().ok())
        .collect::<Option<Vec<_>>>()?;
    (components.len() == 3).then(|| [components[0], components[1], components[2]])
}

fn resolve_qtct_palette_path(value: &str, config: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let value = value.trim().trim_matches(['\'', '"']);
    if value.is_empty() || value.starts_with(":/") {
        return None;
    }
    let expanded = if let Some(suffix) = value.strip_prefix("~/") {
        home?.join(suffix)
    } else {
        PathBuf::from(value)
    };
    Some(if expanded.is_absolute() {
        expanded
    } else {
        config
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(expanded)
    })
}

fn kde_color_scheme_paths(name: &str, home: Option<&Path>) -> Vec<PathBuf> {
    let filename = if name.ends_with(".colors") {
        name.to_owned()
    } else {
        format!("{name}.colors")
    };
    let mut roots = Vec::new();
    if let Some(root) = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| home.map(|path| path.join(".local/share")))
    {
        roots.push(root);
    }
    if let Some(value) = std::env::var_os("XDG_DATA_DIRS") {
        roots.extend(std::env::split_paths(&value));
    } else {
        roots.extend([
            PathBuf::from("/usr/local/share"),
            PathBuf::from("/usr/share"),
        ]);
    }
    roots
        .into_iter()
        .map(|root| root.join("color-schemes").join(&filename))
        .collect()
}

fn gtk_css_paths() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let theme_name = std::env::var("GTK_THEME")
        .ok()
        .or_else(|| gsettings("gtk-theme"))
        .map(|name| name.split(':').next().unwrap_or(&name).to_owned());
    let mut paths = Vec::new();
    if let Some(theme) = theme_name {
        let mut data_roots = vec![
            PathBuf::from("/usr/local/share"),
            PathBuf::from("/usr/share"),
        ];
        if let Some(value) = std::env::var_os("XDG_DATA_DIRS") {
            data_roots.extend(std::env::split_paths(&value));
        }
        if let Some(root) = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|path| path.join(".local/share")))
        {
            data_roots.push(root);
        }
        if let Some(home) = &home {
            data_roots.push(home.join(".themes"));
        }
        for root in data_roots {
            let theme_root = if root.file_name().is_some_and(|name| name == ".themes") {
                root.join(&theme)
            } else {
                root.join("themes").join(&theme)
            };
            paths.push(theme_root.join("gtk-3.0/gtk.css"));
            paths.push(theme_root.join("gtk-4.0/gtk.css"));
        }
    }
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| home.map(|path| path.join(".config")));
    if let Some(config) = config {
        for version in ["gtk-3.0", "gtk-4.0"] {
            paths.push(config.join(version).join("gtk.css"));
            paths.push(config.join(version).join("colors.css"));
        }
    }
    paths
}

fn gsettings(key: &str) -> Option<String> {
    std::process::Command::new("gsettings")
        .args(["get", "org.gnome.desktop.interface", key])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|value| value.trim().trim_matches('\'').to_owned())
        .filter(|value| !value.is_empty())
}

fn load_gtk_css(
    path: &Path,
    definitions: &mut HashMap<String, String>,
    visited: &mut HashSet<PathBuf>,
) {
    let path = path.canonicalize().unwrap_or_else(|_| path.to_owned());
    if !visited.insert(path.clone()) {
        return;
    }
    let Ok(css) = fs::read_to_string(&path) else {
        return;
    };
    for line in css.lines().map(str::trim) {
        if let Some(import) = css_import(line) {
            let imported = path.parent().unwrap_or_else(|| Path::new(".")).join(import);
            load_gtk_css(&imported, definitions, visited);
        }
        if let Some(value) = line.strip_prefix("@define-color ") {
            if let Some((name, value)) = value.trim_end_matches(';').split_once(char::is_whitespace)
            {
                definitions.insert(normalize_color_name(name), value.trim().to_owned());
            }
        } else if let Some(value) = line.strip_prefix("--")
            && let Some((name, value)) = value.split_once(':')
        {
            definitions.insert(
                normalize_color_name(name),
                value.trim().trim_end_matches(';').to_owned(),
            );
        }
    }
}

fn css_import(line: &str) -> Option<&str> {
    let value = line.strip_prefix("@import")?.trim();
    let value = value
        .strip_prefix("url(")?
        .trim_end_matches(';')
        .trim_end_matches(')');
    Some(value.trim().trim_matches(['\'', '"']))
}

fn normalize_color_name(name: &str) -> String {
    name.trim_start_matches('-').replace('-', "_")
}

fn resolve_first(definitions: &HashMap<String, String>, names: &[&str]) -> Option<[u8; 3]> {
    names
        .iter()
        .find_map(|name| resolve_color(definitions, name, 0))
}

fn resolve_color(
    definitions: &HashMap<String, String>,
    name: &str,
    depth: usize,
) -> Option<[u8; 3]> {
    if depth > 12 {
        return None;
    }
    let value = definitions.get(&normalize_color_name(name))?.trim();
    if let Some(alias) = value.strip_prefix('@') {
        return resolve_color(definitions, alias, depth + 1);
    }
    if let Some(alias) = value
        .strip_prefix("var(")
        .and_then(|value| value.strip_suffix(')'))
    {
        return resolve_color(definitions, alias.trim(), depth + 1);
    }
    parse_css_color(value)
}

fn parse_css_color(value: &str) -> Option<[u8; 3]> {
    let value = value.trim();
    if let Some(hex) = value.strip_prefix('#') {
        return match hex.len() {
            3 => Some([
                u8::from_str_radix(&hex[0..1].repeat(2), 16).ok()?,
                u8::from_str_radix(&hex[1..2].repeat(2), 16).ok()?,
                u8::from_str_radix(&hex[2..3].repeat(2), 16).ok()?,
            ]),
            6 | 8 => Some([
                u8::from_str_radix(&hex[0..2], 16).ok()?,
                u8::from_str_radix(&hex[2..4], 16).ok()?,
                u8::from_str_radix(&hex[4..6], 16).ok()?,
            ]),
            _ => None,
        };
    }
    let components = value
        .strip_prefix("rgb(")
        .or_else(|| value.strip_prefix("rgba("))?
        .split_once(')')?
        .0
        .split(',')
        .take(3)
        .map(|part| part.trim().parse::<u8>().ok())
        .collect::<Option<Vec<_>>>()?;
    (components.len() == 3).then(|| [components[0], components[1], components[2]])
}

fn clear_rect(data: &mut [u8], width: u32, height: u32, rect: (u32, u32, u32, u32)) {
    for y in rect.1.saturating_sub(2)..(rect.1 + rect.3 + 2).min(height) {
        for x in rect.0.saturating_sub(2)..(rect.0 + rect.2 + 2).min(width) {
            let i = (y as usize * width as usize + x as usize) * 4;
            data[i..i + 4].fill(0);
        }
    }
}

// 定位十字线
fn draw_pos_line(
    data: &mut [u8],
    width: u32,
    height: u32,
    rect: (u32, u32, u32, u32), // 要画线的矩形
    thickness: u32,             // 线的厚度
    color: [u8; 4],
) {
    if rect.2 == 0 || rect.3 == 0 || thickness == 0 {
        return;
    }

    // 横线
    let hx: u32 = rect.0;
    let hy: u32 = rect.1 + (rect.3 - thickness) / 2;

    // 垂直线
    let vx: u32 = rect.0 + (rect.2 - thickness) / 2;
    let vy: u32 = rect.1;

    fill_rect(data, width, height, (hx, hy, rect.2, thickness), color);
    fill_rect(data, width, height, (vx, vy, thickness, rect.3), color);
}

fn draw_border_lines(
    data: &mut [u8],
    width: u32,
    height: u32,
    rect: (u32, u32, u32, u32),
    thickness: u32,
    color: [u8; 4],
) {
    if rect.2 == 0 || rect.3 == 0 || thickness == 0 {
        return;
    }
    let thickness = thickness.min(rect.2).min(rect.3);
    fill_rect(
        data,
        width,
        height,
        (rect.0, rect.1, rect.2, thickness),
        color,
    );
    fill_rect(
        data,
        width,
        height,
        (
            rect.0,
            rect.1.saturating_add(rect.3).saturating_sub(thickness),
            rect.2,
            thickness,
        ),
        color,
    );
    fill_rect(
        data,
        width,
        height,
        (rect.0, rect.1, thickness, rect.3),
        color,
    );
    fill_rect(
        data,
        width,
        height,
        (
            rect.0.saturating_add(rect.2).saturating_sub(thickness),
            rect.1,
            thickness,
            rect.3,
        ),
        color,
    );
}

fn draw_selection_border(
    data: &mut [u8],
    width: u32,
    height: u32,
    rect: (u32, u32, u32, u32),
    theme: Theme,
) {
    let left = u32::from(rect.0 > 0);
    let top = u32::from(rect.1 > 0);
    let right = u32::from(rect.0.saturating_add(rect.2) < width);
    let bottom = u32::from(rect.1.saturating_add(rect.3) < height);
    let keyline = (
        rect.0.saturating_sub(left),
        rect.1.saturating_sub(top),
        rect.2.saturating_add(left).saturating_add(right),
        rect.3.saturating_add(top).saturating_add(bottom),
    );
    draw_border_lines(data, width, height, keyline, 1, [0, 0, 0, 150]);
    draw_border_lines(data, width, height, rect, 2, theme.accent);

    let handle = 16.min(rect.2).min(rect.3);
    if handle == 0 {
        return;
    }
    let thick = 4.min(handle);
    let right_x = rect.0 + rect.2 - handle;
    let right_edge = rect.0 + rect.2 - thick;
    let bottom_y = rect.1 + rect.3 - handle;
    let bottom_edge = rect.1 + rect.3 - thick;
    for corner in [
        (rect.0, rect.1, handle, thick),
        (rect.0, rect.1, thick, handle),
        (right_x, rect.1, handle, thick),
        (right_edge, rect.1, thick, handle),
        (rect.0, bottom_edge, handle, thick),
        (rect.0, bottom_y, thick, handle),
        (right_x, bottom_edge, handle, thick),
        (right_edge, bottom_y, thick, handle),
    ] {
        fill_rect(data, width, height, corner, theme.accent);
    }
}

fn draw_outside_border(
    data: &mut [u8],
    width: u32,
    height: u32,
    rect: (u32, u32, u32, u32),
    color: [u8; 4],
) {
    let x_end = rect.0.saturating_add(rect.2).min(width);
    let y_end = rect.1.saturating_add(rect.3).min(height);
    for offset in 1..=2 {
        if let Some(y) = rect.1.checked_sub(offset) {
            for x in rect.0..x_end {
                put_pixel(data, width, x, y, color);
            }
        }
        if let Some(y) = y_end.checked_add(offset - 1).filter(|y| *y < height) {
            for x in rect.0..x_end {
                put_pixel(data, width, x, y, color);
            }
        }
        if let Some(x) = rect.0.checked_sub(offset) {
            for y in rect.1..y_end {
                put_pixel(data, width, x, y, color);
            }
        }
        if let Some(x) = x_end.checked_add(offset - 1).filter(|x| *x < width) {
            for y in rect.1..y_end {
                put_pixel(data, width, x, y, color);
            }
        }
    }
}

fn draw_label(
    data: &mut [u8],
    width: u32,
    height: u32,
    rect: (u32, u32, u32, u32),
    text: &str,
    theme: Theme,
) {
    let text_width = text.len() as u32 * 6;
    let chip_width = text_width + 16;
    let chip_height = 15;
    let chip_x = (rect.0 + rect.2 / 2)
        .saturating_sub(chip_width / 2)
        .min(width.saturating_sub(chip_width));
    let chip_y = if rect.1 + rect.3 + 10 + chip_height <= height {
        rect.1 + rect.3 + 10
    } else {
        rect.1.saturating_sub(chip_height + 10)
    };
    fill_rounded_rect(
        data,
        width,
        height,
        (chip_x, chip_y + 2, chip_width, chip_height),
        7,
        [0, 0, 0, 90],
    );
    fill_rounded_rect(
        data,
        width,
        height,
        (chip_x, chip_y, chip_width, chip_height),
        7,
        theme.background,
    );
    draw_text(
        data,
        width,
        height,
        chip_x + 8,
        chip_y + 4,
        text,
        theme.text,
    );
}

fn draw_hud(
    data: &mut [u8],
    width: u32,
    height: u32,
    cursor: bool,
    no_confirm: bool,
    scroll: bool,
    magnifier: bool,
    float: FloatMode,
    theme: Theme,
) {
    let capture_key = if no_confirm {
        "release"
    } else if scroll {
        "space"
    } else {
        "enter"
    };
    let cursor_desc = if cursor { "hide cursor" } else { "show cursor" };
    let capture_desc = if scroll { "scroll" } else { "capture" };
    let mut items = vec![(capture_key, capture_desc), ("p", cursor_desc)];
    items.extend(float.hint());
    if magnifier {
        items.push(("tab", "format"));
    }
    items.push(("esc", "cancel"));
    draw_hint_items(data, width, height, &items, theme);
}

fn draw_magnifier_hud(data: &mut [u8], width: u32, height: u32, theme: Theme) {
    let items = [("tab", "format"), ("click", "copy"), ("esc", "exit")];
    draw_hint_items(data, width, height, &items, theme);
}

fn hint_items_width(items: &[(&str, &str)]) -> u32 {
    items
        .iter()
        .map(|(key, desc)| bold_text_width(key) + 6 + text_width(desc))
        .sum::<u32>()
        + items.len().saturating_sub(1) as u32 * 18
}

fn draw_hint_items(data: &mut [u8], width: u32, height: u32, items: &[(&str, &str)], theme: Theme) {
    let full_width = hint_items_width(items);
    let compact = full_width.saturating_add(24) > width;
    let compact_items: Vec<(&str, &str)> = if compact {
        items.iter().map(|(key, _)| (*key, "")).collect()
    } else {
        Vec::new()
    };
    let content_width = if compact {
        hint_items_width(&compact_items)
    } else {
        full_width
    };
    let bar_width = content_width.saturating_add(24).min(width);
    let x = (width - bar_width) / 2;
    let y = height.saturating_sub(34);
    draw_hint_bar_background(data, width, height, (x, y, bar_width, 24), theme);
    let mut text_x = x + 12;
    for (index, (key, desc)) in items.iter().enumerate() {
        let desc: &str = if compact { "" } else { desc };
        text_x = draw_hint_item(data, width, height, text_x, y + 8, key, desc, theme);
        if index + 1 < items.len() {
            text_x += 18;
        }
    }
}

fn scroll_bar_geometry(
    width: u32,
    height: u32,
    avoid: PixelRect,
    float: FloatMode,
) -> Option<PixelRect> {
    if width == 0 || height == 0 {
        return None;
    }
    let float_width = float
        .hint()
        .map_or(0, |hint| hint_items_width(&[hint]) + 18);
    let bar_width = (300 + float_width).min(width);
    let bar_height = 24.min(height);
    let x = (width - bar_width) / 2;
    let bottom = (
        x,
        height.saturating_sub(bar_height.saturating_add(24)),
        bar_width,
        bar_height,
    );
    let avoid = expand_rect(avoid, width, height, 3);
    if !rects_overlap(bottom, avoid) {
        return Some(bottom);
    }

    let top = (
        x,
        24.min(height.saturating_sub(bar_height)),
        bar_width,
        bar_height,
    );
    (!rects_overlap(top, avoid)).then_some(top)
}

fn expand_rect(rect: PixelRect, width: u32, height: u32, padding: u32) -> PixelRect {
    let x = rect.0.saturating_sub(padding);
    let y = rect.1.saturating_sub(padding);
    let right = rect
        .0
        .saturating_add(rect.2)
        .saturating_add(padding)
        .min(width);
    let bottom = rect
        .1
        .saturating_add(rect.3)
        .saturating_add(padding)
        .min(height);
    (x, y, right.saturating_sub(x), bottom.saturating_sub(y))
}

fn rects_overlap(left: PixelRect, right: PixelRect) -> bool {
    left.0 < right.0.saturating_add(right.2)
        && left.0.saturating_add(left.2) > right.0
        && left.1 < right.1.saturating_add(right.3)
        && left.1.saturating_add(left.3) > right.1
}

fn draw_scroll_bar(
    data: &mut [u8],
    width: u32,
    height: u32,
    bar: PixelRect,
    shots: usize,
    rows: usize,
    float: FloatMode,
    theme: Theme,
) {
    draw_hint_bar_background(data, width, height, bar, theme);
    let mut text_x = bar.0 + 12;
    for (_, (key, desc), rect) in scroll_buttons(bar, float) {
        text_x = draw_hint_item(data, width, height, rect.0, bar.1 + 8, key, desc, theme) + 18;
    }
    draw_text(
        data,
        width,
        height,
        text_x,
        bar.1 + 8,
        &format!("{shots} shots {rows}px"),
        theme.text,
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScrollAction {
    Done,
    Float,
    Cancel,
}

fn scroll_bar_hit(bar: PixelRect, position: (f64, f64), float: FloatMode) -> Option<ScrollAction> {
    let (x, y) = (position.0 as u32, position.1 as u32);
    scroll_buttons(bar, float)
        .find(|(_, _, rect)| point_in_rect(x, y, *rect))
        .map(|(action, _, _)| action)
}

fn scroll_buttons(
    bar: PixelRect,
    float: FloatMode,
) -> impl Iterator<Item = (ScrollAction, (&'static str, &'static str), PixelRect)> {
    let mut x = bar.0 + 12;
    [
        Some((ScrollAction::Done, ("enter", "done"))),
        float.hint().map(|hint| (ScrollAction::Float, hint)),
        Some((ScrollAction::Cancel, ("esc", "cancel"))),
    ]
    .into_iter()
    .flatten()
    .map(move |(action, hint)| {
        let width = hint_items_width(&[hint]);
        let rect = (x, bar.1, width, bar.3);
        x += width + 18;
        (action, hint, rect)
    })
}

fn point_in_rect(x: u32, y: u32, rect: (u32, u32, u32, u32)) -> bool {
    x >= rect.0
        && x < rect.0.saturating_add(rect.2)
        && y >= rect.1
        && y < rect.1.saturating_add(rect.3)
}

fn draw_hint_bar_background(
    data: &mut [u8],
    width: u32,
    height: u32,
    rect: (u32, u32, u32, u32),
    theme: Theme,
) {
    fill_rounded_rect(data, width, height, rect, 6, theme.background);
}

#[allow(clippy::too_many_arguments)]
fn draw_hint_item(
    data: &mut [u8],
    width: u32,
    height: u32,
    x: u32,
    y: u32,
    key: &str,
    description: &str,
    theme: Theme,
) -> u32 {
    draw_text_bold(data, width, height, x, y, key, theme.accent);
    let description_x = x + bold_text_width(key) + 6;
    draw_text(
        data,
        width,
        height,
        description_x,
        y,
        description,
        theme.text,
    );
    description_x + text_width(description)
}

pub(crate) fn fill_rect(
    data: &mut [u8],
    width: u32,
    height: u32,
    rect: (u32, u32, u32, u32),
    color: [u8; 4],
) {
    for y in rect.1..(rect.1 + rect.3).min(height) {
        for x in rect.0..(rect.0 + rect.2).min(width) {
            put_pixel(data, width, x, y, color);
        }
    }
}

pub(crate) fn fill_rounded_rect(
    data: &mut [u8],
    width: u32,
    height: u32,
    rect: (u32, u32, u32, u32),
    radius: u32,
    color: [u8; 4],
) {
    if rect.2 == 0 || rect.3 == 0 {
        return;
    }
    let radius = radius.min(rect.2 / 2).min(rect.3 / 2);
    if radius == 0 {
        fill_rect(data, width, height, rect, color);
        return;
    }
    for row in 0..rect.3 {
        let dy = if row < radius {
            radius - row
        } else if row >= rect.3 - radius {
            row - (rect.3 - radius - 1)
        } else {
            0
        };
        let mut inset = 0;
        if dy > 0 {
            inset = radius;
            for candidate in 0..=radius {
                let dx = radius - candidate;
                if dx * dx + dy * dy <= radius * radius {
                    inset = candidate;
                    break;
                }
            }
        }
        fill_rect(
            data,
            width,
            height,
            (
                rect.0 + inset,
                rect.1 + row,
                rect.2.saturating_sub(inset * 2),
                1,
            ),
            color,
        );
    }
}
pub(crate) fn put_pixel(data: &mut [u8], width: u32, x: u32, y: u32, color: [u8; 4]) {
    let i = (y as usize * width as usize + x as usize) * 4;
    data[i..i + 4].copy_from_slice(&color);
}
pub(crate) fn draw_text(
    data: &mut [u8],
    width: u32,
    height: u32,
    x: u32,
    y: u32,
    text: &str,
    color: [u8; 4],
) {
    draw_text_weight(data, (width, height), (x, y), text, color, false);
}

pub(crate) fn draw_text_scaled(
    data: &mut [u8],
    width: u32,
    height: u32,
    x: u32,
    y: u32,
    text: &str,
    color: [u8; 4],
    scale: f64,
) {
    if scale <= 0.0 || !scale.is_finite() {
        return;
    }
    let advance = 6.0 * scale;
    for (index, ch) in text.chars().enumerate() {
        let glyph = glyph(ch);
        for (row, bits) in glyph.into_iter().enumerate() {
            let top = y + (row as f64 * scale).round() as u32;
            let bottom = y + ((row + 1) as f64 * scale).round() as u32;
            for col in 0..5 {
                if bits & (1 << (4 - col)) == 0 {
                    continue;
                }
                let left = x + (index as f64 * advance + col as f64 * scale).round() as u32;
                let right = x + (index as f64 * advance + (col + 1) as f64 * scale).round() as u32;
                for py in top..bottom {
                    for px in left..right.max(left + 1) {
                        if px < width && py < height {
                            put_pixel(data, width, px, py, color);
                        }
                    }
                }
            }
        }
    }
}
fn draw_text_bold(
    data: &mut [u8],
    width: u32,
    height: u32,
    x: u32,
    y: u32,
    text: &str,
    color: [u8; 4],
) {
    draw_text_weight(data, (width, height), (x, y), text, color, true);
}
fn draw_text_weight(
    data: &mut [u8],
    size: (u32, u32),
    position: (u32, u32),
    text: &str,
    color: [u8; 4],
    bold: bool,
) {
    let (width, height) = size;
    let (x, y) = position;
    let advance = if bold { 7 } else { 6 };
    for (index, ch) in text.chars().enumerate() {
        let glyph = glyph(ch);
        for (row, bits) in glyph.into_iter().enumerate() {
            for col in 0..5 {
                if bits & (1 << (4 - col)) != 0 {
                    let px = x + index as u32 * advance + col;
                    let py = y + row as u32;
                    if px < width && py < height {
                        put_pixel(data, width, px, py, color);
                    }
                    if bold && px + 1 < width && py < height {
                        put_pixel(data, width, px + 1, py, color);
                    }
                }
            }
        }
    }
}
pub(crate) fn text_width(text: &str) -> u32 {
    text.chars().count() as u32 * 6
}

pub(crate) fn text_width_scaled(text: &str, scale: f64) -> u32 {
    if scale <= 0.0 || !scale.is_finite() {
        return 0;
    }
    (text.chars().count() as f64 * 6.0 * scale).round() as u32
}
fn bold_text_width(text: &str) -> u32 {
    text.chars().count() as u32 * 7
}
fn glyph(ch: char) -> [u8; 7] {
    match ch {
        '#' => [10, 31, 10, 10, 31, 10, 0],
        '0' => [14, 17, 19, 21, 25, 17, 14],
        '1' => [4, 12, 4, 4, 4, 4, 14],
        '2' => [14, 17, 1, 2, 4, 8, 31],
        '3' => [30, 1, 1, 14, 1, 1, 30],
        '4' => [2, 6, 10, 18, 31, 2, 2],
        '5' => [31, 16, 16, 30, 1, 1, 30],
        '6' => [14, 16, 16, 30, 17, 17, 14],
        '7' => [31, 1, 2, 4, 8, 8, 8],
        '8' => [14, 17, 17, 14, 17, 17, 14],
        '9' => [14, 17, 17, 15, 1, 1, 14],
        'A' => [14, 17, 17, 31, 17, 17, 17],
        'B' => [30, 17, 17, 30, 17, 17, 30],
        'C' => [14, 17, 16, 16, 16, 17, 14],
        'D' => [30, 17, 17, 17, 17, 17, 30],
        'E' => [31, 16, 16, 30, 16, 16, 31],
        'F' => [31, 16, 16, 30, 16, 16, 16],
        'G' => [14, 17, 16, 23, 17, 17, 14],
        'H' => [17, 17, 17, 31, 17, 17, 17],
        'L' => [16, 16, 16, 16, 16, 16, 31],
        'R' => [30, 17, 17, 30, 20, 18, 17],
        'S' => [15, 16, 16, 14, 1, 1, 30],
        'a' => [0, 14, 1, 15, 17, 19, 13],
        'b' => [16, 16, 30, 17, 17, 17, 30],
        'c' => [0, 14, 17, 16, 16, 17, 14],
        'd' => [1, 1, 15, 17, 17, 19, 13],
        'e' => [0, 14, 17, 31, 16, 17, 14],
        'f' => [6, 8, 8, 28, 8, 8, 8],
        'g' => [0, 14, 17, 17, 15, 1, 14],
        'h' => [16, 16, 30, 17, 17, 17, 17],
        'i' => [4, 0, 12, 4, 4, 4, 14],
        'k' => [16, 16, 18, 20, 24, 20, 18],
        'l' => [12, 4, 4, 4, 4, 4, 14],
        'm' => [0, 26, 21, 21, 21, 21, 21],
        'n' => [0, 30, 17, 17, 17, 17, 17],
        'o' => [0, 14, 17, 17, 17, 17, 14],
        'p' => [0, 30, 17, 17, 30, 16, 16],
        'r' => [0, 22, 25, 16, 16, 16, 16],
        's' => [0, 15, 16, 14, 1, 1, 30],
        't' => [8, 28, 8, 8, 8, 9, 6],
        'u' => [0, 17, 17, 17, 17, 19, 13],
        'w' => [0, 17, 17, 21, 21, 21, 10],
        'x' => [0, 17, 10, 4, 10, 17, 0],
        'y' => [0, 17, 17, 17, 15, 1, 14],
        '(' => [2, 4, 8, 8, 8, 4, 2],
        ')' => [8, 4, 2, 2, 2, 4, 8],
        ',' => [0, 0, 0, 0, 0, 4, 8],
        '%' => [25, 26, 4, 8, 22, 6, 0],
        '.' => [0, 0, 0, 0, 0, 12, 12],
        ' ' => [0; 7],
        _ => [0; 7],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magnifier_rect_is_clamped_to_the_output() {
        for pointer in [
            (-10.0, -10.0),
            (0.0, 0.0),
            (1919.0, 1079.0),
            (5000.0, 5000.0),
        ] {
            let (x, y, width, height) = magnifier_rect(pointer, 1920, 1080, 64, 20).unwrap();
            assert_eq!((width, height), (64, 64));
            assert!(x + width <= 1920);
            assert!(y + height <= 1080);
        }
    }

    #[test]
    fn magnifier_rect_is_skipped_on_outputs_smaller_than_the_loupe() {
        assert_eq!(magnifier_rect((0.0, 0.0), 63, 1080, 64, 20), None);
        assert_eq!(magnifier_rect((0.0, 0.0), 1920, 63, 64, 20), None);
    }

    #[test]
    fn magnifier_zoom_maps_to_integer_source_pixels() {
        assert_eq!(magnifier_source_size(60, 1), 60);
        assert_eq!(magnifier_source_size(60, 2), 30);
        assert_eq!(magnifier_source_size(60, 3), 20);
        assert_eq!(magnifier_source_size(60, 4), 15);
        assert_eq!(magnifier_source_size(60, 5), 12);
    }

    #[test]
    fn capture_rect_maps_logical_pointer_to_physical_source() {
        assert_eq!(
            capture_rect((100.0, 100.0), 32, 800, 600, 1600, 1200),
            Some(CaptureRect {
                x: 168,
                y: 168,
                width: 64,
                height: 64,
            })
        );
        assert_eq!(
            capture_rect((100.0, 100.0), 32, 1024, 576, 1280, 720),
            Some(CaptureRect {
                x: 105,
                y: 105,
                width: 40,
                height: 40,
            })
        );
    }

    #[test]
    fn capture_rect_stays_inside_the_source_at_edges() {
        assert_eq!(
            capture_rect((0.0, 0.0), 32, 800, 600, 1600, 1200),
            Some(CaptureRect {
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            })
        );
        assert_eq!(
            capture_rect((800.0, 600.0), 32, 800, 600, 1600, 1200),
            Some(CaptureRect {
                x: 1536,
                y: 1136,
                width: 64,
                height: 64,
            })
        );
    }

    #[test]
    fn pointer_maps_to_the_original_source_pixel() {
        assert_eq!(
            map_pointer_to_source(100, 100, 800, 600, 1600, 1200),
            Some((200, 200))
        );
        assert_eq!(
            map_pointer_to_source(799, 599, 800, 600, 1600, 1200),
            Some((1598, 1198))
        );
        assert_eq!(map_pointer_to_source(0, 0, 0, 600, 1600, 1200), None);
    }

    #[test]
    fn pixel_sampling_rejects_out_of_bounds_coordinates() {
        let mut data = vec![0; 2 * 2 * 4];
        data[..4].copy_from_slice(&[1, 2, 3, 4]);
        assert_eq!(pixel_at(&data, 2, 2, 0, 0), Some([1, 2, 3, 4]));
        assert_eq!(pixel_at(&data, 2, 2, 2, 0), None);
        assert_eq!(pixel_at(&data, 2, 2, 0, 2), None);
    }

    #[test]
    fn hex_color_is_uppercase_and_always_opaque() {
        assert_eq!(hex_color([0xAB, 0xCD, 0xEF, 255]), "#ABCDEF");
        assert_eq!(hex_color([0xAB, 0xCD, 0xEF, 0x78]), "#ABCDEF");
    }

    #[test]
    fn rgb_color_uses_css_syntax() {
        assert_eq!(
            format_color([0x12, 0x34, 0x56, 255], ColorFormat::Rgb, false),
            "RGB(18, 52, 86)"
        );
        assert_eq!(
            format_color([0x12, 0x34, 0x56, 0x78], ColorFormat::Rgb, false),
            "RGB(18, 52, 86)"
        );
        assert_eq!(
            format_color([0x12, 0x34, 0x56, 0x78], ColorFormat::Rgb, true),
            "RGB(18,52,86)"
        );
    }

    #[test]
    fn hsl_color_uses_css_syntax_and_standard_conversion() {
        assert_eq!(
            format_color([0x12, 0x34, 0x56, 255], ColorFormat::Hsl, false),
            "HSL(210.00, 65.38%, 20.39%)"
        );
        assert_eq!(
            format_color([0x12, 0x34, 0x56, 0x78], ColorFormat::Hsl, false),
            "HSL(210.00, 65.38%, 20.39%)"
        );
        assert_eq!(
            format_color([0x12, 0x34, 0x56, 0x78], ColorFormat::Hsl, true),
            "HSL(210.00,65.38%,20.39%)"
        );
        assert_eq!(
            format_color([128, 128, 128, 255], ColorFormat::Hsl, false),
            "HSL(0.00, 0.00%, 50.20%)"
        );
    }

    #[test]
    fn hsl_conversion_wraps_primary_and_secondary_hues() {
        assert_eq!(rgb_to_hsl([255, 0, 0]), (0.0, 100.0, 50.0));
        assert_eq!(rgb_to_hsl([0, 255, 0]), (120.0, 100.0, 50.0));
        assert_eq!(rgb_to_hsl([0, 0, 255]), (240.0, 100.0, 50.0));
        assert_eq!(rgb_to_hsl([255, 0, 255]), (300.0, 100.0, 50.0));
    }

    #[test]
    fn color_badge_uses_compact_text_only_when_needed() {
        let color = [0x12, 0x34, 0x56, 0x78];
        let full = format_color(color, ColorFormat::Hsl, false);
        let compact = format_color(color, ColorFormat::Hsl, true);
        assert!(color_badge_fits((0, 0, 64, 64), 200, &full));
        assert!(!color_badge_fits((0, 0, 64, 64), 190, &full));
        assert!(color_badge_fits((0, 0, 64, 64), 190, &compact));
    }

    #[test]
    fn color_badge_stays_inside_the_output() {
        for magnifier in [
            (0, 0, 64, 64),
            (1856, 0, 64, 64),
            (0, 1016, 64, 64),
            (1856, 1016, 64, 64),
        ] {
            let (block, label) = color_badge_layout(magnifier, 1920, 1080, "#12345678");
            assert!(block.0 + block.2 <= 1920);
            assert!(block.1 + block.3 <= 1080);
            assert!(label.background.0 + label.background.2 <= 1920);
            assert!(label.background.1 + label.background.3 <= 1080);
        }
        let (block, label) = color_badge_layout((0, 0, 64, 64), 100, 50, "#12345678");
        assert!(block.0 + block.2 <= 100);
        assert!(block.1 + block.3 <= 50);
        assert!(label.background.0 + label.background.2 <= 100);
        assert!(label.background.1 + label.background.3 <= 50);
    }

    #[test]
    fn color_label_glyphs_cover_all_supported_formats() {
        for format in [ColorFormat::Hex, ColorFormat::Rgb, ColorFormat::Hsl] {
            for alpha in [255, 120] {
                let text = format_color([0x12, 0x34, 0x56, alpha], format, false);
                for ch in text.chars().filter(|ch| *ch != ' ') {
                    let glyph = glyph(ch);
                    assert!(
                        glyph.iter().any(|row| *row != 0),
                        "missing glyph for {ch} in {text}"
                    );
                }
            }
        }
    }

    #[test]
    fn magnifier_hint_glyphs_are_visible() {
        for ch in "tabformatclickcopyescexit".chars() {
            let glyph = glyph(ch);
            assert!(glyph.iter().any(|row| *row != 0), "missing glyph for {ch}");
        }
    }

    #[test]
    fn color_format_cycles_hex_rgb_hsl() {
        assert_eq!(ColorFormat::Hex.next(), ColorFormat::Rgb);
        assert_eq!(ColorFormat::Rgb.next(), ColorFormat::Hsl);
        assert_eq!(ColorFormat::Hsl.next(), ColorFormat::Hex);
    }

    #[test]
    fn selection_is_clamped_and_inclusive() {
        let selection = Selection {
            anchor: (-5.0, 4.0),
            current: (12.0, 20.0),
            present: true,
            ..Selection::default()
        };
        assert_eq!(selection_rect(&selection, 10, 10), (0, 4, 10, 6));
    }
    #[test]
    fn toolbar_hit_testing() {
        use ScrollAction::{Cancel, Done, Float};
        for (mode, expected) in [
            (FloatMode::Available, vec![Done, Float, Cancel]),
            (FloatMode::Requested, vec![Done, Float, Cancel]),
            (FloatMode::Unavailable, vec![Done, Cancel]),
        ] {
            let bar = scroll_bar_geometry(800, 600, (200, 100, 400, 200), mode).unwrap();
            let hits: Vec<_> = scroll_buttons(bar, mode)
                .map(|(_, _, (x, y, w, h))| {
                    scroll_bar_hit(bar, ((x + w / 2) as f64, (y + h / 2) as f64), mode).unwrap()
                })
                .collect();
            assert_eq!(hits, expected);
            assert_eq!(scroll_bar_hit(bar, (0.0, 0.0), mode), None);
        }
    }

    #[test]
    fn scroll_hint_bar_uses_shared_rounded_theme_style() {
        let width = 400;
        let height = 100;
        let theme = Theme {
            background: [21, 31, 41, 245],
            text: [231, 232, 233, 255],
            accent: [81, 151, 221, 255],
        };
        let mut pixels = vec![0; width as usize * height as usize * 4];
        let mode = FloatMode::Available;
        let bar = scroll_bar_geometry(width, height, (50, 10, 100, 30), mode).unwrap();
        draw_scroll_bar(&mut pixels, width, height, bar, 12, 3456, mode, theme);
        let corner = (bar.1 as usize * width as usize + bar.0 as usize) * 4;
        let background =
            ((bar.1 + bar.3 / 2) as usize * width as usize + (bar.0 + bar.2 / 2) as usize) * 4;
        assert_eq!(&pixels[corner..corner + 4], &[0, 0, 0, 0]);
        assert_eq!(&pixels[background..background + 4], &theme.background);
        assert!(pixels.chunks_exact(4).any(|pixel| pixel == theme.accent));
    }

    #[test]
    fn scroll_bar_moves_above_a_bottom_capture_region() {
        let capture = (100, 450, 600, 140);
        let bar = scroll_bar_geometry(800, 600, capture, FloatMode::Available).unwrap();
        assert_eq!(bar.1, 24);
        assert!(!rects_overlap(bar, expand_rect(capture, 800, 600, 3)));
    }

    #[test]
    fn scroll_bar_is_hidden_when_the_capture_region_fills_the_output() {
        assert_eq!(
            scroll_bar_geometry(800, 600, (0, 0, 800, 600), FloatMode::Available),
            None
        );
    }

    #[test]
    fn scroll_border_never_touches_capture_area() {
        let width = 40;
        let height = 30;
        let rect = (8, 6, 20, 15);
        let mut pixels = vec![0; width as usize * height as usize * 4];
        draw_outside_border(&mut pixels, width, height, rect, [255, 255, 255, 255]);
        for y in rect.1..rect.1 + rect.3 {
            for x in rect.0..rect.0 + rect.2 {
                let index = (y as usize * width as usize + x as usize) * 4;
                assert_eq!(&pixels[index..index + 4], &[0, 0, 0, 0]);
            }
        }
    }

    #[test]
    fn rounded_chip_preserves_transparent_corners() {
        let width = 40;
        let height = 24;
        let mut pixels = vec![0; width as usize * height as usize * 4];
        let color = [12, 34, 56, 242];
        fill_rounded_rect(&mut pixels, width, height, (5, 4, 24, 15), 7, color);
        let corner = (4usize * width as usize + 5) * 4;
        let center = (11usize * width as usize + 17) * 4;
        assert_eq!(&pixels[corner..corner + 4], &[0, 0, 0, 0]);
        assert_eq!(&pixels[center..center + 4], &color);
    }

    #[test]
    fn selection_border_uses_theme_accent() {
        let width = 48;
        let height = 36;
        let mut pixels = vec![0; width as usize * height as usize * 4];
        let theme = Theme {
            accent: [9, 81, 173, 255],
            ..Theme::default()
        };
        draw_selection_border(&mut pixels, width, height, (8, 7, 24, 18), theme);
        let top_left = (7usize * width as usize + 8) * 4;
        assert_eq!(&pixels[top_left..top_left + 4], &theme.accent);
    }

    #[test]
    fn gtk_color_aliases_and_css_variables_are_resolved() {
        let mut definitions = HashMap::new();
        definitions.insert("accent_bg_color".into(), "#8dcdff".into());
        definitions.insert("theme_selected_bg_color".into(), "@accent_bg_color".into());
        definitions.insert(
            "selection_color".into(),
            "var(--theme-selected-bg-color)".into(),
        );
        assert_eq!(
            resolve_color(&definitions, "selection_color", 0),
            Some([0x8d, 0xcd, 0xff])
        );
        assert_eq!(parse_css_color("#abc"), Some([0xaa, 0xbb, 0xcc]));
        assert_eq!(parse_css_color("rgba(12, 34, 56, 0.5)"), Some([12, 34, 56]));
    }

    #[test]
    fn qtct_active_palette_uses_window_text_and_highlight_roles() {
        let ini = parse_ini(
            "[ColorScheme]\n\
             active_colors=#fff0f1f2,#ff010101,#ff020202,#ff030303,#ff040404,\
             #ff050505,#ff060606,#ff070707,#ff080808,#ff090909,#ff202122,\
             #ff111111,#ff336699\n",
        );
        let theme = theme_from_qt_ini(&ini).unwrap();
        assert_eq!(theme.background, [0x20, 0x21, 0x22, 245]);
        assert_eq!(theme.text, [0xf0, 0xf1, 0xf2, 255]);
        assert_eq!(theme.accent, [0x33, 0x66, 0x99, 255]);
    }

    #[test]
    fn kde_color_groups_are_parsed_case_insensitively() {
        let ini = parse_ini(
            "[Colors:Window]\nBackgroundNormal=32, 33, 34\nForegroundNormal=240,241,242\n\
             [Colors:Selection]\nBackgroundNormal=51,102,153\n",
        );
        let theme = theme_from_qt_ini(&ini).unwrap();
        assert_eq!(theme.background, [32, 33, 34, 245]);
        assert_eq!(theme.text, [240, 241, 242, 255]);
        assert_eq!(theme.accent, [51, 102, 153, 255]);
        assert_eq!(parse_qt_color("#80112233"), Some([0x11, 0x22, 0x33]));
    }

    #[test]
    fn qtct_relative_palette_path_is_resolved_from_config() {
        assert_eq!(
            resolve_qtct_palette_path(
                "colors/dark.conf",
                Path::new("/home/test/.config/qt6ct/qt6ct.conf"),
                Some(Path::new("/home/test")),
            ),
            Some(PathBuf::from("/home/test/.config/qt6ct/colors/dark.conf"))
        );
    }

    #[test]
    fn shortcut_text_is_rendered_with_a_heavier_weight() {
        let width = 80;
        let height = 12;
        let mut regular = vec![0; width as usize * height as usize * 4];
        let mut bold = regular.clone();
        draw_text(&mut regular, width, height, 0, 0, "enter", [1, 2, 3, 255]);
        draw_text_bold(&mut bold, width, height, 0, 0, "enter", [1, 2, 3, 255]);
        let regular_pixels = regular
            .chunks_exact(4)
            .filter(|pixel| pixel[3] != 0)
            .count();
        let bold_pixels = bold.chunks_exact(4).filter(|pixel| pixel[3] != 0).count();
        assert!(bold_pixels > regular_pixels);
    }
}
