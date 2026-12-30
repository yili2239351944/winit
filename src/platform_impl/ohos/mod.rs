use std::cell::Cell;
use std::collections::VecDeque;
use std::fmt::{self, Display, Formatter};
use std::marker::PhantomData;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use openharmony_ability as oha;
use oha::arkui::arkui_input_binding::{UIInputAction, UIInputToolType};
use oha::xcomponent::{
    Action, KeyCode as Keycode, KeyEventData, MouseAction, MouseButton as OhosMouseButton,
    MouseEventData, TouchEvent as OhosTouchEvent, TouchEventData,
};
use oha::{KeyboardEventData, KeyboardInputDelivery};

use tracing::{info, trace, warn};

use crate::application::ApplicationHandler;
use crate::cursor::Cursor;
use crate::dpi::{PhysicalPosition, PhysicalSize, Position, Size};
use crate::error;
use crate::error::EventLoopError;
use crate::event;
use crate::keyboard::ModifiersState;
use crate::event_loop::{self, ControlFlow, DeviceEvents};
use crate::platform_impl::Fullscreen;
use crate::window::{
    self, CursorGrabMode, CustomCursor, CustomCursorSource, ImePurpose, ResizeDirection, Theme,
    WindowButtons, WindowLevel,
};

pub(crate) use crate::cursor::{
    NoCustomCursor as PlatformCustomCursor, NoCustomCursor as PlatformCustomCursorSource,
};
pub(crate) use crate::icon::NoIcon as PlatformIcon;

// OHOS keycode translation table used by the `Event::Input` handlers below.
mod keycodes;

static HAS_FOCUS: AtomicBool = AtomicBool::new(false);

/// Global slot allowing the `#[ability]` entry point to hand the
/// `OpenHarmonyApp` to a later `EventLoopBuilder::build()` without threading
/// it through `eframe`/`run_native` internals.
static OPENHARMONY_APP: Mutex<Option<oha::OpenHarmonyApp>> = Mutex::new(None);

pub(crate) fn set_openharmony_app(app: oha::OpenHarmonyApp) {
    match OPENHARMONY_APP.lock() {
        Ok(mut slot) => *slot = Some(app),
        Err(poisoned) => warn!("OpenHarmonyApp global slot poisoned: {poisoned}"),
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub struct KeyEventExtra {}

pub struct EventLoop<T: 'static> {
    window_target: event_loop::ActiveEventLoop,
    openharmony_app: oha::OpenHarmonyApp,
    user_events_sender: mpsc::Sender<T>,
    user_events_receiver: mpsc::Receiver<T>,
}

pub(crate) struct PlatformSpecificEventLoopAttributes {
    pub(crate) openharmony_app: Option<oha::OpenHarmonyApp>,
}

impl Default for PlatformSpecificEventLoopAttributes {
    fn default() -> Self {
        Self { openharmony_app: None }
    }
}

impl<T: 'static> EventLoop<T> {
    pub(crate) fn new(
        attributes: &PlatformSpecificEventLoopAttributes,
    ) -> Result<Self, EventLoopError> {
        let openharmony_app = attributes
            .openharmony_app
            .clone()
            .or_else(|| match OPENHARMONY_APP.lock() {
                Ok(slot) => slot.clone(),
                Err(poisoned) => {
                    warn!("OpenHarmonyApp global slot poisoned: {poisoned}");
                    None
                },
            })
            .ok_or_else(|| {
                EventLoopError::Os(error::OsError::new(
                    line!(),
                    file!(),
                    OsError::new(
                        "no OpenHarmonyApp available; pass one via \
                         EventLoopBuilderExtOpenHarmony::with_openharmony_app or register it with \
                         winit::platform::ohos::set_openharmony_app first",
                    ),
                ))
            })?;

        let (user_events_sender, user_events_receiver) = mpsc::channel();

        Ok(Self {
            window_target: event_loop::ActiveEventLoop {
                p: ActiveEventLoop {
                    openharmony_app: openharmony_app.clone(),
                    window_state: Arc::new(Mutex::new(WindowState::default())),
                    control_flow: Cell::new(ControlFlow::default()),
                    exit: Cell::new(false),
                },
                _marker: PhantomData,
            },
            openharmony_app,
            user_events_sender,
            user_events_receiver,
        })
    }

    /// OHOS runs the event loop through the ability framework's own
    /// callbacks: the `#[ability]` entry thread must register and return
    /// instead of blocking. The handler therefore has to be owned by the
    /// ability event loop, which is impossible for the borrowed closure APIs
    /// behind [`EventLoop::run`] / [`EventLoop::run_app`].
    ///
    /// Use [`crate::platform::ohos::EventLoopExtOpenHarmony::run_app_openharmony`]
    /// instead.
    ///
    /// [`EventLoop::run`]: crate::event_loop::EventLoop::run
    /// [`EventLoop::run_app`]: crate::event_loop::EventLoop::run_app
    pub fn run<F>(self, _event_handler: F) -> Result<(), EventLoopError>
    where
        F: FnMut(event::Event<T>, &event_loop::ActiveEventLoop),
    {
        warn!(
            "OHOS is register-and-return and cannot keep a borrowed event handler; use \
             winit::platform::ohos::EventLoopExtOpenHarmony::run_app_openharmony instead"
        );
        Err(EventLoopError::NotSupported(error::NotSupportedError::new()))
    }

    /// Registers `app` with the ability framework and returns immediately.
    ///
    /// The application handler is driven by OHOS lifecycle callbacks on the
    /// main thread for the rest of the process lifetime.
    pub fn run_app_boxed(self, app: Box<dyn ApplicationHandler<T>>) -> Result<(), EventLoopError> {
        let Self {
            window_target,
            openharmony_app,
            user_events_sender,
            user_events_receiver,
        } = self;
        let mut app = app;
        let mut state = IterationState::default();

        // Prefer the richer ArkUI keyboard stream, which carries the system
        // Unicode character and authoritative lock state per transition. This
        // must be selected before the render starts; on failure (e.g. a
        // runtime below API 14) the backend falls back to raw XComponent keys.
        if let Err(error) =
            openharmony_app.set_keyboard_input_delivery(KeyboardInputDelivery::ArkUi)
        {
            warn!("Failed to enable ArkUI keyboard delivery (falling back to raw XComponent): {error}");
        }

        openharmony_app.run_loop(move |main_event: oha::Event<'_>| {
            // Keep the event loop's own sender alive for as long as the loop
            // runs, so `EventLoopClosed` only surfaces after teardown.
            let _keep_sender_alive = &user_events_sender;
            single_iteration(
                &window_target,
                app.as_mut(),
                &mut state,
                main_event,
                &user_events_receiver,
            );
        });

        Ok(())
    }

    pub fn window_target(&self) -> &event_loop::ActiveEventLoop {
        &self.window_target
    }

    pub fn create_proxy(&self) -> EventLoopProxy<T> {
        EventLoopProxy {
            user_events_sender: self.user_events_sender.clone(),
            waker: self.openharmony_app.create_waker(),
        }
    }
}

/// Per-process iteration bookkeeping for the ability callback.
#[derive(Default)]
struct IterationState {
    /// Whether `NewEvents(StartCause::Init)` has been dispatched.
    loop_running: bool,
    /// Set once `Event::Destroy` was observed; stops further dispatch.
    destroyed: bool,
    /// When the previous iteration finished waiting (`AboutToWait`).
    wait_started: Option<Instant>,
    /// Whether `Event::Resumed` was already dispatched.
    resumed: bool,
    /// Input translation state (modifiers, locks, held keys, pointer).
    input: InputState,
}

/// Per-process input bookkeeping for the ability callback.
#[derive(Default)]
struct InputState {
    /// Currently active modifier flags, derived from the per-side slots.
    modifiers: ModifiersState,
    caps_lock: bool,
    num_lock: bool,
    /// Physical keys currently held; used for lock-key edge detection.
    pressed_keys: Vec<Keycode>,
    /// The pointer is inside the window; gates `CursorEntered`/`CursorLeft`.
    mouse_inside: bool,
    lshift: bool,
    rshift: bool,
    lctrl: bool,
    rctrl: bool,
    lalt: bool,
    ralt: bool,
    lmeta: bool,
    rmeta: bool,
    /// A mouse or touchpad button is held: a pointer drag is in progress.
    mouse_button_down: bool,
    /// A touchpad pinch is in progress: its fingers are the zoom's, not a scroll's.
    pinch_active: bool,
    /// The last pinch scale, for the per-event ratio (ArkUI reports a cumulative scale).
    pinch_last_scale: f64,
}

