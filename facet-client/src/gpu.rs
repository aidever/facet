/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! GPU rendering: one OpenGL context, current on the thread that owns the
//! renderers. Each document renders into its own framebuffer object (see
//! `DocRenderer`). Where the context can draw to the window from that
//! thread (Linux: EGL, Windows: WGL), the documents are composed into the
//! window and presented right there (`Gpu::window`), with no copy through
//! the CPU. Otherwise (macOS, whose CGL surfaces must be resized on the
//! main thread, or when no window configuration fits) the context has no
//! surface and the changed parts are read back into the frame the window
//! shows.

use std::cell::Cell;
use std::ffi::CString;
use std::num::NonZeroU32;
use std::rc::Rc;

use raw_window_handle::{RawDisplayHandle, RawWindowHandle};

/// Where to make the context: the windowing system's display and the
/// client's window.
#[derive(Clone, Copy)]
pub struct GpuTarget {
    pub display: RawDisplayHandle,
    pub window: RawWindowHandle,
}

// Plain handles, used on the renderer thread only; the window outlives the
// client's renderers.
unsafe impl Send for GpuTarget {}

/// The window as a GL surface, current with the context.
pub(crate) trait WindowSurface {
    fn resize(&self, w: NonZeroU32, h: NonZeroU32);
    fn swap(&self) -> Result<(), String>;
}

pub struct Gpu {
    pub gl: Rc<dyn gleam::gl::Gl>,
    /// GL_RENDERER and GL_VERSION.
    pub renderer: String,
    pub version: String,
    /// Drawing to the window (default framebuffer 0), if the context can.
    window: Option<Box<dyn WindowSurface>>,
    window_size: Cell<(u32, u32)>,
    /// Display, context (and surface): dropped last.
    _keep: Box<dyn std::any::Any>,
}

impl Gpu {
    /// An OpenGL 3.2 core context, current on the calling thread: drawing to
    /// the window where it can, else without a surface.
    pub fn new(target: GpuTarget) -> Result<Gpu, String> {
        let (gl, window, keep) = match platform::window_context(target) {
            Ok((gl, w)) => (gl, Some(w), Box::new(()) as Box<dyn std::any::Any>),
            Err(why) => {
                if !why.is_empty() {
                    crate::note(&format!("GPU: no window surface ({why}); reading pictures back"));
                }
                let (gl, keep) = platform::context(target)?;
                (gl, None, keep)
            }
        };
        let renderer = gl.get_string(gleam::gl::RENDERER);
        let version = gl.get_string(gleam::gl::VERSION);
        Ok(Gpu { gl, renderer, version, window, window_size: Cell::new((0, 0)), _keep: keep })
    }

    /// Composes straight into the window (see `Session::compose`).
    pub fn presents(&self) -> bool {
        self.window.is_some()
    }

    /// Makes the window's framebuffer `w`x`h` (before drawing into it).
    pub(crate) fn size_window(&self, w: u32, h: u32) {
        if let (Some(s), Some(nw), Some(nh)) = (&self.window, NonZeroU32::new(w), NonZeroU32::new(h)) {
            if self.window_size.get() != (w, h) {
                s.resize(nw, nh);
                self.window_size.set((w, h));
            }
        }
    }

    pub(crate) fn swap(&self) -> Result<(), String> {
        match &self.window {
            Some(s) => s.swap(),
            None => Ok(()),
        }
    }

    /// A driver that renders on the CPU: slower than SWGL, which is made
    /// for exactly that.
    pub fn is_software(&self) -> bool {
        let r = self.renderer.to_ascii_lowercase();
        ["llvmpipe", "softpipe", "swrast", "software", "swiftshader", "basic render"].iter().any(|s| r.contains(s))
    }
}

fn load(get: impl Fn(&std::ffi::CStr) -> *const std::ffi::c_void) -> Rc<dyn gleam::gl::Gl> {
    unsafe {
        gleam::gl::GlFns::load_with(|s| match CString::new(s) {
            Ok(c) => get(&c),
            Err(_) => std::ptr::null(),
        })
    }
}

fn attributes(window: Option<RawWindowHandle>) -> glutin::context::ContextAttributes {
    use glutin::context::{ContextApi, ContextAttributesBuilder, GlProfile, Version};
    ContextAttributesBuilder::new()
        .with_profile(GlProfile::Core)
        .with_context_api(ContextApi::OpenGl(Some(Version::new(3, 2))))
        .build(window)
}

#[cfg(all(unix, not(target_os = "macos")))]
mod platform {
    use super::*;
    use std::num::NonZeroU32;

