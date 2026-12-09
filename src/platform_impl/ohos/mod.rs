use std::cell::Cell;
use std::collections::VecDeque;
use std::fmt::{self, Display, Formatter};
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Mutex;
use std::time::Instant;

use openharmony_ability as oha;

use tracing::{trace, warn};

use crate::application::ApplicationHandler;
use crate::cursor::Cursor;
use crate::dpi::{PhysicalPosition, PhysicalSize, Position, Size};
use crate::error;
use crate::error::EventLoopError;
use crate::event;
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
                EventLoopError::OsError(error::OsError::new(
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
    focused: bool,
) {
    HAS_FOCUS.store(focused, Ordering::Relaxed);
    dispatch_event(
        app,
        window_target,
        event::Event::WindowEvent {
            window_id: window::WindowId(WindowId),
            event: event::WindowEvent::Focused(focused),
        },
    );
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
        oha::Event::GainedFocus => dispatch_focused(app, window_target, true),
        oha::Event::WindowFocusChanged { focused, .. } => {
            dispatch_focused(app, window_target, focused)
        },
        oha::Event::LostFocus => dispatch_focused(app, window_target, false),
        oha::Event::LowMemory => {
            dispatch_event(app, window_target, event::Event::MemoryWarning)
        },
        oha::Event::Resume(_) => {
            if !state.resumed {
                state.resumed = true;
                dispatch_event(app, window_target, event::Event::Resumed);
            }
        },
        oha::Event::Destroy => {
            state.destroyed = true;
            dispatch_event(app, window_target, event::Event::LoopExiting);
        },
        // The waker only schedules a callback; the user events themselves are
        // drained below.
        oha::Event::UserEvent => {},
        other => {
            trace!("OHOS: {:?} deferred to M2.3+", other.as_str());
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
    control_flow: Cell<ControlFlow>,
    exit: Cell<bool>,
}

impl ActiveEventLoop {
    /// The `OpenHarmonyApp` this event loop was created with.
    pub fn openharmony_app(&self) -> &oha::OpenHarmonyApp {
        &self.openharmony_app
    }
    pub fn primary_monitor(&self) -> Option<MonitorHandle> {
        Some(MonitorHandle)
    }

    pub fn create_custom_cursor(&self, source: CustomCursorSource) -> CustomCursor {
        let _ = source.inner;
        CustomCursor { inner: PlatformCustomCursor }
    }

    pub fn available_monitors(&self) -> VecDeque<MonitorHandle> {
        let mut v = VecDeque::with_capacity(1);
        v.push_back(MonitorHandle);
        v
    }

    #[inline]
    pub fn listen_device_events(&self, _allowed: DeviceEvents) {}

    #[inline]
    pub fn system_theme(&self) -> Option<Theme> {
        None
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

pub(crate) struct Window;

impl Window {
    pub(crate) fn new(
        _el: &ActiveEventLoop,
        _window_attrs: window::WindowAttributes,
    ) -> Result<Self, error::OsError> {
        // M2.3: create the window state bound to the ability's main window
        // (native surface, scale factor, redraw bookkeeping).
        todo!("M2.3: ohos window creation")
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
        Some(MonitorHandle)
    }

    pub fn available_monitors(&self) -> VecDeque<MonitorHandle> {
        let mut v = VecDeque::with_capacity(1);
        v.push_back(MonitorHandle);
        v
    }

    pub fn current_monitor(&self) -> Option<MonitorHandle> {
        Some(MonitorHandle)
    }

    pub fn scale_factor(&self) -> f64 {
        1.0
    }

    pub fn request_redraw(&self) {
        // M2.3: route through the ability window's frame callback.
        todo!("M2.3: ohos redraw request")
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
        PhysicalSize::new(0, 0)
    }

    pub fn request_inner_size(&self, _size: Size) -> Option<PhysicalSize<u32>> {
        Some(self.inner_size())
    }

    pub fn outer_size(&self) -> PhysicalSize<u32> {
        PhysicalSize::new(0, 0)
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

    pub fn set_ime_allowed(&self, _allowed: bool) {}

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
        todo!("M2.3: ohos native window handle")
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MonitorHandle;

impl MonitorHandle {
    pub fn name(&self) -> Option<String> {
        Some("OpenHarmony Display".to_owned())
    }

    pub fn size(&self) -> PhysicalSize<u32> {
        PhysicalSize::new(0, 0)
    }

    pub fn position(&self) -> PhysicalPosition<i32> {
        (0, 0).into()
    }

    pub fn scale_factor(&self) -> f64 {
        1.0
    }

    pub fn refresh_rate_millihertz(&self) -> Option<u32> {
        None
    }

    pub fn video_modes(&self) -> impl Iterator<Item = VideoModeHandle> {
        let size = self.size().into();
        std::iter::once(VideoModeHandle {
            size,
            bit_depth: 32,
            refresh_rate_millihertz: 60000,
            monitor: *self,
        })
    }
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