/// Surface state shared between the ability callbacks and the winit
/// [`Window`].
#[derive(Debug)]
struct WindowState {
    /// Native surface captured between `SurfaceCreate` and `SurfaceDestroy`.
    raw_window: Option<oha::xcomponent::RawWindow>,
    /// Content-rect (drawing area) size in physical pixels.
    size: PhysicalSize<u32>,
    /// DPI scale factor reported by the ability.
    scale_factor: f64,
    /// Set when the user created a winit `Window`; gates `WindowEvent`s so
    /// consumers that create their window in `Resumed` (eframe) never observe
    /// window events before they are ready.
    window_created: bool,
    /// `request_redraw` was called; cleared once `RedrawRequested` is sent.
    redraw_pending: bool,
}

impl Default for WindowState {
    fn default() -> Self {
        WindowState {
            raw_window: None,
            size: PhysicalSize::new(0, 0),
            scale_factor: 1.0,
            window_created: false,
            redraw_pending: false,
        }
    }
}

type SharedWindowState = Arc<Mutex<WindowState>>;

fn lock_window_state(state: &SharedWindowState) -> MutexGuard<'_, WindowState> {
    state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn dispatch_event<T: 'static>(
    app: &mut dyn ApplicationHandler<T>,
    window_target: &event_loop::ActiveEventLoop,
    event: event::Event<T>,
) {
    match event {
        event::Event::NewEvents(cause) => app.new_events(window_target, cause),
        event::Event::WindowEvent { window_id, event } => {
            app.window_event(window_target, window_id, event)
        },
        event::Event::DeviceEvent { device_id, event } => {
            app.device_event(window_target, device_id, event)
        },
        event::Event::UserEvent(user_event) => app.user_event(window_target, user_event),
        event::Event::Suspended => app.suspended(window_target),
        event::Event::Resumed => app.resumed(window_target),
        event::Event::AboutToWait => app.about_to_wait(window_target),
        event::Event::LoopExiting => app.exiting(window_target),
        event::Event::MemoryWarning => app.memory_warning(window_target),
    }
}

fn dispatch_focused<T: 'static>(
    app: &mut dyn ApplicationHandler<T>,
    window_target: &event_loop::ActiveEventLoop,
    p: &ActiveEventLoop,
    state: &mut IterationState,
    focused: bool,
) {
    HAS_FOCUS.store(focused, Ordering::Relaxed);
    // The release of a key or button pressed here may go to another window.
    // Keeping it "down" would turn the next wheel or touchpad pan into a zoom
    // (Ctrl+wheel) and eat clicks (a held button reads as a drag), so the
    // focus loss drops the whole held state.
    if !focused {
        let input = &mut state.input;
        let before = input.modifiers;
        input.lshift = false;
        input.rshift = false;
        input.lctrl = false;
        input.rctrl = false;
        input.lalt = false;
        input.ralt = false;
        input.lmeta = false;
        input.rmeta = false;
        input.modifiers = ModifiersState::empty();
        input.mouse_button_down = false;
        input.pinch_active = false;
        input.pinch_last_scale = 1.0;
        input.pressed_keys.clear();
        if before != input.modifiers {
            dispatch_window_event(
                window_target,
                app,
                event::WindowEvent::ModifiersChanged(input.modifiers.into()),
            );
        }
    }
    // Focus flips arrive before the user's window exists (startup order is
    // GainedFocus -> Resume) and while suspended; delivering `Focused` then
    // would hit consumers (eframe) in a state where they treat any
    // `WindowEvent` as fatal.
    let deliverable =
        lock_window_state(&p.window_state).window_created && state.resumed;
    if deliverable {
        dispatch_event(
            app,
            window_target,
            event::Event::WindowEvent {
                window_id: window::WindowId(WindowId),
                event: event::WindowEvent::Focused(focused),
            },
        );
    }
}

/// Dispatch `Event::Resumed` at most once between suspend cycles.
fn ensure_resumed<T: 'static>(
    app: &mut dyn ApplicationHandler<T>,
    window_target: &event_loop::ActiveEventLoop,
    state: &mut IterationState,
) {
    if !state.resumed {
        state.resumed = true;
        dispatch_event(app, window_target, event::Event::Resumed);
    }
}

/// Dispatch `Event::Suspended` at most once per resume cycle.
fn ensure_suspended<T: 'static>(
    app: &mut dyn ApplicationHandler<T>,
    window_target: &event_loop::ActiveEventLoop,
    state: &mut IterationState,
) {
    if state.resumed {
        state.resumed = false;
        dispatch_event(app, window_target, event::Event::Suspended);
    }
}

/// Deliver `WindowEvent::Resized` for the shared surface size, gated on the
/// user's window existing and being active.
fn deliver_resized<T: 'static>(
    app: &mut dyn ApplicationHandler<T>,
    window_target: &event_loop::ActiveEventLoop,
    p: &ActiveEventLoop,
    state: &IterationState,
) {
    let (created, size) = {
        let ws = lock_window_state(&p.window_state);
        (ws.window_created, ws.size)
    };
    if created && state.resumed {
        dispatch_event(
            app,
            window_target,
            event::Event::WindowEvent {
                window_id: window::WindowId(WindowId),
                event: event::WindowEvent::Resized(size),
            },
        );
    }
}

/// One wake-up of the OHOS ability event loop.
fn single_iteration<T: 'static>(
    window_target: &event_loop::ActiveEventLoop,
    app: &mut dyn ApplicationHandler<T>,
    state: &mut IterationState,
    main_event: oha::Event<'_>,
    user_events_receiver: &mpsc::Receiver<T>,
) {
    if state.destroyed {
        return;
    }
    trace!("OHOS main event: {:?}", main_event.as_str());

    let p = &window_target.p;

    let cause = if state.loop_running {
        event::StartCause::WaitCancelled {
            start: state.wait_started.unwrap_or_else(Instant::now),
            requested_resume: None,
        }
    } else {
        state.loop_running = true;
        event::StartCause::Init
    };
    dispatch_event(app, window_target, event::Event::NewEvents(cause));

    match main_event {
        oha::Event::SurfaceCreate => {
            let raw_window = p.openharmony_app.native_window();
            let rect = p.openharmony_app.content_rect();
            let scale = p.openharmony_app.scale();
            info!(
                "OHOS surface created: {:?}x{:?} @ scale {scale} (raw_window={:?})",
                rect.width,
                rect.height,
                raw_window.is_some()
            );
            {
                let mut ws = lock_window_state(&p.window_state);
                // The liveness contract of `RawWindow` is exactly
                // `SurfaceCreate` -> `SurfaceDestroy`, which is what we track.
                if raw_window.is_some() {
                    ws.raw_window = raw_window;
                }
                ws.size = PhysicalSize::new(rect.width.max(0) as u32, rect.height.max(0) as u32);
                ws.scale_factor = if scale > 0.0 { scale as f64 } else { 1.0 };
            }
            // Consumers (eframe) create their window in `Resumed`; the
            // surface exists by then, so the native handle is ready.
            ensure_resumed(app, window_target, state);
            deliver_resized(app, window_target, p, state);
        },
        oha::Event::ConfigChanged(config) => {
            // The system colour mode changed: tell the app so a System theme
            // preference follows it (egui-winit maps ThemeChanged to the viewport's
            // system theme).
            let theme = match config.color_mode {
                oha::ColorMode::Dark => Some(Theme::Dark),
                oha::ColorMode::Light => Some(Theme::Light),
                _ => None,
            };
            if let Some(theme) = theme {
                if lock_window_state(&p.window_state).window_created {
                    info!("OHOS theme changed: {theme:?}");
                    dispatch_window_event(window_target, app, event::WindowEvent::ThemeChanged(theme));
                }
            }
        },
        oha::Event::SurfaceDestroy | oha::Event::WindowDestroy => {
            trace!("OHOS surface destroyed");
            {
                let mut ws = lock_window_state(&p.window_state);
                ws.raw_window = None;
                ws.redraw_pending = false;
            }
            ensure_suspended(app, window_target, state);
        },
        oha::Event::WindowResize { size, .. } => {
            // windowSizeChange reports the window's size, decorations included; the
            // surface is the XComponent's content rect, which oha keeps fresh on every
            // change. Sizing the app by the window would make its viewport taller than
            // the surface by the title bar, stretching every frame and lifting every
            // input coordinate off its widget — the content size is the surface size.
            let rect = p.openharmony_app.content_rect();
            let (width, height) = if rect.width > 0 && rect.height > 0 {
                (rect.width, rect.height)
            } else {
                (size.width, size.height)
            };
            info!("OHOS window resized: {}x{} (content {width}x{height})", size.width, size.height);
            {
                let mut ws = lock_window_state(&p.window_state);
                ws.size = PhysicalSize::new(width.max(0) as u32, height.max(0) as u32);
            }
            deliver_resized(app, window_target, p, state);
        },
        oha::Event::WindowRedraw(_) => {
            // `WindowRedraw` arrives on every vsync while the frame callbacks
            // deliver continuously; only turn it into `RedrawRequested` when
            // the user asked for one and the window can actually be drawn to.
            let (pending, deliverable) = {
                let ws = lock_window_state(&p.window_state);
                (
                    ws.redraw_pending,
                    ws.window_created && ws.raw_window.is_some() && state.resumed,
                )
            };
            if pending && deliverable {
                lock_window_state(&p.window_state).redraw_pending = false;
                dispatch_event(
                    app,
                    window_target,
                    event::Event::WindowEvent {
                        window_id: window::WindowId(WindowId),
                        event: event::WindowEvent::RedrawRequested,
                    },
                );
            }
        },
        oha::Event::Resume(_) => ensure_resumed(app, window_target, state),
        oha::Event::Pause => ensure_suspended(app, window_target, state),
        oha::Event::GainedFocus => {
            dispatch_focused(app, window_target, p, state, true)
        },
        oha::Event::WindowFocusChanged { focused, .. } => {
            dispatch_focused(app, window_target, p, state, focused)
        },
        oha::Event::LostFocus => dispatch_focused(app, window_target, p, state, false),
        oha::Event::LowMemory => {
            dispatch_event(app, window_target, event::Event::MemoryWarning)
        },
        oha::Event::Destroy => {
            state.destroyed = true;
            dispatch_event(app, window_target, event::Event::LoopExiting);
        },
        oha::Event::Input(input) => {
            handle_input_event(window_target, app, state, p, input);
        },
        // The IME panel height changed; winit has no window event for it.
        oha::Event::KeyboardEvent(height) => {
            trace!("OHOS IME keyboard height: {height}");
        },
        // The waker only schedules a callback; the user events themselves are
        // drained below.
        oha::Event::UserEvent => {},
        other => {
            trace!("OHOS: {:?} unhandled", other.as_str());
        },
    }

    // Empty the user event buffer.
    while let Ok(user_event) = user_events_receiver.try_recv() {
        dispatch_event(app, window_target, event::Event::UserEvent(user_event));
    }

    // This is always the last event we dispatch before the loop idles again.
    dispatch_event(app, window_target, event::Event::AboutToWait);
    state.wait_started = Some(Instant::now());
}

