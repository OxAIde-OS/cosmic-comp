// SPDX-License-Identifier: GPL-3.0-only

use crate::{
    backend::render,
    config::ScreenFilter,
    shell::{Devices, SeatExt},
    state::{BackendData, Common},
    utils::prelude::*,
};
use anyhow::{Context, Result, anyhow};
use cosmic_comp_config::output::comp::{OutputConfig, TransformDef};
use smithay::{
    backend::{
        drm::NodeType,
        egl::EGLDevice,
        renderer::{
            ImportDma,
            damage::{OutputDamageTracker, RenderOutputResult},
            glow::GlowRenderer,
        },
        winit::{self, WinitEvent, WinitGraphicsBackend, WinitVirtualDevice},
    },
    desktop::layer_map_for_output,
    output::{Mode, Output, PhysicalProperties, Scale, Subpixel},
    reexports::{
        calloop::{EventLoop, ping},
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
        wayland_server::DisplayHandle,
        winit::platform::pump_events::PumpStatus,
    },
    utils::Transform,
    wayland::{dmabuf::DmabufFeedbackBuilder, presentation::Refresh},
};
use std::{borrow::BorrowMut, cell::RefCell, time::Duration};
use tracing::{error, info, warn};

use super::render::{CursorMode, ScreenFilterStorage, init_shaders};

/// SP3 (#20): consecutive frames without damage. The Redox frame timer re-renders at 60 Hz even when nothing
/// changes (~13 % CPU idle); after ~1 s without damage or input it backs off to ~15 Hz and returns to 60 Hz on
/// the first event or damaged frame (the loop also polls Orbital input, so it cannot stop completely).
static SP3_EV_KIND: [std::sync::atomic::AtomicU32; 10] = [const { std::sync::atomic::AtomicU32::new(0) }; 10];
static SP3_EV_REDRAW: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static SP3_EV_OTHER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static SP3_IDLE_FRAMES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

#[derive(Debug)]
pub struct WinitState {
    // The winit backend currently has no notion of multiple windows
    pub backend: WinitGraphicsBackend<GlowRenderer>,
    output: Output,
    damage_tracker: OutputDamageTracker,
    screen_filter_state: ScreenFilterStorage,
}