    use glutin::api::egl::context::PossiblyCurrentContext;
    use glutin::api::egl::display::Display;
    use glutin::api::egl::surface::Surface;
    use glutin::config::{ConfigSurfaceTypes, ConfigTemplateBuilder};
    use glutin::prelude::*;
    use glutin::surface::{SurfaceAttributesBuilder, SwapInterval, WindowSurface};

    pub fn context(target: GpuTarget) -> Result<(Rc<dyn gleam::gl::Gl>, Box<dyn std::any::Any>), String> {
        let display = unsafe { Display::new(target.display) }.map_err(|e| format!("EGL display: {e}"))?;
        let template = ConfigTemplateBuilder::new().with_surface_type(ConfigSurfaceTypes::empty()).build();
        let config = unsafe { display.find_configs(template) }
            .map_err(|e| format!("EGL configs: {e}"))?
            .next()
            .ok_or("no EGL config")?;
        let context = unsafe { display.create_context(&config, &attributes(None)) }.map_err(|e| format!("EGL context: {e}"))?;
        let context = context.make_current_surfaceless().map_err(|e| format!("EGL surfaceless: {e}"))?;
        let gl = load(|s| display.get_proc_address(s));
        Ok((gl, Box::new((context, display))))
    }

    struct Window {
        surface: Surface<WindowSurface>,
        context: PossiblyCurrentContext,
        _display: Display,
    }

    impl super::WindowSurface for Window {
        fn resize(&self, w: NonZeroU32, h: NonZeroU32) {
            self.surface.resize(&self.context, w, h);
        }
        fn swap(&self) -> Result<(), String> {
            self.surface.swap_buffers(&self.context).map_err(|e| e.to_string())
        }
    }