/// Dispatch a [`event::WindowEvent`] to the single OHOS window.
fn dispatch_window_event<T: 'static>(
    window_target: &event_loop::ActiveEventLoop,
    app: &mut dyn ApplicationHandler<T>,
    event: event::WindowEvent,
) {
    dispatch_event(
        app,
        window_target,
        event::Event::WindowEvent {
            window_id: window::WindowId(WindowId),
            event,
        },
    );
}

/// Translate an OHOS input event into winit `WindowEvent`s.
///
/// Input may arrive before the user's window exists or while suspended
/// (startup order is `SurfaceCreate` -> `GainedFocus` -> `Resume`);
/// delivering `WindowEvent`s then would hit consumers (eframe) in a state
/// where they treat any window event as fatal, so drop it instead.
fn handle_input_event<T: 'static>(
    window_target: &event_loop::ActiveEventLoop,
    app: &mut dyn ApplicationHandler<T>,
    state: &mut IterationState,
    p: &ActiveEventLoop,
    input: oha::InputEvent,
) {
    if !lock_window_state(&p.window_state).window_created || !state.resumed {
        trace!("OHOS: dropping input before the window is ready: {input:?}");
        return;
    }
    match input {
        oha::InputEvent::XComponent(xcomponent_event) => {
            handle_xcomponent_input_event(window_target, app, &mut state.input, xcomponent_event);
        },
        oha::InputEvent::Ime(ime_event) => {
            handle_ime_event(window_target, app, &mut state.input, ime_event);
        },
        oha::InputEvent::ArkUi(arkui_event) => {
            handle_arkui_input_event(window_target, app, p, &mut state.input, arkui_event);
        },
    }
}

/// Raw XComponent callback input: touch, mouse, hover, and physical keys.
fn handle_xcomponent_input_event<T: 'static>(
    window_target: &event_loop::ActiveEventLoop,
    app: &mut dyn ApplicationHandler<T>,
    input: &mut InputState,
    event: oha::XComponentInputEvent,
) {
    match event {
        oha::XComponentInputEvent::Touch(touch) => {
            handle_touch_event(window_target, app, &touch);
        },
        oha::XComponentInputEvent::Mouse(mouse) => {
            handle_mouse_event(window_target, app, input, &mouse);
        },
        oha::XComponentInputEvent::Hover(hovered) => {
            handle_hover_event(window_target, app, input, hovered);
        },
        oha::XComponentInputEvent::Key(key) => {
            handle_key_event(window_target, app, input, &key);
        },
    }
}

/// Deliver a winit [`event::WindowEvent::Touch`] for one contact point.
#[allow(clippy::too_many_arguments)]
fn emit_touch_point<T: 'static>(
    window_target: &event_loop::ActiveEventLoop,
    app: &mut dyn ApplicationHandler<T>,
    action: OhosTouchEvent,
    finger_id: i32,
    x: f32,
    y: f32,
    raw_force: f32,
    raw_device_id: i64,
) {
    let phase = match action {
        OhosTouchEvent::Down => event::TouchPhase::Started,
        OhosTouchEvent::Move => event::TouchPhase::Moved,
        OhosTouchEvent::Up => event::TouchPhase::Ended,
        OhosTouchEvent::Cancel => event::TouchPhase::Cancelled,
        OhosTouchEvent::Unknown => return,
    };
    info!(
        "OHOS touch: action={action:?} finger={finger_id} ({x:.1},{y:.1}) force={raw_force:.3} dev={raw_device_id}"
    );
    dispatch_window_event(
        window_target,
        app,
        event::WindowEvent::Touch(event::Touch {
            device_id: event::DeviceId(DeviceId(raw_device_id as i32)),
            phase,
            location: PhysicalPosition::new(f64::from(x), f64::from(y)),
            force: Some(event::Force::Normalized(normalized_force(raw_force))),
            id: finger_id.max(0) as u64,
        }),
    );
}

/// Translate an OHOS touch event into per-contact `Touch` window events.
///
/// `Down`/`Up` describe a single contact, resolved from `touch_points` when
/// the system supplies them. `Move`/`Cancel` describe every active contact,
/// so each point is replayed individually (the mouse tool point is already
/// filtered out by `openharmony-ability`).
fn handle_touch_event<T: 'static>(
    window_target: &event_loop::ActiveEventLoop,
    app: &mut dyn ApplicationHandler<T>,
    event: &TouchEventData,
) {
    match event.event_type {
        OhosTouchEvent::Move | OhosTouchEvent::Cancel => {
            if event.touch_points.is_empty() {
                emit_touch_point(
                    window_target,
                    app,
                    event.event_type,
                    event.id,
                    event.x,
                    event.y,
                    event.force,
                    event.device_id,
                );
            } else {
                for point in &event.touch_points {
                    emit_touch_point(
                        window_target,
                        app,
                        point.event_type,
                        point.id,
                        point.x,
                        point.y,
                        point.force,
                        event.device_id,
                    );
                }
            }
        },
        OhosTouchEvent::Down | OhosTouchEvent::Up => {
            if let Some(point) = event.touch_points.iter().find(|point| point.id == event.id) {
                emit_touch_point(
                    window_target,
                    app,
                    point.event_type,
                    point.id,
                    point.x,
                    point.y,
                    point.force,
                    event.device_id,
                );
            } else {
                emit_touch_point(
                    window_target,
                    app,
                    event.event_type,
                    event.id,
                    event.x,
                    event.y,
                    event.force,
                    event.device_id,
                );
            }
        },
        OhosTouchEvent::Unknown => trace!("Ignoring an OHOS touch event with unknown action"),
    }
}

/// Map an OHOS mouse button to the winit model.
fn map_mouse_button(button: OhosMouseButton) -> event::MouseButton {
    match button {
        OhosMouseButton::LeftButton => event::MouseButton::Left,
        OhosMouseButton::RightButton => event::MouseButton::Right,
        OhosMouseButton::MiddleButton => event::MouseButton::Middle,
        OhosMouseButton::BackButton => event::MouseButton::Back,
        OhosMouseButton::ForwardButton => event::MouseButton::Forward,
        _ => event::MouseButton::Other(0),
    }
}

/// Dispatch `CursorEntered` on the pointer's first observation.
fn ensure_mouse_entered<T: 'static>(
    window_target: &event_loop::ActiveEventLoop,
    app: &mut dyn ApplicationHandler<T>,
    input: &mut InputState,
    device_id: event::DeviceId,
) {
    if input.mouse_inside {
        return;
    }
    input.mouse_inside = true;
    dispatch_window_event(
        window_target,
        app,
        event::WindowEvent::CursorEntered { device_id },
    );
}