impl WinitState {
    #[profiling::function]
    pub fn render_output(&mut self, state: &mut Common) -> Result<()> {
        crate::wayland::handlers::compositor::flush_commit_stats();
        {
            // SP3 diagnostics: where the layer surfaces are, every 5 s
            static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
            let mut last = LAST.lock().unwrap();
            if last.map_or(true, |t| t.elapsed().as_secs() >= 5) {
                *last = Some(std::time::Instant::now());
                use smithay::reexports::wayland_server::Resource as _;
                let map = smithay::desktop::layer_map_for_output(&self.output);
                let layers: Vec<String> = map
                    .layers()
                    .map(|l| {
                        format!(
                            "#{} {:?} geo {:?}",
                            l.wl_surface().id().protocol_id(),
                            l.layer(),
                            map.layer_geometry(l)
                        )
                    })
                    .collect();
                tracing::debug!("SP3 layers on {}: {}", self.output.name(), layers.join("; "));
                {
                    let shell = state.shell.read();
                    let mut counts = Vec::new();
                    for set in shell.workspaces.sets.values() {
                        counts.push(format!(
                            "sticky {} ws[{}]",
                            set.sticky_layer.mapped().count(),
                            set.workspaces
                                .iter()
                                .map(|w| format!("{}+{}min", w.mapped().count(), w.minimized_windows.len()))
                                .collect::<Vec<_>>()
                                .join(",")
                        ));
                    }
                    tracing::debug!("SP3 windows: {} ; set-minimized {}", counts.join(" | "),
                        shell.workspaces.sets.values().map(|s| s.minimized_windows.len()).sum::<usize>());
                }
            }
        }
        let t0 = std::time::Instant::now();
        let age = self.backend.buffer_age().unwrap_or(0);
        let (renderer, mut fb) = self
            .backend
            .bind()
            .with_context(|| "Failed to bind buffer")?;
        let t_bind = t0.elapsed();
        let t1 = std::time::Instant::now();
        let res = render::render_output(
            None,
            renderer,
            &mut fb,
            &mut self.damage_tracker,
            age,
            &state.shell,
            state.clock.now(),
            &self.output,
            CursorMode::NotDefault,
            &mut self.screen_filter_state,
            &state.event_loop_handle,
        );
        let t_render = t1.elapsed();
        match res {
            Ok(RenderOutputResult { damage, states, .. }) => {
                let t2 = std::time::Instant::now();
                let has_damage = damage.is_some();
                std::mem::drop(fb);
                self.backend
                    .submit(damage.map(|x| x.as_slice()))
                    .with_context(|| "Failed to submit buffer for display")?;
                let t_submit = t2.elapsed();
                sp3_render_stats(t_bind, t_render, t_submit, has_damage);
                if has_damage {
                    crate::ktrace::after_key("comp-present", &format!("render {t_render:?} submit {t_submit:?}"));
                }
                if has_damage {
                    SP3_IDLE_FRAMES.store(0, std::sync::atomic::Ordering::Relaxed);
                } else {
                    SP3_IDLE_FRAMES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                state.send_frames(&self.output, None);
                state.update_primary_output(&self.output, &states);
                state.send_dmabuf_feedback(&self.output, &states, |_| None);
                if has_damage {
                    let mut output_presentation_feedback = state
                        .shell
                        .read()
                        .take_presentation_feedback(&self.output, &states);
                    output_presentation_feedback.presented(
                        state.clock.now(),
                        self.output
                            .current_mode()
                            .map(|mode| {
                                Refresh::Fixed(Duration::from_secs_f64(
                                    1_000.0 / mode.refresh as f64,
                                ))
                            })
                            .unwrap_or(Refresh::Unknown),
                        0,
                        wp_presentation_feedback::Kind::Vsync,
                    );
                }
            }
            Err(err) => {
                anyhow::bail!("Rendering failed: {}", err);
            }
        };

        Ok(())
    }

    pub fn all_outputs(&self) -> Vec<Output> {
        vec![self.output.clone()]
    }

    pub fn apply_config_for_outputs(&mut self, test_only: bool) -> Result<(), anyhow::Error> {
        // TODO: if we ever have multiple winit outputs, don't ignore config.enabled
        // reset size
        let size = self.backend.window_size();
        let mut config = self
            .output
            .user_data()
            .get::<RefCell<OutputConfig>>()
            .unwrap()
            .borrow_mut();
        if config.mode.0 != (size.w, size.h) {
            if !test_only {
                config.mode = ((size.w, size.h), None);
            }
            Err(anyhow::anyhow!("Cannot set window size"))
        } else {
            Ok(())
        }
    }

    pub fn update_screen_filter(&mut self, screen_filter: &ScreenFilter) -> Result<()> {
        self.screen_filter_state.filter = screen_filter.clone();
        Ok(())
    }
}

pub fn init_backend(
    dh: &DisplayHandle,
    event_loop: &mut EventLoop<State>,
    state: &mut State,
) -> Result<()> {
    let (mut backend, mut input): (WinitGraphicsBackend<GlowRenderer>, _) =
        winit::init_from_attributes(
            smithay::reexports::winit::window::Window::default_attributes()
                .with_title("COSMIC")
                // Borderless and maximized: the comp is the whole desktop
                // (on Orbital the window gets no title bar and fills the screen).
                .with_decorations(false)
                .with_maximized(true)
                // The launched apps are Orbital windows too (winit-orbital clients): keep the comp window at the
                // back so clicking the panel does not raise it over them (#21). COSMIC_NO_BACK=1 disables.
                .with_window_level(if std::env::var_os("COSMIC_NO_BACK").is_some() {
                    smithay::reexports::winit::window::WindowLevel::Normal
                } else {
                    smithay::reexports::winit::window::WindowLevel::AlwaysOnBottom
                })
                .with_visible(true),
        )
        .map_err(|e| anyhow!("Failed to initilize winit backend: {e:?}"))?;
    init_shaders(backend.renderer().borrow_mut()).context("Failed to initialize renderer")?;
    {
        // SP3 (#20): which GL implementation does the comp really render with?
        let gles: &mut smithay::backend::renderer::gles::GlesRenderer = backend.renderer().borrow_mut();
        let _ = gles.with_context(|gl| unsafe {
            use smithay::backend::renderer::gles::ffi;
            let get = |name| {
                let p = gl.GetString(name);
                if p.is_null() {
                    String::from("?")
                } else {
                    std::ffi::CStr::from_ptr(p as *const _).to_string_lossy().into_owned()
                }
            };
            tracing::warn!(
                "SP3 GL: renderer '{}' vendor '{}' version '{}'",
                get(ffi::RENDERER),
                get(ffi::VENDOR),
                get(ffi::VERSION)
            );
        });
    }

    init_egl_client_side(dh, state, &mut backend)?;

    let name = "WINIT-0".to_string();
    let size = backend.window_size();
    let props = PhysicalProperties {
        size: (0, 0).into(),
        subpixel: Subpixel::Unknown,
        make: "COSMIC".to_string(),
        model: name.clone(),
        serial_number: "Unknown".to_string(),
    };
    let mode = Mode {
        size: (size.w, size.h).into(),
        refresh: 60_000,
    };
    let output = Output::new(name, props);
    output.add_mode(mode);
    output.set_preferred(mode);
    output.change_current_state(
        Some(mode),
        Some(Transform::Flipped180),
        Some(Scale::Integer(1)),
        Some((0, 0).into()),
    );
    output.user_data().insert_if_missing(|| {
        RefCell::new(OutputConfig {
            mode: ((size.w, size.h), None),
            transform: TransformDef::Flipped180,
            ..Default::default()
        })
    });

    let (event_ping, event_source) =
        ping::make_ping().with_context(|| "Failed to init eventloop timer for winit")?;
    let (render_ping, render_source) =
        ping::make_ping().with_context(|| "Failed to init eventloop timer for winit")?;
    let event_ping_handle = event_ping.clone();
    let render_ping_handle = render_ping.clone();
    let mut token = Some(
        event_loop
            .handle()
            .insert_source(render_source, move |_, _, state| {
                if let Err(err) = state.backend.winit().render_output(&mut state.common) {
                    error!(?err, "Failed to render frame.");
                    render_ping.ping();
                }
                profiling::finish_frame!();
            })
            .map_err(|_| anyhow::anyhow!("Failed to init eventloop timer for winit"))?,
    );
    let event_loop_handle = event_loop.handle();
    event_loop
        .handle()
        .insert_source(event_source, move |_, _, state| {
            match input
                .dispatch_new_events(|event| {
                    // Redraw requests come with every pump on Redox: they must not count as activity
                    // (they would keep the timer at 60 Hz forever).
                    {
                        use smithay::backend::input::InputEvent as IE;
                        let k = match &event {
                            WinitEvent::Redraw => 0,
                            WinitEvent::Focus(_) => 1,
                            WinitEvent::Resized { .. } => 2,
                            WinitEvent::CloseRequested => 3,
                            WinitEvent::Input(IE::PointerMotionAbsolute { .. }) => 4,
                            WinitEvent::Input(IE::PointerMotion { .. }) => 4,
                            WinitEvent::Input(IE::PointerButton { .. }) => 5,
                            WinitEvent::Input(IE::PointerAxis { .. }) => 5,
                            WinitEvent::Input(IE::Keyboard { .. }) => 6,
                            WinitEvent::Input(IE::DeviceAdded { .. }) => 7,
                            WinitEvent::Input(_) => 8,
                            #[allow(unreachable_patterns)]
                            _ => 9,
                        };
                        SP3_EV_KIND[k].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    if matches!(
                        event,
                        WinitEvent::Redraw
                            | WinitEvent::Input(smithay::backend::input::InputEvent::DeviceAdded { .. })
                    ) {
                        SP3_EV_REDRAW.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    } else {
                        SP3_EV_OTHER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        SP3_IDLE_FRAMES.store(0, std::sync::atomic::Ordering::Relaxed);
                    }
                    state.process_winit_event(event, &render_ping_handle)
                })
            {
                PumpStatus::Continue => {
                    // On Redox the non-blocking pump returns at once, so re-pinging
                    // ourselves here spun the loop at ~1 kHz (a whole core): the frame
                    // timer below sets the pace instead.
                    #[cfg(not(target_os = "redox"))]
                    event_ping_handle.ping();
                    render_ping_handle.ping();
                }
                PumpStatus::Exit(_) => {
                    let output = state.backend.winit().output.clone();
                    state.common.remove_output(&output);
                    if let Some(token) = token.take() {
                        event_loop_handle.remove(token);
                    }
                }
            };
        })
        .map_err(|_| anyhow::anyhow!("Failed to init eventloop timer for winit"))?;

    //TODO: why does Redox OS needs a special frame timer?
    #[cfg(target_os = "redox")]
    {
        use calloop::timer::{TimeoutAction, Timer};
        let event_ping_handle = event_ping.clone();
        let duration = Duration::from_secs_f64(1000.0 / (mode.refresh as f64));
        event_loop
            .handle()
            .insert_source(Timer::from_duration(duration), move |_, _, _| {
                event_ping_handle.ping();
                // idle backoff (see SP3_IDLE_FRAMES); COSMIC_NO_IDLE_BACKOFF=1 keeps the fixed rate
                let idle = SP3_IDLE_FRAMES.load(std::sync::atomic::Ordering::Relaxed) >= 60
                    && std::env::var_os("COSMIC_NO_IDLE_BACKOFF").is_none();
                TimeoutAction::ToDuration(if idle { Duration::from_millis(66) } else { duration })
            })
            .map_err(|_| anyhow::anyhow!("Failed to init Redox frame timer for winit"))?;
    }

    event_ping.ping();

    state.backend = BackendData::Winit(WinitState {
        backend,
        output: output.clone(),
        damage_tracker: OutputDamageTracker::from_output(&output),
        screen_filter_state: ScreenFilterStorage::default(),
    });

    state
        .common
        .output_configuration_state
        .add_heads(std::iter::once(&output));
    {
        state.common.add_output(&output);
        if let Err(err) = state.common.config.read_outputs(
            &mut state.common.output_configuration_state,
            &mut state.backend,
            &state.common.shell,
            &state.common.event_loop_handle,
            &mut state.common.workspace_state.update(),
            &state.common.xdg_activation_state,
            state.common.startup_done.clone(),
            &state.common.clock,
        ) {
            error!("Unrecoverable output config error: {}", err);
        }
        state.common.refresh();
    }
    state.launch_xwayland(None);

    Ok(())
}

fn init_egl_client_side(
    dh: &DisplayHandle,
    state: &mut State,
    renderer: &mut WinitGraphicsBackend<GlowRenderer>,
) -> Result<()> {
    let egl_device = EGLDevice::device_for_display(renderer.renderer().egl_context().display());
    let dmabuf_formats = renderer.renderer().dmabuf_formats();

    // The DRM node the buffers come from. Linux resolves it through stat()'s
    // st_rdev; on Redox the render node is a scheme path whose st_rdev is not a
    // DRM device number, so smithay's DrmNode lookup fails and the comp used to
    // skip linux-dmabuf/wl_drm altogether (OxAIde-OS/cosmic-comp#5).
    let (node_path, dev_id, how) = match egl_device.as_ref() {
        Ok(device) => {
            let path = device.render_device_path().ok();
            match device.try_get_render_node() {
                Ok(Some(node)) => {
                    let p = path
                        .clone()
                        .or_else(|| node.dev_path_with_type(NodeType::Render))
                        .or_else(|| node.dev_path());
                    (p, Some(node.dev_id()), "drm node")
                }
                _ if cfg!(target_os = "redox") => (path, None, "redox fallback"),
                _ => (path, None, "none"),
            }
        }
        Err(_) => (None, None, "no egl device"),
    };
    let redox = cfg!(target_os = "redox") && egl_device.is_ok();
    let node_path = node_path.or_else(|| redox.then(|| std::path::PathBuf::from("/scheme/gpu.i915/renderD128")));
    // A fixed device number (Linux encoding of 226:128, the first render node)
    // names the node in the dma-buf feedback; clients compare it to their own.
    let dev_id = dev_id.or_else(|| redox.then_some((226u64 << 8) | 128));

    let summary = format!(
        "SP3 linux-dmabuf: render node {:?} dev {:?} ({how}), {} dmabuf import formats, {} EGL display extensions",
        node_path,
        dev_id,
        dmabuf_formats.iter().count(),
        renderer.renderer().egl_context().display().extensions().len()
    );

    match (dev_id, node_path) {
        (Some(dev_id), Some(path)) => {
            let feedback = DmabufFeedbackBuilder::new(dev_id as libc::dev_t, dmabuf_formats.clone())
                .build()
                .unwrap();

            let dmabuf_global = state
                .common
                .dmabuf_state
                .create_global_with_default_feedback::<State>(dh, &feedback);

            let _drm_global_id = state.common.wl_drm_state.create_global::<State>(dh, path, dmabuf_formats, &dmabuf_global);

            warn!("{summary}: linux-dmabuf and wl_drm advertised");
            info!("EGL hardware-acceleration enabled.");
        }
        _ => warn!("{summary}: NOT advertised (no render node). Unable to initialize bind display to EGL."),
    }

    Ok(())
}

impl State {
    pub fn process_winit_event(&mut self, event: WinitEvent, render_ping: &ping::Ping) {
        if std::env::var_os("COSMIC_KEYLOG").is_some_and(|v| v != "0") {
            match &event {
                WinitEvent::Focus(f) => warn!("KEYLOG winit: focus {f}"),
                WinitEvent::Input(smithay::backend::input::InputEvent::Keyboard { .. }) => {
                    warn!("KEYLOG winit: keyboard event from the window")
                }
                WinitEvent::Input(smithay::backend::input::InputEvent::PointerMotionAbsolute { event }) => {
                    use smithay::backend::input::AbsolutePositionEvent;
                    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if n % 20 == 0 {
                        warn!("KEYLOG winit: pointer motion #{n} at {:.0},{:.0}", event.x(), event.y())
                    }
                }
                WinitEvent::Input(smithay::backend::input::InputEvent::PointerButton { .. }) => {
                    warn!("KEYLOG winit: pointer button")
                }
                _ => {}
            }
        }
        // here we can handle special cases for winit inputs
        match event {
            WinitEvent::Focus(true) => {
                for seat in self.common.shell.read().seats.iter() {
                    let devices = seat.user_data().get::<Devices>().unwrap();
                    if devices.has_device(&WinitVirtualDevice) {
                        seat.set_active_output(&self.backend.winit().output);
                        break;
                    }
                }
            }
            WinitEvent::Resized { size, .. } => {
                let winit_state = self.backend.winit();
                let output = &winit_state.output;
                let mode = Mode {
                    size,
                    refresh: 60_000,
                };

                {
                    let mut config = output
                        .user_data()
                        .get::<RefCell<OutputConfig>>()
                        .unwrap()
                        .borrow_mut();
                    config.mode.0 = size.into();
                }
                output.delete_mode(output.current_mode().unwrap());
                output.set_preferred(mode);
                output.change_current_state(Some(mode), None, None, None);
                layer_map_for_output(output).arrange();
                self.common.output_configuration_state.update();
                render_ping.ping();
            }
            WinitEvent::Redraw => render_ping.ping(),
            WinitEvent::Input(event) => self.process_input_event(event),
            WinitEvent::CloseRequested => {
                self.common.should_stop = true;
            }
            _ => {}
        };
    }
}

/// SP3 diagnostics (#20): where does the render loop spend its time? One line every 5 s.
fn sp3_render_stats(bind: Duration, render: Duration, submit: Duration, damage: bool) {
    use std::sync::Mutex;
    use std::time::Instant;
    struct S { since: Instant, n: u32, dmg: u32, bind: Duration, render: Duration, submit: Duration, max_render: Duration, max_submit: Duration }
    static STATS: Mutex<Option<S>> = Mutex::new(None);
    let mut g = STATS.lock().unwrap();
    let s = g.get_or_insert(S { since: Instant::now(), n: 0, dmg: 0, bind: Duration::ZERO, render: Duration::ZERO, submit: Duration::ZERO, max_render: Duration::ZERO, max_submit: Duration::ZERO });
    s.n += 1;
    s.dmg += damage as u32;
    s.bind += bind;
    s.render += render;
    s.submit += submit;
    s.max_render = s.max_render.max(render);
    s.max_submit = s.max_submit.max(submit);
    if s.since.elapsed() >= Duration::from_secs(5) {
        tracing::debug!(
            "SP3 render/5s: frames {} with-damage {} | bind {:?} render {:?} (max {:?}) submit {:?} (max {:?}) total | events: redraw {} other {} | idle frames {} | kinds redraw/focus/resized/close/motion/button/key/deviceadded/input-other/unknown {:?}",
            s.n, s.dmg, s.bind, s.render, s.max_render, s.submit, s.max_submit,
            SP3_EV_REDRAW.swap(0, std::sync::atomic::Ordering::Relaxed),
            SP3_EV_OTHER.swap(0, std::sync::atomic::Ordering::Relaxed),
            SP3_IDLE_FRAMES.load(std::sync::atomic::Ordering::Relaxed),
            SP3_EV_KIND.iter().map(|c| c.swap(0, std::sync::atomic::Ordering::Relaxed)).collect::<Vec<_>>()
        );
        *g = None;
    }
}
