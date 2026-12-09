/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! GPU rendering: one OpenGL context, current on the thread that owns the
//! renderers, with no surface of its own. Each document renders into its
//! own framebuffer object (see `DocRenderer`), whose changed parts are read
//! back into the frame the window shows.
//!
//! Linux: EGL, surfaceless (Mesa, NVIDIA). macOS: CGL, surfaceless.
//! Windows: WGL, which needs a window: a hidden one the caller makes.

use std::ffi::CString;
use std::rc::Rc;

use raw_window_handle::{RawDisplayHandle, RawWindowHandle};

/// Where to make the context: the windowing system's display, and on
/// Windows a (hidden) window for WGL.
#[derive(Clone, Copy)]
pub struct GpuTarget {
    pub display: RawDisplayHandle,
    pub window: Option<RawWindowHandle>,
}

// Plain handles, used on the renderer thread only to make the context;
// the window outlives the client's renderers.
unsafe impl Send for GpuTarget {}

pub struct Gpu {
    pub gl: Rc<dyn gleam::gl::Gl>,
    /// GL_RENDERER and GL_VERSION.
    pub renderer: String,
    pub version: String,
    /// Display, context (and surface): dropped last.
    _keep: Box<dyn std::any::Any>,
}

impl Gpu {
    /// An OpenGL 3.2 core context, current on the calling thread.
    pub fn new(target: GpuTarget) -> Result<Gpu, String> {
        let (gl, keep) = platform::context(target)?;
        let renderer = gl.get_string(gleam::gl::RENDERER);
        let version = gl.get_string(gleam::gl::VERSION);
        Ok(Gpu { gl, renderer, version, _keep: keep })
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
    use glutin::api::egl::display::Display;
    use glutin::config::{ConfigSurfaceTypes, ConfigTemplateBuilder};
    use glutin::prelude::*;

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
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use glutin::api::cgl::display::Display;
    use glutin::config::ConfigTemplateBuilder;
    use glutin::prelude::*;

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
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::num::NonZeroU32;

    use glutin::api::wgl::display::Display;
    use glutin::config::ConfigTemplateBuilder;
    use glutin::prelude::*;
    use glutin::surface::{SurfaceAttributesBuilder, WindowSurface};

    pub fn context(target: GpuTarget) -> Result<(Rc<dyn gleam::gl::Gl>, Box<dyn std::any::Any>), String> {
        let window = target.window.ok_or("WGL needs a window")?;
        let display = unsafe { Display::new(target.display, Some(window)) }.map_err(|e| format!("WGL display: {e}"))?;
        let template = ConfigTemplateBuilder::new().compatible_with_native_window(window).build();
        let config = unsafe { display.find_configs(template) }
            .map_err(|e| format!("WGL configs: {e}"))?
            .next()
            .ok_or("no WGL config")?;
        let context =
            unsafe { display.create_context(&config, &attributes(Some(window))) }.map_err(|e| format!("WGL context: {e}"))?;
        let one = NonZeroU32::new(1).unwrap();
        let surface = unsafe {
            display.create_window_surface(&config, &SurfaceAttributesBuilder::<WindowSurface>::new().build(window, one, one))
        }
        .map_err(|e| format!("WGL surface: {e}"))?;
        let context = context.make_current(&surface).map_err(|e| format!("WGL current: {e}"))?;
        let gl = load(|s| display.get_proc_address(s));
        Ok((gl, Box::new((surface, context, display))))
    }
}