/// Dispatch `CursorLeft` when the pointer leaves the XComponent.
fn handle_hover_event<T: 'static>(
    window_target: &event_loop::ActiveEventLoop,
    app: &mut dyn ApplicationHandler<T>,
    input: &mut InputState,
    hovered: bool,
) {
    info!("OHOS hover: {hovered}");
    let device_id = event::DeviceId(DeviceId(0));
    if hovered {
        ensure_mouse_entered(window_target, app, input, device_id);
    } else if input.mouse_inside {
        input.mouse_inside = false;
        dispatch_window_event(
            window_target,
            app,
            event::WindowEvent::CursorLeft { device_id },
        );
    }
}

/// Translate an OHOS mouse event into cursor motion / button window events.
fn handle_mouse_event<T: 'static>(
    window_target: &event_loop::ActiveEventLoop,
    app: &mut dyn ApplicationHandler<T>,
    input: &mut InputState,
    mouse_event: &MouseEventData,
) {
    let device_id = event::DeviceId(DeviceId(0));
    let position = PhysicalPosition::new(f64::from(mouse_event.x), f64::from(mouse_event.y));
    trace!(
        "OHOS mouse: {:?} ({:.1},{:.1}) btn={:?}",
        mouse_event.action, mouse_event.x, mouse_event.y, mouse_event.button
    );

    if matches!(
        mouse_event.action,
        MouseAction::Press | MouseAction::Release | MouseAction::Move
    ) {
        ensure_mouse_entered(window_target, app, input, device_id);
    }

    match mouse_event.action {
        MouseAction::Move => {
            dispatch_window_event(
                window_target,
                app,
                event::WindowEvent::CursorMoved { device_id, position },
            );
        },
        MouseAction::Press | MouseAction::Release => {
            let pressed = mouse_event.action == MouseAction::Press;
            input.mouse_button_down = pressed;
            dispatch_window_event(
                window_target,
                app,
                event::WindowEvent::MouseInput {
                    device_id,
                    state: if pressed {
                        event::ElementState::Pressed
                    } else {
                        event::ElementState::Released
                    },
                    button: map_mouse_button(mouse_event.button),
                },
            );
        },
        _ => trace!(
            "Ignoring an OHOS mouse action: {:?}",
            mouse_event.action
        ),
    }
}

/// Track a key transition in the held-key set (auto-repeat edge detection)
/// without touching lock state.
fn track_pressed_key(input: &mut InputState, keycode: Keycode, state: event::ElementState) {
    match state {
        event::ElementState::Pressed => {
            if !input.pressed_keys.contains(&keycode) {
                input.pressed_keys.push(keycode);
            }
        },
        event::ElementState::Released => {
            input.pressed_keys.retain(|code| *code != keycode);
        },
    }
}

/// Track held keys and flip lock state on lock-key press edges. Used by the raw
/// XComponent stream, which carries no system lock state; the ArkUI stream
/// adopts the reported state instead and only calls [`track_pressed_key`].
fn sync_key_state(input: &mut InputState, keycode: Keycode, state: event::ElementState) {
    let pressed = state.is_pressed();
    let held = pressed && input.pressed_keys.contains(&keycode);
    track_pressed_key(input, keycode, state);
    if pressed && !held {
        if keycode == Keycode::CapsLock {
            input.caps_lock = !input.caps_lock;
        }
        if keycode == Keycode::NumLock {
            input.num_lock = !input.num_lock;
        }
    }
}

/// Update the per-side modifier slots; recomputes the aggregate flags when a
/// slot flips. OHOS reports no left/right distinction in the aggregate, so
/// Meta maps onto winit 0.30's `SUPER` like the keycode table does.
fn update_modifiers(input: &mut InputState, keycode: Keycode, state: event::ElementState) {
    let pressed = state.is_pressed();
    let changed = match keycode {
        Keycode::ShiftLeft => {
            let before = input.lshift;
            input.lshift = pressed;
            before != pressed
        },
        Keycode::ShiftRight => {
            let before = input.rshift;
            input.rshift = pressed;
            before != pressed
        },
        Keycode::CtrlLeft => {
            let before = input.lctrl;
            input.lctrl = pressed;
            before != pressed
        },
        Keycode::CtrlRight => {
            let before = input.rctrl;
            input.rctrl = pressed;
            before != pressed
        },
        Keycode::AltLeft => {
            let before = input.lalt;
            input.lalt = pressed;
            before != pressed
        },
        Keycode::AltRight => {
            let before = input.ralt;
            input.ralt = pressed;
            before != pressed
        },
        Keycode::MetaLeft => {
            let before = input.lmeta;
            input.lmeta = pressed;
            before != pressed
        },
        Keycode::MetaRight => {
            let before = input.rmeta;
            input.rmeta = pressed;
            before != pressed
        },
        _ => return,
    };
    if !changed {
        return;
    }
    let mut modifiers = ModifiersState::empty();
    if input.lshift || input.rshift {
        modifiers.insert(ModifiersState::SHIFT);
    }
    if input.lctrl || input.rctrl {
        modifiers.insert(ModifiersState::CONTROL);
    }
    if input.lalt || input.ralt {
        modifiers.insert(ModifiersState::ALT);
    }
    if input.lmeta || input.rmeta {
        modifiers.insert(ModifiersState::SUPER);
    }
    input.modifiers = modifiers;
}

fn input_key_pressed(state: *mut ohos_multi_modal_input_sys::Input_KeyState, key_code: i32) -> Option<bool> {
    unsafe {
        ohos_multi_modal_input_sys::OH_Input_SetKeyCode(state, key_code);
        if ohos_multi_modal_input_sys::OH_Input_GetKeyState(state)
            != ohos_multi_modal_input_sys::Input_Result_INPUT_SUCCESS
        {
            return None;
        }
        Some(
            ohos_multi_modal_input_sys::OH_Input_GetKeyPressed(state)
                == ohos_multi_modal_input_sys::Input_KeyStateAction_KEY_PRESSED,
        )
    }
}

fn reconcile_released_modifiers<T: 'static>(
    window_target: &event_loop::ActiveEventLoop,
    app: &mut dyn ApplicationHandler<T>,
    input: &mut InputState,
) {
    use ohos_multi_modal_input_sys as input_sys;
    if input.modifiers.is_empty() {
        return;
    }
    let state = unsafe { input_sys::OH_Input_CreateKeyState() };
    if state.is_null() {
        return;
    }
    let before = input.modifiers;
    let held = [
        (input_sys::Input_KeyCode_KEYCODE_SHIFT_LEFT, Keycode::ShiftLeft, input.lshift),
        (input_sys::Input_KeyCode_KEYCODE_SHIFT_RIGHT, Keycode::ShiftRight, input.rshift),
        (input_sys::Input_KeyCode_KEYCODE_CTRL_LEFT, Keycode::CtrlLeft, input.lctrl),
        (input_sys::Input_KeyCode_KEYCODE_CTRL_RIGHT, Keycode::CtrlRight, input.rctrl),
        (input_sys::Input_KeyCode_KEYCODE_ALT_LEFT, Keycode::AltLeft, input.lalt),
        (input_sys::Input_KeyCode_KEYCODE_ALT_RIGHT, Keycode::AltRight, input.ralt),
        (input_sys::Input_KeyCode_KEYCODE_META_LEFT, Keycode::MetaLeft, input.lmeta),
        (input_sys::Input_KeyCode_KEYCODE_META_RIGHT, Keycode::MetaRight, input.rmeta),
    ];
    for (code, keycode, tracked) in held {
        if tracked && input_key_pressed(state, code) == Some(false) {
            update_modifiers(input, keycode, event::ElementState::Released);
            input.pressed_keys.retain(|pressed| *pressed != keycode);
        }
    }
    let mut raw_state = state;
    unsafe { input_sys::OH_Input_DestroyKeyState(&mut raw_state) };
    if before != input.modifiers {
        info!("OHOS: reconciled released modifiers before wheel input");
        dispatch_window_event(
            window_target,
            app,
            event::WindowEvent::ModifiersChanged(input.modifiers.into()),
        );
    }
}

