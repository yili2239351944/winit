//! [OpenHarmony](https://www.openharmony.cn/) (OHOS) specific extensions.
//!
//! OHOS drives applications through the ability framework: the `#[ability]`
//! entry point runs on the NAPI main thread and must register its callbacks
//! and return instead of blocking. Winit's OHOS backend is therefore
//! register-and-return — it cannot block inside [`EventLoop::run`] — and the
//! application handler must be owned by the ability event loop.
//!
//! Use [`EventLoopExtOpenHarmony::run_app_openharmony`] to hand ownership of
//! your [`ApplicationHandler`] to the ability event loop, and provide the
//! [`OpenHarmonyApp`] either through [`EventLoopBuilderExtOpenHarmony`]
//! (explicit) or [`set_openharmony_app`] (global slot, for frameworks like
//! `eframe` that build the [`EventLoop`] internally).
//!
//! ```no_run
//! use winit::application::ApplicationHandler;
//! use winit::event_loop::EventLoop;
//! use winit::platform::ohos::EventLoopExtOpenHarmony;
//!
//! # struct App;
//! # impl ApplicationHandler for App {
//! #     fn resumed(&mut self, _: &winit::event_loop::ActiveEventLoop) {}
//! #     fn window_event(&mut self, _: &winit::event_loop::ActiveEventLoop, _: winit::window::WindowId, _: winit::event::WindowEvent) {}
//! # }
//! # fn example(app: winit::platform::ohos::OpenHarmonyApp) {
//! winit::platform::ohos::set_openharmony_app(app);
//! let event_loop = EventLoop::builder().build().unwrap();
//! event_loop.run_app_openharmony(App).unwrap();
//! // Returns immediately; OHOS drives `App` from now on.
//! # }
//! ```

use crate::application::ApplicationHandler;
use crate::error::EventLoopError;
use crate::event_loop::{EventLoop, EventLoopBuilder};

/// Re-export of the `openharmony-ability` application handle, so that most
/// applications can rely on Winit to resolve the required version of
/// `openharmony-ability` and avoid any chance of a conflict between Winit
/// and the application crate.
pub use openharmony_ability::OpenHarmonyApp;

/// Registers the [`OpenHarmonyApp`] that was passed to the `#[ability]` entry
/// point in a global slot used by the next [`EventLoopBuilder::build`] call.
///
/// This is the `eframe`-friendly entry: frameworks that build the
/// [`EventLoop`] internally cannot call
/// [`EventLoopBuilderExtOpenHarmony::with_openharmony_app`], so the app is
/// stashed globally instead. It must be called on the main thread before the
/// event loop is built.
pub fn set_openharmony_app(app: OpenHarmonyApp) {
    crate::platform_impl::ohos::set_openharmony_app(app);
}

/// Additional methods on [`EventLoopBuilder`] that are specific to OHOS.
pub trait EventLoopBuilderExtOpenHarmony {
    /// Associates the [`OpenHarmonyApp`] that was passed to the `#[ability]`
    /// entry point with the event loop being built.
    ///
    /// This or [`set_openharmony_app`] must be called before
    /// [`EventLoopBuilder::build`] on OHOS.
    fn with_openharmony_app(&mut self, app: OpenHarmonyApp) -> &mut Self;
}

impl<T> EventLoopBuilderExtOpenHarmony for EventLoopBuilder<T> {
    fn with_openharmony_app(&mut self, app: OpenHarmonyApp) -> &mut Self {
        self.platform_specific.openharmony_app = Some(app);
        self
    }
}

/// Additional methods on [`EventLoop`] that are specific to OHOS.
///
/// OHOS runs the event loop through the ability framework's own callbacks on
/// the main thread, so the platform handler must be owned by the loop and
/// `run`-style APIs return immediately after registering.
pub trait EventLoopExtOpenHarmony<T: 'static> {
    /// Registers `app` with the ability event loop and returns immediately.
    ///
    /// Unlike [`EventLoop::run_app`], this takes ownership of the
    /// application handler, because the OHOS ability framework drives it from
    /// its own main-thread callbacks for the rest of the process lifetime —
    /// nothing can be borrowed from the caller's stack.
    ///
    /// [`EventLoop::run_app`]: crate::event_loop::EventLoop::run_app
    fn run_app_openharmony<A>(self, app: A) -> Result<(), EventLoopError>
    where
        A: ApplicationHandler<T> + 'static;
}

impl<T: 'static> EventLoopExtOpenHarmony<T> for EventLoop<T> {
    fn run_app_openharmony<A>(self, app: A) -> Result<(), EventLoopError>
    where
        A: ApplicationHandler<T> + 'static,
    {
        self.event_loop.run_app_boxed(Box::new(app))
    }
}