    pub fn window_context(target: GpuTarget) -> Result<(Rc<dyn gleam::gl::Gl>, Box<dyn super::WindowSurface>), String> {
        let display = unsafe { Display::new(target.display) }.map_err(|e| format!("EGL display: {e}"))?;
        let template = ConfigTemplateBuilder::new()
            .with_surface_type(ConfigSurfaceTypes::WINDOW)
            .compatible_with_native_window(target.window)
            .build();
        let config = unsafe { display.find_configs(template) }
            .map_err(|e| format!("EGL configs: {e}"))?
            .min_by_key(|c| (c.alpha_size(), c.num_samples()))
            .ok_or("no EGL config for the window")?;
        let context = unsafe { display.create_context(&config, &attributes(Some(target.window))) }
            .map_err(|e| format!("EGL context: {e}"))?;
        let one = NonZeroU32::new(1).unwrap();
        let surface = unsafe {
            display.create_window_surface(&config, &SurfaceAttributesBuilder::<WindowSurface>::new().build(target.window, one, one))
        }
        .map_err(|e| format!("EGL window surface: {e}"))?;
        let context = context.make_current(&surface).map_err(|e| format!("EGL current: {e}"))?;
        // Each picture goes out as soon as it is drawn.
        let _ = surface.set_swap_interval(&context, SwapInterval::DontWait);
        let gl = load(|s| display.get_proc_address(s));
        Ok((gl, Box::new(Window { surface, context, _display: display })))
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::num::NonZeroU32;

    use glutin::api::cgl::context::PossiblyCurrentContext;
    use glutin::api::cgl::display::Display;
    use glutin::api::cgl::surface::Surface;
    use glutin::config::ConfigTemplateBuilder;
    use glutin::prelude::*;
    use glutin::surface::{SurfaceAttributesBuilder, SwapInterval, WindowSurface};

    struct Window {
        surface: Surface<WindowSurface>,
        context: PossiblyCurrentContext,
        _display: Display,
    }

    impl super::WindowSurface for Window {
        fn resize(&self, w: NonZeroU32, h: NonZeroU32) {
            // glutin 0.32 dispatches `-[NSOpenGLContext update]` onto the main
            // queue via `dispatch2::run_on_main`, so resizing from the engine
            // thread is safe.
            self.surface.resize(&self.context, w, h);
        }
        fn swap(&self) -> Result<(), String> {
            self.surface.swap_buffers(&self.context).map_err(|e| e.to_string())
        }
    }

    pub fn context(target: GpuTarget) -> Result<(Rc<dyn gleam::gl::Gl>, Box<dyn std::any::Any>), String> {
        let display = unsafe { Display::new(target.display) }.map_err(|e| format!("CGL display: {e}"))?;
        let config = unsafe { display.find_configs(ConfigTemplateBuilder::new().build()) }
            .map_err(|e| format!("CGL configs: {e}"))?
            .next()
            .ok_or("no CGL config")?;
        let context = unsafe { display.create_context(&config, &attributes(None)) }.map_err(|e| format!("CGL context: {e}"))?;
        let context = context.make_current_surfaceless().map_err(|e| format!("CGL surfaceless: {e}"))?;
        let gl = load(|s| display.get_proc_address(s));
        Ok((gl, Box::new((context, display))))
    }

    /// Zero-copy CGL window presentation on macOS (eliminates per-frame
    /// `glReadPixels` stalls). Set `FACET_MACOS_READBACK=1` to force readback.
    pub fn window_context(target: GpuTarget) -> Result<(Rc<dyn gleam::gl::Gl>, Box<dyn super::WindowSurface>), String> {
        if std::env::var_os("FACET_MACOS_READBACK").is_some() {
            return Err("disabled via FACET_MACOS_READBACK".into());
        }
        let window = target.window;
        let display = unsafe { Display::new(target.display) }.map_err(|e| format!("CGL display: {e}"))?;
        let template = ConfigTemplateBuilder::new().compatible_with_native_window(window).build();
        let config = unsafe { display.find_configs(template) }
            .map_err(|e| format!("CGL configs: {e}"))?
            .min_by_key(|c| (c.alpha_size(), c.num_samples()))
            .ok_or("no CGL config for the window")?;
        let context = unsafe { display.create_context(&config, &attributes(Some(window))) }
            .map_err(|e| format!("CGL context: {e}"))?;
        let one = NonZeroU32::new(1).unwrap();
        let surface = unsafe {
            display.create_window_surface(&config, &SurfaceAttributesBuilder::<WindowSurface>::new().build(window, one, one))
        }
        .map_err(|e| format!("CGL window surface: {e}"))?;
        let context = context.make_current(&surface).map_err(|e| format!("CGL current: {e}"))?;
        let _ = surface.set_swap_interval(&context, SwapInterval::DontWait);
        let gl = load(|s| display.get_proc_address(s));
        Ok((gl, Box::new(Window { surface, context, _display: display })))
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::num::NonZeroU32;

    use glutin::api::wgl::context::PossiblyCurrentContext;
    use glutin::api::wgl::display::Display;
    use glutin::api::wgl::surface::Surface;
    use glutin::config::ConfigTemplateBuilder;
    use glutin::prelude::*;
    use glutin::surface::{SurfaceAttributesBuilder, SwapInterval, WindowSurface};

    struct Window {
        surface: Surface<WindowSurface>,
        context: PossiblyCurrentContext,
        _display: Display,
    }

    impl super::WindowSurface for Window {
        fn resize(&self, w: NonZeroU32, h: NonZeroU32) {
            self.surface.resize(&self.context, w, h);
        }
        fn swap(&self) -> Result<(), String> {
            self.surface.swap_buffers(&self.context).map_err(|e| e.to_string())
        }
    }

    /// WGL always draws to a window: the client's.
    pub fn window_context(target: GpuTarget) -> Result<(Rc<dyn gleam::gl::Gl>, Box<dyn super::WindowSurface>), String> {
        let window = target.window;
        let display = unsafe { Display::new(target.display, Some(window)) }.map_err(|e| format!("WGL display: {e}"))?;
        let template = ConfigTemplateBuilder::new().compatible_with_native_window(window).build();
        let config = unsafe { display.find_configs(template) }
            .map_err(|e| format!("WGL configs: {e}"))?
            .min_by_key(|c| (c.alpha_size(), c.num_samples()))
            .ok_or("no WGL config")?;
        let context =
            unsafe { display.create_context(&config, &attributes(Some(window))) }.map_err(|e| format!("WGL context: {e}"))?;
        let one = NonZeroU32::new(1).unwrap();
        let surface = unsafe {
            display.create_window_surface(&config, &SurfaceAttributesBuilder::<WindowSurface>::new().build(window, one, one))
        }
        .map_err(|e| format!("WGL surface: {e}"))?;
        let context = context.make_current(&surface).map_err(|e| format!("WGL current: {e}"))?;
        let _ = surface.set_swap_interval(&context, SwapInterval::DontWait);
        let gl = load(|s| display.get_proc_address(s));
        Ok((gl, Box::new(Window { surface, context, _display: display })))
    }

    pub fn context(_: GpuTarget) -> Result<(Rc<dyn gleam::gl::Gl>, Box<dyn std::any::Any>), String> {
        Err("WGL needs the window".into())
    }
}