/// Translate a physical key transition into `KeyboardInput` (plus a leading
/// `ModifiersChanged` when a modifier slot flipped).
fn emit_key_event<T: 'static>(
    window_target: &event_loop::ActiveEventLoop,
    app: &mut dyn ApplicationHandler<T>,
    input: &mut InputState,
    keycode: Keycode,
    state: event::ElementState,
    device_id: event::DeviceId,
    is_synthetic: bool,
    unicode: Option<char>,
) {
    let modifiers_before = input.modifiers;
    update_modifiers(input, keycode, state);
    if input.modifiers != modifiers_before {
        dispatch_window_event(
            window_target,
            app,
            event::WindowEvent::ModifiersChanged(input.modifiers.into()),
        );
    }

    let logical_key = keycodes::resolve_logical_key(
        keycode,
        unicode,
        input.modifiers.shift_key(),
        input.caps_lock,
        input.num_lock,
    );
    let text = keycodes::resolve_key_text(&logical_key, state, input.modifiers, unicode);
    dispatch_window_event(
        window_target,
        app,
        event::WindowEvent::KeyboardInput {
            device_id,
            event: event::KeyEvent {
                physical_key: keycodes::to_physical_key(keycode),
                logical_key,
                text,
                location: keycodes::to_location(keycode),
                state,
                repeat: false,
                platform_specific: KeyEventExtra {},
            },
            is_synthetic,
        },
    );
}

/// Emit a pressed/released pair for a key the IME or system injected.
fn emit_synthetic_key<T: 'static>(
    window_target: &event_loop::ActiveEventLoop,
    app: &mut dyn ApplicationHandler<T>,
    input: &mut InputState,
    keycode: Keycode,
) {
    for state in [event::ElementState::Pressed, event::ElementState::Released] {
        sync_key_state(input, keycode, state);
        // These keys are the IME panel asking for a real edit (Backspace, Enter,
        // Copy/Paste, Select-All), not winit's focus-change placeholders.
        // egui-winit drops synthetic *presses* outright, so mark them real.
        emit_key_event(
            window_target,
            app,
            input,
            keycode,
            state,
            event::DeviceId(DeviceId::dummy()),
            false,
            None,
        );
    }
}

/// Translate an OHOS key event from the XComponent callback.
fn handle_key_event<T: 'static>(
    window_target: &event_loop::ActiveEventLoop,
    app: &mut dyn ApplicationHandler<T>,
    input: &mut InputState,
    key: &KeyEventData,
) {
    let state = match key.action {
        Action::Down => event::ElementState::Pressed,
        Action::Up => event::ElementState::Released,
        Action::Unknown => {
            trace!("Ignoring an OHOS key event with unknown action");
            return;
        },
    };
    sync_key_state(input, key.code, state);
    emit_key_event(
        window_target,
        app,
        input,
        key.code,
        state,
        event::DeviceId(DeviceId(key.device_id as i32)),
        false,
        None,
    );
}

/// Translate an IME deletion request into synthetic key pairs.
///
/// winit 0.30 has no `Ime::DeleteSurrounding`; key presses let the
/// application apply its own deletion rules.
fn handle_ime_deletion<T: 'static>(
    window_target: &event_loop::ActiveEventLoop,
    app: &mut dyn ApplicationHandler<T>,
    input: &mut InputState,
    backward: bool,
    count: usize,
) {
    let key = if backward { Keycode::Del } else { Keycode::ForwardDel };
    for _ in 0..count {
        emit_synthetic_key(window_target, app, input, key);
    }
}

/// Translate IME panel events into winit `Ime` events and synthetic keys.
fn handle_ime_event<T: 'static>(
    window_target: &event_loop::ActiveEventLoop,
    app: &mut dyn ApplicationHandler<T>,
    input: &mut InputState,
    event: oha::ImeEvent,
) {
    match event {
        oha::ImeEvent::TextInputEvent(data) => {
            dispatch_window_event(
                window_target,
                app,
                event::WindowEvent::Ime(event::Ime::Commit(data.text.clone())),
            );
        },
        oha::ImeEvent::PreviewTextEvent { text, .. } => {
            dispatch_window_event(
                window_target,
                app,
                event::WindowEvent::Ime(event::Ime::Preedit(
                    text.clone(),
                    Some((text.len(), text.len())),
                )),
            );
        },
        oha::ImeEvent::FinishPreviewEvent => {
            dispatch_window_event(
                window_target,
                app,
                event::WindowEvent::Ime(event::Ime::Preedit(String::new(), None)),
            );
        },
        oha::ImeEvent::BackspaceEvent(count) => {
            handle_ime_deletion(window_target, app, input, true, count.max(0) as usize);
        },
        oha::ImeEvent::DeleteForwardEvent(count) => {
            handle_ime_deletion(window_target, app, input, false, count.max(0) as usize);
        },
        oha::ImeEvent::MoveCursorEvent(direction) => {
            let key = match direction {
                oha::ime::Direction::Left => Some(Keycode::DpadLeft),
                oha::ime::Direction::Right => Some(Keycode::DpadRight),
                oha::ime::Direction::Up => Some(Keycode::DpadUp),
                oha::ime::Direction::Down => Some(Keycode::DpadDown),
                oha::ime::Direction::None => None,
            };
            if let Some(key) = key {
                emit_synthetic_key(window_target, app, input, key);
            }
        },
        oha::ImeEvent::ExtendActionEvent(action) => {
            let (key, select_all) = match action {
                oha::ime::Action::Copy => (Keycode::Copy, false),
                oha::ime::Action::Cut => (Keycode::Cut, false),
                oha::ime::Action::Paste => (Keycode::Paste, false),
                oha::ime::Action::SelectAll => (Keycode::A, true),
            };
            let modifiers = input.modifiers;
            if select_all {
                input.modifiers |= ModifiersState::CONTROL;
                dispatch_window_event(
                    window_target,
                    app,
                    event::WindowEvent::ModifiersChanged(input.modifiers.into()),
                );
            }
            emit_synthetic_key(window_target, app, input, key);
            if select_all {
                input.modifiers = modifiers;
                dispatch_window_event(
                    window_target,
                    app,
                    event::WindowEvent::ModifiersChanged(input.modifiers.into()),
                );
            }
        },
        // winit has no portable selection event.
        oha::ImeEvent::SelectionEvent { .. } => {
            trace!("Ignoring an OHOS IME selection event");
        },
        oha::ImeEvent::EnterEvent(_) => {
            emit_synthetic_key(window_target, app, input, Keycode::Enter);
        },
        oha::ImeEvent::ImeStatusEvent(status) => match status {
            oha::ime::KeyboardStatus::Show => {
                dispatch_window_event(
                    window_target,
                    app,
                    event::WindowEvent::Ime(event::Ime::Enabled),
                );
            },
            oha::ime::KeyboardStatus::Hide => {
                dispatch_window_event(
                    window_target,
                    app,
                    event::WindowEvent::Ime(event::Ime::Disabled),
                );
            },
            oha::ime::KeyboardStatus::None => {
                trace!("Ignoring an empty OHOS IME status event");
            },
        },
    }
}

/// Map an ArkUI pointer action onto a winit touch phase.
fn touch_phase_from_arkui(action: UIInputAction) -> event::TouchPhase {
    match action {
        UIInputAction::Down => event::TouchPhase::Started,
        UIInputAction::Move => event::TouchPhase::Moved,
        UIInputAction::Up => event::TouchPhase::Ended,
        UIInputAction::Cancel => event::TouchPhase::Cancelled,
        #[allow(unreachable_patterns)]
        _ => event::TouchPhase::Moved,
    }
}

/// Translate a wheel / touchpad axis event into `MouseWheel`.
fn handle_axis_event<T: 'static>(
    window_target: &event_loop::ActiveEventLoop,
    app: &mut dyn ApplicationHandler<T>,
    input: &mut InputState,
    event: &oha::AxisEventData,
) {
    // The official pinch reading: a two-finger touchpad pinch arrives as an axis
    // carrying the cumulative scale — it zooms and never scrolls.
    if let Some(scale) = event.pinch_scale {
        emit_pinch(window_target, app, input, scale);
        return;
    }
    end_pinch(window_target, app, input);
    reconcile_released_modifiers(window_target, app, input);
    let mouse_wheel = event.pointer.tool_type == UIInputToolType::Mouse;
    trace!(
        "OHOS axis: tool={:?} action={:?} ({:.1},{:.1}) dx={:.2} dy={:.2} step={} src={:?}",
        event.pointer.tool_type,
        event.pointer.action,
        event.pointer.x,
        event.pointer.y,
        event.delta_x,
        event.delta_y,
        event.scroll_step,
        event.pointer.source_type
    );
    let (raw_x, raw_y) = if mouse_wheel
        && event.delta_x == 0.0
        && event.delta_y == 0.0
        && event.scroll_step != 0
    {
        (0.0, f64::from(event.scroll_step) * 15.0)
    } else {
        (event.delta_x, event.delta_y)
    };
    if mouse_wheel && raw_x == 0.0 && raw_y == 0.0 {
        return;
    }
    // OHOS wheel values are degrees (15 per notch); touchpads use pixels.
    // Positive OHOS values scroll down/right, opposite winit's convention.
    let delta = if mouse_wheel {
        event::MouseScrollDelta::LineDelta(
            (-raw_x / 15.0) as f32,
            (-raw_y / 15.0) as f32,
        )
    } else {
        event::MouseScrollDelta::PixelDelta(PhysicalPosition::new(
            -event.delta_x,
            -event.delta_y,
        ))
    };
    dispatch_window_event(
        window_target,
        app,
        event::WindowEvent::MouseWheel {
            device_id: event::DeviceId(DeviceId(0)),
            delta,
            phase: if mouse_wheel {
                event::TouchPhase::Moved
            } else {
                touch_phase_from_arkui(event.pointer.action)
            },
        },
    );
}

/// Emit one pinch step: from the cumulative scale to winit's logarithmic delta,
/// starting the gesture on the first sample and ending it when the scale stream
/// stops. A pinch in progress suppresses pan scrolling.
fn emit_pinch<T: 'static>(
    window_target: &event_loop::ActiveEventLoop,
    app: &mut dyn ApplicationHandler<T>,
    input: &mut InputState,
    scale: f64,
) {
    if !(scale.is_finite() && scale > 0.0) {
        return;
    }
    let phase = if input.pinch_active {
        event::TouchPhase::Moved
    } else {
        input.pinch_active = true;
        input.pinch_last_scale = scale;
        event::TouchPhase::Started
    };
    let previous = if input.pinch_last_scale > 0.0 { input.pinch_last_scale } else { 1.0 };
    let delta = if phase == event::TouchPhase::Started {
        0.0
    } else {
        (scale / previous).ln()
    };
    input.pinch_last_scale = scale;
    dispatch_window_event(
        window_target,
        app,
        event::WindowEvent::PinchGesture {
            device_id: event::DeviceId(DeviceId(0)),
            delta,
            phase,
        },
    );
}

/// Close a pinch that is in progress (a non-pinch axis sample or a gesture end).
fn end_pinch<T: 'static>(
    window_target: &event_loop::ActiveEventLoop,
    app: &mut dyn ApplicationHandler<T>,
    input: &mut InputState,
) {
    if !input.pinch_active {
        return;
    }
    input.pinch_active = false;
    input.pinch_last_scale = 1.0;
    dispatch_window_event(
        window_target,
        app,
        event::WindowEvent::PinchGesture {
            device_id: event::DeviceId(DeviceId(0)),
            delta: 0.0,
            phase: event::TouchPhase::Ended,
        },
    );
}

/// The ArkUI pinch gesture (Touchpad tool only): its cumulative scale feeds
/// [`emit_pinch`]; the pointer fields carry no routing information here.
fn handle_pinch_gesture<T: 'static>(
    window_target: &event_loop::ActiveEventLoop,
    app: &mut dyn ApplicationHandler<T>,
    input: &mut InputState,
    event: &oha::PinchGestureEvent,
) {
    trace!(
        "OHOS pinch: tool={:?} phase={:?} scale={:.3} delta={:.3}",
        event.pointer.tool_type, event.phase, event.scale, event.delta_scale
    );
    match event.phase {
        oha::GesturePhase::Start | oha::GesturePhase::Update => {
            emit_pinch(window_target, app, input, f64::from(event.scale));
        }
        oha::GesturePhase::End | oha::GesturePhase::Cancel => {
            end_pinch(window_target, app, input);
        }
    }
}

/// Translate a touchpad-driven ArkUI pan gesture into `MouseWheel`.
///
/// On 2-in-1 form factors the touchpad's two-finger scroll never reaches the
/// XComponent axis callback; ArkUI surfaces it only as a pan gesture whose
/// pointer tool is `Touchpad`. Finger pans keep flowing through the raw touch
/// stream, so only the touchpad tool is translated here.
fn handle_pan_gesture<T: 'static>(
    window_target: &event_loop::ActiveEventLoop,
    app: &mut dyn ApplicationHandler<T>,
    p: &ActiveEventLoop,
    input: &mut InputState,
    event: &oha::PanGestureEvent,
) {
    if event.pointer.tool_type == UIInputToolType::Mouse {
        if event.phase != oha::GesturePhase::Start {
            return;
        }
        let dx = if event.delta_x > 0.0 { 1.0 } else if event.delta_x < 0.0 { -1.0 } else { 0.0 };
        let dy = if event.delta_y > 0.0 { 1.0 } else if event.delta_y < 0.0 { -1.0 } else { 0.0 };
        if dx == 0.0 && dy == 0.0 {
            return;
        }
        reconcile_released_modifiers(window_target, app, input);
        let scale = lock_window_state(&p.window_state).scale_factor;
        info!("OHOS mouse pan wheel: dx={dx} dy={dy} scale={scale:.2}");
        dispatch_window_event(
            window_target,
            app,
            event::WindowEvent::MouseWheel {
                device_id: event::DeviceId(DeviceId(0)),
                delta: event::MouseScrollDelta::PixelDelta(PhysicalPosition::new(
                    dx * 48.0 * scale,
                    dy * 48.0 * scale,
                )),
                phase: event::TouchPhase::Moved,
            },
        );
        return;
    }
    if event.pointer.tool_type != UIInputToolType::Touchpad {
        return;
    }
    reconcile_released_modifiers(window_target, app, input);
    // A pinch in progress owns its two fingers; panning with them must not scroll.
    if input.pinch_active {
        return;
    }
    // A held button is a drag (a text selection, a moved item): the pointer belongs to the
    // app, and translating the pan would scroll the content out from under the drag. A
    // touchpad scroll is two fingers on the surface and holds no button, so it still
    // arrives as a pan here.
    if input.mouse_button_down {
        return;
    }
    let scale = lock_window_state(&p.window_state).scale_factor;
    trace!(
        "OHOS pan: phase={:?} d=({:.1},{:.1}) off=({:.1},{:.1}) v=({:.1},{:.1}) @ scale {:.2}",
        event.phase,
        event.delta_x,
        event.delta_y,
        event.offset_x,
        event.offset_y,
        event.velocity_x,
        event.velocity_y,
        scale
    );
    let phase = match event.phase {
        oha::GesturePhase::Start | oha::GesturePhase::Update => event::TouchPhase::Moved,
        oha::GesturePhase::End => event::TouchPhase::Ended,
        oha::GesturePhase::Cancel => event::TouchPhase::Cancelled,
    };
    // Pan offsets track the fingers in vp; scale vp to physical pixels and
    // keep the finger direction, which matches the OHOS system scroll
    // convention (content follows the fingers).
    dispatch_window_event(
        window_target,
        app,
        event::WindowEvent::MouseWheel {
            device_id: event::DeviceId(DeviceId(0)),
            delta: event::MouseScrollDelta::PixelDelta(PhysicalPosition::new(
                event.delta_x as f64 * scale,
                event.delta_y as f64 * scale,
            )),
            phase,
        },
    );
}

/// Handle ArkUI stream input. Pointer/gesture events duplicate the raw
/// XComponent stream, so only the axis (wheel/touchpad scroll) and the
/// richer ArkUI keyboard stream (Unicode + lock state) are translated.
fn handle_arkui_input_event<T: 'static>(
    window_target: &event_loop::ActiveEventLoop,
    app: &mut dyn ApplicationHandler<T>,
    p: &ActiveEventLoop,
    input: &mut InputState,
    event: oha::ArkUiInputEvent,
) {
    match event {
        oha::ArkUiInputEvent::Axis(axis) => {
            handle_axis_event(window_target, app, input, &axis);
        },
        oha::ArkUiInputEvent::Gesture(gesture) => match gesture {
            oha::GestureEvent::Pan(pan) => {
                handle_pan_gesture(window_target, app, p, input, &pan);
            },
            oha::GestureEvent::Pinch(pinch) => {
                handle_pinch_gesture(window_target, app, input, &pinch);
            },
            other => {
                trace!("OHOS: ignoring an ArkUI gesture: {other:?}");
            },
        },
        oha::ArkUiInputEvent::Key(key) => {
            handle_arkui_key_event(window_target, app, input, &key);
        },
        // Focus is already covered by the ability's GainedFocus/LostFocus
        // lifecycle; pointer/gesture events duplicate the raw stream.
        other => {
            trace!("OHOS: ignoring ArkUI input metadata: {other:?}");
        },
    }
}

/// Translate an ArkUI keyboard transition (Unicode + authoritative lock state)
/// into a winit `KeyboardInput`.
///
/// This is the preferred stream when `KeyboardInputDelivery::ArkUi` is active:
/// it carries the system-translated character and the reported CapsLock/NumLock
/// state, which the raw XComponent stream lacks. The same physical key is never
/// delivered through both streams, but the raw path is kept as a fallback for
/// runtimes that reject ArkUI delivery (API < 14).
fn handle_arkui_key_event<T: 'static>(
    window_target: &event_loop::ActiveEventLoop,
    app: &mut dyn ApplicationHandler<T>,
    input: &mut InputState,
    key: &KeyboardEventData,
) {
    let state = match key.action {
        Action::Down => event::ElementState::Pressed,
        Action::Up => event::ElementState::Released,
        Action::Unknown => {
            trace!("Ignoring an OHOS ArkUI key event with unknown action");
            return;
        },
    };

    // The system reports the authoritative lock state (API 19+); adopt it so
    // `resolve_logical_key` reflects CapsLock/NumLock even when it changed
    // outside this process (e.g. a hardware toggle or system shortcut).
    if let Some(caps_lock) = key.caps_lock {
        input.caps_lock = caps_lock;
    }
    if let Some(num_lock) = key.num_lock {
        input.num_lock = num_lock;
    }

    // Track the held-key set without toggling lock state: the system-reported
    // `caps_lock`/`num_lock` above is authoritative, so the lock-key edge
    // detection used by the raw stream would double-toggle it.
    track_pressed_key(input, key.code, state);

    // The IME consumed this transition; update state but do not dispatch a
    // shortcut or insert hardware text for it.
    if key.ime_consumed {
        trace!("OHOS: ArkUI key {:?} consumed by the IME", key.code);
        return;
    }

    let unicode = char::from_u32(key.unicode);
    emit_key_event(
        window_target,
        app,
        input,
        key.code,
        state,
        event::DeviceId(DeviceId(key.device_id as i32)),
        false,
        unicode,
    );
}

/// Normalize an OHOS touch force reading into `[0, 1]`.
fn normalized_force(force: f32) -> f64 {
    if force.is_finite() {
        force.clamp(0.0, 1.0) as f64
    } else {
        0.0
    }
}

pub struct EventLoopProxy<T: 'static> {
    user_events_sender: mpsc::Sender<T>,
    waker: oha::OpenHarmonyWaker,
}

impl<T: 'static> Clone for EventLoopProxy<T> {
    fn clone(&self) -> Self {
        EventLoopProxy {
            user_events_sender: self.user_events_sender.clone(),
            waker: self.waker.clone(),
        }
    }
}

impl<T: 'static> EventLoopProxy<T> {
    pub fn send_event(&self, event: T) -> Result<(), event_loop::EventLoopClosed<T>> {
        self.user_events_sender
            .send(event)
            .map_err(|err| event_loop::EventLoopClosed(err.0))?;
        // Wake the ability event loop so it schedules a `UserEvent` callback
        // turn that drains the channel above.
        self.waker.wake();
        Ok(())
    }
}

pub struct ActiveEventLoop {
    openharmony_app: oha::OpenHarmonyApp,
    window_state: SharedWindowState,
    control_flow: Cell<ControlFlow>,
    exit: Cell<bool>,
}

impl ActiveEventLoop {
    /// The `OpenHarmonyApp` this event loop was created with.
    pub fn openharmony_app(&self) -> &oha::OpenHarmonyApp {
        &self.openharmony_app
    }
    pub fn primary_monitor(&self) -> Option<MonitorHandle> {
        primary_monitor_handle()
    }

    pub fn create_custom_cursor(&self, source: CustomCursorSource) -> CustomCursor {
        let _ = source.inner;
        CustomCursor { inner: PlatformCustomCursor }
    }

    pub fn available_monitors(&self) -> VecDeque<MonitorHandle> {
        available_monitor_handles()
    }

    #[inline]
    pub fn listen_device_events(&self, _allowed: DeviceEvents) {}

    #[inline]
    pub fn system_theme(&self) -> Option<Theme> {
        // The ability's configuration carries the system colour mode; a 2-in-1
        // desktop's dark mode preference lives there (0 dark, 1 light).
        let app = OPENHARMONY_APP.lock().ok().and_then(|slot| slot.clone())?;
        match app.config().color_mode {
            oha::ColorMode::Dark => Some(Theme::Dark),
            oha::ColorMode::Light => Some(Theme::Light),
            _ => None,
        }
    }

    #[cfg(feature = "rwh_06")]
    #[inline]
    pub fn raw_display_handle_rwh_06(
        &self,
    ) -> Result<rwh_06::RawDisplayHandle, rwh_06::HandleError> {
        Ok(rwh_06::RawDisplayHandle::Ohos(rwh_06::OhosDisplayHandle::new()))
    }

    pub(crate) fn set_control_flow(&self, control_flow: ControlFlow) {
        self.control_flow.set(control_flow)
    }

    pub(crate) fn control_flow(&self) -> ControlFlow {
        self.control_flow.get()
    }

    pub(crate) fn exit(&self) {
        self.exit.set(true)
    }

    pub(crate) fn clear_exit(&self) {
        self.exit.set(false)
    }

    pub(crate) fn exiting(&self) -> bool {
        self.exit.get()
    }

    pub(crate) fn owned_display_handle(&self) -> OwnedDisplayHandle {
        OwnedDisplayHandle
    }
}

#[derive(Clone)]
pub(crate) struct OwnedDisplayHandle;

impl OwnedDisplayHandle {
    #[cfg(feature = "rwh_06")]
    #[inline]
    pub fn raw_display_handle_rwh_06(
        &self,
    ) -> Result<rwh_06::RawDisplayHandle, rwh_06::HandleError> {
        Ok(rwh_06::OhosDisplayHandle::new().into())
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct WindowId;

impl WindowId {
    pub const fn dummy() -> Self {
        WindowId
    }
}

impl From<WindowId> for u64 {
    fn from(_: WindowId) -> Self {
        0
    }
}

impl From<u64> for WindowId {
    fn from(_: u64) -> Self {
        Self
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct DeviceId(i32);

impl DeviceId {
    pub const fn dummy() -> Self {
        DeviceId(0)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PlatformSpecificWindowAttributes;

pub(crate) struct Window {
    window_state: SharedWindowState,
    waker: oha::OpenHarmonyWaker,
}

impl Window {
    pub(crate) fn new(
        el: &ActiveEventLoop,
        _window_attrs: window::WindowAttributes,
    ) -> Result<Self, error::OsError> {
        {
            let mut ws = lock_window_state(&el.window_state);
            ws.window_created = true;
        }
        Ok(Window {
            window_state: Arc::clone(&el.window_state),
            waker: el.openharmony_app.create_waker(),
        })
    }

    pub(crate) fn maybe_queue_on_main(&self, f: impl FnOnce(&Self) + Send + 'static) {
        f(self)
    }

    pub(crate) fn maybe_wait_on_main<R: Send>(&self, f: impl FnOnce(&Self) -> R + Send) -> R {
        f(self)
    }

    pub fn id(&self) -> WindowId {
        WindowId
    }

    pub fn primary_monitor(&self) -> Option<MonitorHandle> {
        primary_monitor_handle()
    }

    pub fn available_monitors(&self) -> VecDeque<MonitorHandle> {
        available_monitor_handles()
    }

    pub fn current_monitor(&self) -> Option<MonitorHandle> {
        // A single XComponent window lives on the primary display.
        primary_monitor_handle()
    }

    pub fn scale_factor(&self) -> f64 {
        lock_window_state(&self.window_state).scale_factor
    }

    pub fn request_redraw(&self) {
        lock_window_state(&self.window_state).redraw_pending = true;
        // The ability delivers `WindowRedraw` every vsync while frame
        // callbacks deliver continuously; the wake is a belt-and-braces nudge
        // for modes where the frame callback only runs when scheduled.
        self.waker.wake();
    }

    pub fn pre_present_notify(&self) {}

    pub fn inner_position(&self) -> Result<PhysicalPosition<i32>, error::NotSupportedError> {
        Err(error::NotSupportedError::new())
    }

    pub fn outer_position(&self) -> Result<PhysicalPosition<i32>, error::NotSupportedError> {
        Err(error::NotSupportedError::new())
    }

    pub fn set_outer_position(&self, _position: Position) {}

    pub fn inner_size(&self) -> PhysicalSize<u32> {
        lock_window_state(&self.window_state).size
    }

    pub fn request_inner_size(&self, _size: Size) -> Option<PhysicalSize<u32>> {
        // The XComponent surface size is Ability-managed; report the actual
        // size back so callers converge on reality.
        Some(self.inner_size())
    }

    pub fn outer_size(&self) -> PhysicalSize<u32> {
        self.inner_size()
    }

    pub fn set_min_inner_size(&self, _: Option<Size>) {}

    pub fn set_max_inner_size(&self, _: Option<Size>) {}

    pub fn resize_increments(&self) -> Option<PhysicalSize<u32>> {
        None
    }

    pub fn set_resize_increments(&self, _increments: Option<Size>) {}

    pub fn set_title(&self, _title: &str) {}

    pub fn set_transparent(&self, _transparent: bool) {}

    pub fn set_blur(&self, _blur: bool) {}

    pub fn set_visible(&self, _visibility: bool) {}

    pub fn is_visible(&self) -> Option<bool> {
        None
    }

    pub fn set_resizable(&self, _resizeable: bool) {}

    pub fn is_resizable(&self) -> bool {
        false
    }

    pub fn set_enabled_buttons(&self, _buttons: WindowButtons) {}

    pub fn enabled_buttons(&self) -> WindowButtons {
        WindowButtons::all()
    }

    pub fn set_minimized(&self, _minimized: bool) {}

    pub fn is_minimized(&self) -> Option<bool> {
        None
    }

    pub fn set_maximized(&self, _maximized: bool) {}

    pub fn is_maximized(&self) -> bool {
        false
    }

    pub fn set_fullscreen(&self, _monitor: Option<Fullscreen>) {}

    pub fn fullscreen(&self) -> Option<Fullscreen> {
        None
    }

    pub fn set_decorations(&self, _decorations: bool) {}

    pub fn is_decorated(&self) -> bool {
        true
    }

    pub fn set_window_level(&self, _level: WindowLevel) {}

    pub fn set_window_icon(&self, _window_icon: Option<crate::icon::Icon>) {}

    pub fn set_ime_cursor_area(&self, _position: Position, _size: Size) {}

    pub fn set_ime_allowed(&self, allowed: bool) {
        // A text field took (or lost) focus: attach the native editor and show the
        // system keyboard through it, or hide the keyboard without detaching. The
        // IME controller lives on the ability, reachable through the global slot.
        let app = OPENHARMONY_APP.lock().ok().and_then(|slot| slot.clone());
        let Some(app) = app else { return };
        if let Err(error) = app.set_ime_enabled(0, allowed) {
            info!("OHOS IME: {error}");
        }
    }

    pub fn set_ime_purpose(&self, _purpose: ImePurpose) {}

    pub fn reset_ime(&self) {}

    #[inline]
    pub fn reset_ime_with_request(&self, _request_id: u64) {}

    pub fn focus_window(&self) {}

    pub fn request_user_attention(&self, _request_type: Option<window::UserAttentionType>) {}

    pub fn set_cursor(&self, _: Cursor) {}

    pub fn set_cursor_position(&self, _: Position) -> Result<(), error::ExternalError> {
        Err(error::ExternalError::NotSupported(error::NotSupportedError::new()))
    }

    pub fn set_cursor_grab(&self, _: CursorGrabMode) -> Result<(), error::ExternalError> {
        Err(error::ExternalError::NotSupported(error::NotSupportedError::new()))
    }

    pub fn set_cursor_visible(&self, _: bool) {}

    pub fn drag_window(&self) -> Result<(), error::ExternalError> {
        Err(error::ExternalError::NotSupported(error::NotSupportedError::new()))
    }

    pub fn drag_resize_window(
        &self,
        _direction: ResizeDirection,
    ) -> Result<(), error::ExternalError> {
        Err(error::ExternalError::NotSupported(error::NotSupportedError::new()))
    }

    #[inline]
    pub fn show_window_menu(&self, _position: Position) {}

    pub fn set_cursor_hittest(&self, _hittest: bool) -> Result<(), error::ExternalError> {
        Err(error::ExternalError::NotSupported(error::NotSupportedError::new()))
    }

    #[cfg(feature = "rwh_06")]
    #[allow(deprecated)]
    pub fn raw_window_handle_rwh_06(&self) -> Result<rwh_06::RawWindowHandle, rwh_06::HandleError> {
        let raw = lock_window_state(&self.window_state)
            .raw_window
            .map(|raw_window| raw_window.raw())
            .filter(|raw| !raw.is_null());
        // SAFETY: the `RawWindow` we tracked is live between `SurfaceCreate`
        // and `SurfaceDestroy`, which is exactly the window this handle
        // describes. The pointer stays valid for as long as the handle is
        // handed out because the ability keeps the surface alive until
        // `SurfaceDestroy` clears it from the shared state first.
        raw.map(|raw| {
            rwh_06::RawWindowHandle::OhosNdk(rwh_06::OhosNdkWindowHandle::new(
                NonNull::new(raw).expect("raw native window must be non-null"),
            ))
        })
        .ok_or(rwh_06::HandleError::Unavailable)
    }

    #[cfg(feature = "rwh_06")]
    pub fn raw_display_handle_rwh_06(
        &self,
    ) -> Result<rwh_06::RawDisplayHandle, rwh_06::HandleError> {
        Ok(rwh_06::RawDisplayHandle::Ohos(rwh_06::OhosDisplayHandle::new()))
    }

    pub fn set_theme(&self, _theme: Option<Theme>) {}

    pub fn theme(&self) -> Option<Theme> {
        None
    }

    pub fn set_content_protected(&self, _protected: bool) {}

    pub fn has_focus(&self) -> bool {
        HAS_FOCUS.load(Ordering::Relaxed)
    }

    pub fn title(&self) -> String {
        String::new()
    }

    pub fn reset_dead_keys(&self) {}
}

#[derive(Default, Clone, Debug)]
pub struct OsError {
    message: String,
}

impl OsError {
    pub fn new(message: impl Into<String>) -> Self {
        OsError { message: message.into() }
    }
}

impl Display for OsError {
    fn fmt(&self, fmt: &mut Formatter<'_>) -> Result<(), fmt::Error> {
        fmt.write_str(&self.message)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MonitorHandle {
    display_id: u32,
}

impl MonitorHandle {
    pub(crate) fn new(display_id: u32) -> Self {
        Self { display_id }
    }

    /// Query the live display metadata for this handle; `None` when the
    /// display manager reports no display with this id (e.g. a disconnected
    /// external screen).
    fn info(&self) -> Option<oha::display::DisplayInfo> {
        oha::display::display_by_id(self.display_id).ok()
    }

    pub fn name(&self) -> Option<String> {
        self.info()
            .map(|info| info.name)
            .or_else(|| Some("OpenHarmony Display".to_owned()))
    }

    pub fn size(&self) -> PhysicalSize<u32> {
        self.info()
            .map(|info| PhysicalSize::new(info.width.max(0) as u32, info.height.max(0) as u32))
            .unwrap_or_else(|| PhysicalSize::new(0, 0))
    }

    pub fn position(&self) -> PhysicalPosition<i32> {
        (0, 0).into()
    }

    pub fn scale_factor(&self) -> f64 {
        self.info()
            .map(|info| {
                // `density_pixels` is the px-per-vp ratio, i.e. the scale
                // factor; fall back to the logical DPI ratio (160 dpi = 1.0).
                if info.density_pixels > 0.0 {
                    info.density_pixels as f64
                } else if info.density_dpi > 0.0 {
                    (info.density_dpi / 160.0) as f64
                } else {
                    1.0
                }
            })
            .unwrap_or(1.0)
    }

    pub fn refresh_rate_millihertz(&self) -> Option<u32> {
        // The display manager reports whole Hz; winit wants millihertz.
        self.info()
            .map(|info| info.refresh_rate.saturating_mul(1000))
    }

    pub fn video_modes(&self) -> impl Iterator<Item = VideoModeHandle> {
        let size = self.size().into();
        std::iter::once(VideoModeHandle {
            size,
            bit_depth: 32,
            refresh_rate_millihertz: self.refresh_rate_millihertz().unwrap_or(60000),
            monitor: *self,
        })
    }
}

/// The system's primary (default) display, if the display manager answers.
fn primary_monitor_handle() -> Option<MonitorHandle> {
    oha::display::primary_display()
        .ok()
        .map(|info| MonitorHandle::new(info.id))
}

/// Every connected display, preferring live metadata; falls back to the
/// primary display when enumeration fails so consumers always see one
/// monitor.
fn available_monitor_handles() -> VecDeque<MonitorHandle> {
    let mut monitors = VecDeque::new();
    match oha::display::all_displays() {
        Ok(displays) => {
            for display in displays {
                if display.is_alive {
                    monitors.push_back(MonitorHandle::new(display.id));
                }
            }
        },
        Err(error) => warn!("Failed to enumerate OHOS displays: {error}"),
    }
    if monitors.is_empty() {
        if let Some(primary) = primary_monitor_handle() {
            monitors.push_back(primary);
        }
    }
    monitors
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct VideoModeHandle {
    size: (u32, u32),
    bit_depth: u16,
    refresh_rate_millihertz: u32,
    monitor: MonitorHandle,
}

impl VideoModeHandle {
    pub fn size(&self) -> PhysicalSize<u32> {
        self.size.into()
    }

    pub fn bit_depth(&self) -> u16 {
        self.bit_depth
    }

    pub fn refresh_rate_millihertz(&self) -> u32 {
        self.refresh_rate_millihertz
    }

    pub fn monitor(&self) -> MonitorHandle {
        self.monitor
    }
}
