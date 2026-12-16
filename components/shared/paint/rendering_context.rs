/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![deny(unsafe_code)]

use std::cell::{Cell, RefCell, RefMut};
use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::Arc;

use dpi::PhysicalSize;
use embedder_traits::RefreshDriver;
use euclid::default::{Rect, Size2D as UntypedSize2D};
use euclid::{Point2D, Size2D};
use gleam::gl::{self, Gl};
use glow::{HasContext, NativeFramebuffer};
use image::RgbaImage;
use log::{debug, trace, warn};
use raw_window_handle::{DisplayHandle, WindowHandle};
pub use surfman::Error;
use surfman::chains::{PreserveBuffer, SwapChain};
use surfman::{
    Adapter, Connection, Context, ContextAttributeFlags, ContextAttributes, Device, GLApi,
    GLVersion, NativeWidget, Surface, SurfaceAccess, SurfaceInfo, SurfaceTexture, SurfaceType,
};
use webrender_api::units::{DeviceIntRect, DevicePixel};

/// The `RenderingContext` trait defines a set of methods for managing
/// an OpenGL or GLES rendering context.
/// Implementors of this trait are responsible for handling the creation,
/// management, and destruction of the rendering context and its associated
/// resources.
pub trait RenderingContext {
    /// Prepare this [`RenderingContext`] to be rendered upon by Servo. For instance,
    /// by binding a framebuffer to the current OpenGL context.
    fn prepare_for_rendering(&self) {}
    /// Read the contents of this [`Renderingcontext`] into an in-memory image. If the
    /// image cannot be read (for instance, if no rendering has taken place yet), then
    /// `None` is returned.
    ///
    /// In a double-buffered [`RenderingContext`] this is expected to read from the back
    /// buffer. That means that once Servo renders to the context, this should return those
    /// results, even before [`RenderingContext::present`] is called.
    fn read_to_image(&self, source_rectangle: DeviceIntRect) -> Option<RgbaImage>;
    /// Get the current size of this [`RenderingContext`].
    fn size(&self) -> PhysicalSize<u32>;
    /// Get the current size of this [`RenderingContext`] as [`Size2D`].
    fn size2d(&self) -> Size2D<u32, DevicePixel> {
        let size = self.size();
        Size2D::new(size.width, size.height)
    }
    /// Resizes the rendering surface to the given size.
    fn resize(&self, size: PhysicalSize<u32>);
    /// Presents the rendered frame to the screen. In a double-buffered context, this would
    /// swap buffers.
    fn present(&self);
    /// Makes the context the current OpenGL context for this thread.
    /// After calling this function, it is valid to use OpenGL rendering
    /// commands.
    fn make_current(&self) -> Result<(), Error>;
    /// Returns the `gleam` version of the OpenGL or GLES API.
    fn gleam_gl_api(&self) -> Rc<dyn gleam::gl::Gl>;
    /// Returns the OpenGL or GLES API.
    fn glow_gl_api(&self) -> Arc<glow::Context>;
    /// Creates a texture from a given surface and returns the surface texture,
    /// the OpenGL texture object, and the size of the surface. Default to `None`.
    fn create_texture(
        &self,
        _surface: Surface,
    ) -> Option<(SurfaceTexture, u32, UntypedSize2D<i32>)> {
        None
    }
    /// Destroys the texture and returns the surface. Default to `None`.
    fn destroy_texture(&self, _surface_texture: SurfaceTexture) -> Option<Surface> {
        None
    }
    /// The connection to the display server for WebGL. Default to `None`.
    fn connection(&self) -> Option<Connection> {
        None
    }
    /// Return the [`RefreshDriver`] for this [`RenderingContext`]. If `None` is returned,
    /// then the default timer-based [`RefreshDriver`] will be used.
    fn refresh_driver(&self) -> Option<Rc<dyn RefreshDriver>> {
        None
    }
    /// The associated adapter to use for WebGL. Default to `None`.
    fn adapter(&self) -> Option<Adapter> {
        None
    }
}

/// A rendering context that uses the Surfman library to create and manage
/// the OpenGL context and surface. This struct provides the default implementation
/// of the `RenderingContext` trait, handling the creation, management, and destruction
/// of the rendering context and its associated resources.
///
/// The `SurfmanRenderingContext` struct encapsulates the necessary data and methods
/// to interact with the Surfman library, including creating surfaces, binding surfaces,
/// resizing surfaces, presenting rendered frames, and managing the OpenGL context state.
struct SurfmanRenderingContext {
    gleam_gl: Rc<dyn Gl>,
    glow_gl: Arc<glow::Context>,
    device: RefCell<Device>,
    context: RefCell<Context>,
    refresh_driver: Option<Rc<dyn RefreshDriver>>,
}

impl Drop for SurfmanRenderingContext {
    fn drop(&mut self) {
        let device = &mut self.device.borrow_mut();
        let context = &mut self.context.borrow_mut();
        let _ = device.destroy_context(context);
    }
}

fn destroy_surface_or_forget(
    device: &Device,
    context: &mut Context,
    mut surface: Surface,
) -> Result<(), Error> {
    match device.destroy_surface(context, &mut surface) {
        Ok(()) => Ok(()),
        Err(error) => {
            warn!(
                "Failed to destroy surface: {error:?}; leaking it to avoid panicking during drop"
            );
            std::mem::forget(surface);
            Err(error)
        },
    }
}

impl SurfmanRenderingContext {
    fn new(
        connection: &Connection,
        adapter: &Adapter,
        refresh_driver: Option<Rc<dyn RefreshDriver>>,
    ) -> Result<Self, Error> {
        let device = connection.create_device(adapter)?;

        let flags = ContextAttributeFlags::ALPHA
            | ContextAttributeFlags::DEPTH
            | ContextAttributeFlags::STENCIL;
        let gl_api = connection.gl_api();
        let version = match &gl_api {
            GLApi::GLES => surfman::GLVersion { major: 3, minor: 0 },
            GLApi::GL => surfman::GLVersion { major: 3, minor: 2 },
        };
        let context_descriptor =
            device.create_context_descriptor(&ContextAttributes { flags, version })?;

        let mut context = device
            .create_context(&context_descriptor, None)
            .inspect_err(|_| {
                print_diagnostics_information_on_context_creation_failure(&device, gl_api, version)
            })?;

        // `glow::Context::from_loader_function` immediately queries `GL_VERSION`, so the
        // context must be current.
        if let Err(error) = device.make_context_current(&context) {
            let _ = device.destroy_context(&mut context);
            return Err(error);
        }

        #[expect(unsafe_code)]
        let gleam_gl = {
            match gl_api {
                GLApi::GL => unsafe {
                    gl::GlFns::load_with(|func_name| device.get_proc_address(&context, func_name))
                },
                GLApi::GLES => unsafe {
                    gl::GlesFns::load_with(|func_name| device.get_proc_address(&context, func_name))
                },
            }
        };

        #[expect(unsafe_code)]
        let glow_gl = unsafe {
            glow::Context::from_loader_function(|function_name| {
                device.get_proc_address(&context, function_name)
            })
        };

        Ok(SurfmanRenderingContext {
            gleam_gl,
            glow_gl: Arc::new(glow_gl),
            device: RefCell::new(device),
            context: RefCell::new(context),
            refresh_driver,
        })
    }

    fn create_surface(&self, surface_type: SurfaceType<NativeWidget>) -> Result<Surface, Error> {
        let device = &mut self.device.borrow_mut();
        let context = &self.context.borrow();
        device.create_surface(context, SurfaceAccess::GPUOnly, surface_type)
    }

    fn bind_surface(&self, surface: Surface) -> Result<(), Error> {
        let device = &self.device.borrow();
        let context = &mut self.context.borrow_mut();
        device
            .bind_surface_to_context(context, surface)
            .map_err(|(err, surface)| {
                let _ = destroy_surface_or_forget(device, context, surface);
                err
            })?;
        Ok(())
    }

    fn create_attached_swap_chain(&self) -> Result<SwapChain<Device>, Error> {
        let device = &mut self.device.borrow_mut();
        let context = &mut self.context.borrow_mut();
        SwapChain::create_attached(device, context, SurfaceAccess::GPUOnly)
    }

    fn resize_bound_surface(&self, size: PhysicalSize<u32>) -> Result<(), Error> {
        if size.width == 0 || size.height == 0 {
            log::error!("Unable to resize to size under 1x1 ({size:?} provided)");
            return Err(Error::Failed);
        }

        let width = i32::try_from(size.width).map_err(|_| Error::Failed)?;
        let height = i32::try_from(size.height).map_err(|_| Error::Failed)?;
        let size = Size2D::new(width, height);
        self.device
            .borrow()
            .resize_bound_surface(&mut self.context.borrow_mut(), size)
    }

    fn present_bound_surface(&self) -> Result<(), Error> {
        self.device
            .borrow()
            .present_bound_surface(&mut self.context.borrow_mut())
    }

    fn framebuffer(&self) -> Option<NativeFramebuffer> {
        let device = &self.device.borrow();
        let context = &self.context.borrow();
        device
            .context_surface_info(context)
            .unwrap_or(None)
            .and_then(|info| info.framebuffer_object)
    }

    fn has_bound_surface(&self) -> bool {
        let device = &self.device.borrow();
        let context = &self.context.borrow();
        matches!(device.context_surface_info(context), Ok(Some(_)))
    }

    fn prepare_for_rendering(&self) {
        let framebuffer_id = self
            .framebuffer()
            .map_or(0, |framebuffer| framebuffer.0.into());
        self.gleam_gl
            .bind_framebuffer(gleam::gl::FRAMEBUFFER, framebuffer_id);
    }

    fn read_to_image(&self, source_rectangle: DeviceIntRect) -> Option<RgbaImage> {
        let framebuffer_id = self
            .framebuffer()
            .map_or(0, |framebuffer| framebuffer.0.into());
        Framebuffer::read_framebuffer_to_image(&self.gleam_gl, framebuffer_id, source_rectangle)
    }

    fn make_current(&self) -> Result<(), Error> {
        let device = &self.device.borrow();
        let context = &mut self.context.borrow();
        device.make_context_current(context)
    }

    fn create_texture(
        &self,
        surface: Surface,
    ) -> Option<(SurfaceTexture, u32, UntypedSize2D<i32>)> {
        let device = &self.device.borrow();
        let context = &mut self.context.borrow_mut();
        let SurfaceInfo {
            id: front_buffer_id,
            size,
            ..
        } = device.surface_info(&surface);
        debug!("... getting texture for surface {:?}", front_buffer_id);
        let surface_texture = match device.create_surface_texture(context, surface) {
            Ok(surface_texture) => surface_texture,
            Err((error, surface)) => {
                warn!("Failed to create surface texture: {error:?}");
                let _ = destroy_surface_or_forget(device, context, surface);
                return None;
            },
        };
        let gl_texture = device
            .surface_texture_object(&surface_texture)
            .map(|tex| tex.0.get())
            .unwrap_or(0);
        Some((surface_texture, gl_texture, size))
    }

    fn destroy_texture(&self, surface_texture: SurfaceTexture) -> Option<Surface> {
        let device = &self.device.borrow();
        let context = &mut self.context.borrow_mut();
        match device.destroy_surface_texture(context, surface_texture) {
            Ok(surface) => Some(surface),
            Err((error, surface_texture)) => {
                warn!("Failed to destroy surface texture: {error:?}");
                // This context created the texture, so a mismatch indicates a
                // broken invariant. Leak it rather than panicking in Surface::drop.
                std::mem::forget(surface_texture);
                None
            },
        }
    }

    fn connection(&self) -> Option<Connection> {
        Some(self.device.borrow().connection())
    }

    fn refresh_driver(&self) -> Option<Rc<dyn RefreshDriver>> {
        self.refresh_driver.clone()
    }

    fn adapter(&self) -> Option<Adapter> {
        Some(self.device.borrow().adapter())
    }
}

/// A software rendering context that uses a software OpenGL implementation to render
/// Servo. This will generally have bad performance, but can be used in situations where
/// it is more convenient to have consistent, but slower display output.
///
/// The results of the render can be accessed via [`RenderingContext::read_to_image`].
pub struct SoftwareRenderingContext {
    size: Cell<PhysicalSize<u32>>,
    surfman_rendering_info: SurfmanRenderingContext,
    swap_chain: SwapChain<Device>,
}

impl SoftwareRenderingContext {
    pub fn new(size: PhysicalSize<u32>) -> Result<Self, Error> {
        Self::new_with_optional_refresh_driver(size, None)
    }

    pub fn new_with_refresh_driver(
        size: PhysicalSize<u32>,
        refresh_driver: Rc<dyn RefreshDriver>,
    ) -> Result<Self, Error> {
        Self::new_with_optional_refresh_driver(size, Some(refresh_driver))
    }

    fn surface_size(size: PhysicalSize<u32>) -> Result<UntypedSize2D<i32>, Error> {
        let width = i32::try_from(size.width).map_err(|_| Error::Failed)?;
        let height = i32::try_from(size.height).map_err(|_| Error::Failed)?;
        if width == 0 || height == 0 {
            return Err(Error::Failed);
        }
        Ok(UntypedSize2D::new(width, height))
    }

    fn new_with_optional_refresh_driver(
        size: PhysicalSize<u32>,
        refresh_driver: Option<Rc<dyn RefreshDriver>>,
    ) -> Result<Self, Error> {
        let surfman_size = Self::surface_size(size)?;
        let connection = Connection::new()?;
        let adapter = connection.create_software_adapter()?;
        let surfman_rendering_info =
            SurfmanRenderingContext::new(&connection, &adapter, refresh_driver)?;

        let surface =
            surfman_rendering_info.create_surface(SurfaceType::Generic { size: surfman_size })?;
        surfman_rendering_info.bind_surface(surface)?;
        surfman_rendering_info.make_current()?;

        let swap_chain = surfman_rendering_info.create_attached_swap_chain()?;
        Ok(SoftwareRenderingContext {
            size: Cell::new(size),
            surfman_rendering_info,
            swap_chain,
        })
    }
}

impl Drop for SoftwareRenderingContext {
    fn drop(&mut self) {
        let device = &mut self.surfman_rendering_info.device.borrow_mut();
        let context = &mut self.surfman_rendering_info.context.borrow_mut();
        if let Err(error) = self.swap_chain.destroy(device, context) {
            warn!("Error destroying software swap chain: {error:?}");
        }
    }
}

impl RenderingContext for SoftwareRenderingContext {
    fn prepare_for_rendering(&self) {
        self.surfman_rendering_info.prepare_for_rendering();
    }

    fn read_to_image(&self, source_rectangle: DeviceIntRect) -> Option<RgbaImage> {
        self.surfman_rendering_info.read_to_image(source_rectangle)
    }

    fn size(&self) -> PhysicalSize<u32> {
        self.size.get()
    }

    fn resize(&self, size: PhysicalSize<u32>) {
        if self.size.get() == size {
            return;
        }
        let Ok(surface_size) = Self::surface_size(size) else {
            warn!("Invalid software surface size: {size:?}");
            return;
        };

        let device = &mut self.surfman_rendering_info.device.borrow_mut();
        let context = &mut self.surfman_rendering_info.context.borrow_mut();
        let result = self.swap_chain.resize(device, context, surface_size);
        // The swap chain may have attached the new back buffer before failing
        // to destroy an old surface, in which case its size is authoritative.
        if self.swap_chain.size() == surface_size {
            self.size.set(size);
        }
        if let Err(error) = result {
            warn!("Error resizing software surface: {error:?}");
        }
    }

    #[servo_tracing::instrument(skip_all, name = "SoftwareRenderingContext::present")]
    fn present(&self) {
        let device = &mut self.surfman_rendering_info.device.borrow_mut();
        let context = &mut self.surfman_rendering_info.context.borrow_mut();
        if let Err(error) = self
            .swap_chain
            .swap_buffers(device, context, PreserveBuffer::No)
        {
            warn!("Error presenting software surface: {error:?}");
        }
    }

    fn make_current(&self) -> Result<(), Error> {
        self.surfman_rendering_info.make_current()
    }

    fn gleam_gl_api(&self) -> Rc<dyn gleam::gl::Gl> {
        self.surfman_rendering_info.gleam_gl.clone()
    }

    fn glow_gl_api(&self) -> Arc<glow::Context> {
        self.surfman_rendering_info.glow_gl.clone()
    }

    fn create_texture(
        &self,
        surface: Surface,
    ) -> Option<(SurfaceTexture, u32, UntypedSize2D<i32>)> {
        self.surfman_rendering_info.create_texture(surface)
    }

    fn destroy_texture(&self, surface_texture: SurfaceTexture) -> Option<Surface> {
        self.surfman_rendering_info.destroy_texture(surface_texture)
    }

    fn connection(&self) -> Option<Connection> {
        self.surfman_rendering_info.connection()
    }

    fn refresh_driver(&self) -> Option<Rc<dyn RefreshDriver>> {
        self.surfman_rendering_info.refresh_driver()
    }

    fn adapter(&self) -> Option<Adapter> {
        self.surfman_rendering_info.adapter()
    }
}

/// A [`RenderingContext`] that uses the `surfman` library to render to a
/// `raw-window-handle` identified window. `surfman` will attempt to create an
/// OpenGL context and surface for this window. This is a simple implementation
/// of the [`RenderingContext`] trait, but by default it paints to the entire
/// window surface.
///
/// If you would like to paint to only a portion of the window, consider using
/// [`OffscreenRenderingContext`] by calling [`WindowRenderingContext::offscreen_context`].
pub struct WindowRenderingContext {
    /// The inner size of the window in physical pixels which excludes OS decorations.
    size: Cell<PhysicalSize<u32>>,
    surfman_context: SurfmanRenderingContext,
}

impl WindowRenderingContext {
    /// Creates a new rendering context for the given display and window.
    ///
    /// The native objects referenced by `display_handle` and `window_handle`
    /// are borrowed by Surfman and must remain valid for the entire lifetime
    /// of the returned context: the display until the context is dropped, and
    /// the window until the context is dropped or [`Self::set_window`]
    /// successfully replaces it. Passing handles to already-destroyed native
    /// objects results in undefined behavior on later rendering operations.
    pub fn new(
        display_handle: DisplayHandle,
        window_handle: WindowHandle,
        size: PhysicalSize<u32>,
    ) -> Result<Self, Error> {
        Self::new_with_optional_refresh_driver(display_handle, window_handle, size, None)
    }

    /// Like [`Self::new`], but starts frames from `refresh_driver`.
    ///
    /// The native handle lifetime requirements are identical to [`Self::new`].
    pub fn new_with_refresh_driver(
        display_handle: DisplayHandle,
        window_handle: WindowHandle,
        size: PhysicalSize<u32>,
        refresh_driver: Rc<dyn RefreshDriver>,
    ) -> Result<Self, Error> {
        Self::new_with_optional_refresh_driver(
            display_handle,
            window_handle,
            size,
            Some(refresh_driver),
        )
    }

    fn window_size(size: PhysicalSize<u32>) -> Result<UntypedSize2D<i32>, Error> {
        if size.width == 0 || size.height == 0 {
            log::error!("Unable to use WindowRenderingContext size under 1x1 ({size:?} provided)");
            return Err(Error::Failed);
        }
        let width = i32::try_from(size.width).map_err(|_| Error::Failed)?;
        let height = i32::try_from(size.height).map_err(|_| Error::Failed)?;
        Ok(UntypedSize2D::new(width, height))
    }

    fn new_with_optional_refresh_driver(
        display_handle: DisplayHandle,
        window_handle: WindowHandle,
        size: PhysicalSize<u32>,
        refresh_driver: Option<Rc<dyn RefreshDriver>>,
    ) -> Result<Self, Error> {
        let surface_size = Self::window_size(size)?;

        let connection = Connection::from_display_handle(display_handle)?;
        let adapter = connection.create_adapter()?;
        let surfman_context = SurfmanRenderingContext::new(&connection, &adapter, refresh_driver)?;

        let native_widget =
            connection.create_native_widget_from_window_handle(window_handle, surface_size)?;

        let surface = surfman_context.create_surface(SurfaceType::Widget { native_widget })?;
        surfman_context.bind_surface(surface)?;
        surfman_context.make_current()?;

        Ok(Self {
            size: Cell::new(size),
            surfman_context,
        })
    }

    pub fn offscreen_context(
        self: &Rc<Self>,
        size: PhysicalSize<u32>,
    ) -> OffscreenRenderingContext {
        OffscreenRenderingContext::new(self.clone(), size)
    }

    /// Stop rendering to the window that was used to create this `WindowRenderingContext`
    /// or last set with [`Self::set_window`].
    ///
    /// Returns an error if no native window surface is currently attached or
    /// if unbinding or destroying the surface fails. Once unbinding succeeds,
    /// or if the backend detaches the surface before returning an error, the
    /// reported size is reset to `0x0`, even if destroying the detached surface
    /// subsequently fails.
    ///
    /// TODO: This should be removed once `WebView`s can replace their `RenderingContext`s.
    pub fn take_window(&self) -> Result<(), Error> {
        let device = self.surfman_context.device.borrow_mut();
        let mut context = self.surfman_context.context.borrow_mut();
        let surface = match device.unbind_surface_from_context(&mut context) {
            Ok(Some(surface)) => surface,
            Ok(None) => return Err(Error::Failed),
            Err(error) => {
                if matches!(device.context_surface_info(&context), Ok(None)) {
                    self.size.set(PhysicalSize::new(0, 0));
                }
                return Err(error);
            },
        };
        self.size.set(PhysicalSize::new(0, 0));
        destroy_surface_or_forget(&device, &mut context, surface)
    }

    /// Replace the window that this [`WindowRenderingContext`] renders to and give it a new
    /// size. On failure, the previous window and size are restored when surfman can roll back;
    /// if the new surface cannot be unbound, it stays attached and the reported size is updated
    /// to match it even though an error is returned.
    ///
    /// On success, a failure to destroy the previous surface is logged and the
    /// new surface and reported size remain installed; the method still returns
    /// `Ok(())` because the replacement itself succeeded.
    ///
    /// The new `window_handle` must remain valid until the context is dropped or
    /// another successful call to [`Self::set_window`] replaces it.
    ///
    /// TODO: This should be removed once `WebView`s can replace their `RenderingContext`s.
    pub fn set_window(
        &self,
        window_handle: WindowHandle,
        size: PhysicalSize<u32>,
    ) -> Result<(), Error> {
        let surface_size = Self::window_size(size)?;
        let device = self.surfman_context.device.borrow_mut();
        let mut context = self.surfman_context.context.borrow_mut();

        let native_widget = device
            .connection()
            .create_native_widget_from_window_handle(window_handle, surface_size)?;

        let surface_access = SurfaceAccess::GPUOnly;
        let surface_type = SurfaceType::Widget { native_widget };
        let new_surface = device.create_surface(&context, surface_access, surface_type)?;
        self.replace_bound_surface(&device, &mut context, new_surface, size)
    }

    fn replace_bound_surface(
        &self,
        device: &Device,
        context: &mut Context,
        new_surface: Surface,
        size: PhysicalSize<u32>,
    ) -> Result<(), Error> {
        let mut old_surface = match device.unbind_surface_from_context(context) {
            Ok(old_surface) => old_surface,
            Err(error) => {
                let _ = destroy_surface_or_forget(device, context, new_surface);
                if matches!(device.context_surface_info(context), Ok(None)) {
                    self.size.set(PhysicalSize::new(0, 0));
                }
                return Err(error);
            },
        };

        if let Err((error, new_surface)) = device.bind_surface_to_context(context, new_surface) {
            let _ = destroy_surface_or_forget(device, context, new_surface);
            if let Some(old_surface) = old_surface.take() {
                if let Err((_, returned_surface)) =
                    device.bind_surface_to_context(context, old_surface)
                {
                    let _ = destroy_surface_or_forget(device, context, returned_surface);
                } else if let Err(error) = device.make_context_current(context) {
                    warn!("Failed to make restored window context current: {error:?}");
                }
            }
            if matches!(device.context_surface_info(context), Ok(None)) {
                self.size.set(PhysicalSize::new(0, 0));
            }
            return Err(error);
        }

        if let Err(error) = device.make_context_current(context) {
            let new_surface_unbound = match device.unbind_surface_from_context(context) {
                Ok(Some(new_surface)) => {
                    let _ = destroy_surface_or_forget(device, context, new_surface);
                    true
                },
                Ok(None) => true,
                Err(unbind_error) => {
                    // Some backends detach the surface before failing; only
                    // attempt to restore the previous surface when the context
                    // is known to be free of an attachment.
                    warn!("Failed to unbind new window surface during rollback: {unbind_error:?}");
                    matches!(device.context_surface_info(context), Ok(None))
                },
            };
            if new_surface_unbound {
                if let Some(old_surface) = old_surface.take() {
                    if let Err((bind_error, returned_surface)) =
                        device.bind_surface_to_context(context, old_surface)
                    {
                        warn!("Failed to restore previous window surface: {bind_error:?}");
                        let _ = destroy_surface_or_forget(device, context, returned_surface);
                    } else if let Err(error) = device.make_context_current(context) {
                        warn!("Failed to make restored window context current: {error:?}");
                    }
                }
            } else {
                if let Some(old_surface) = old_surface.take() {
                    let _ = destroy_surface_or_forget(device, context, old_surface);
                }
                if matches!(device.context_surface_info(context), Ok(Some(_))) {
                    // The new surface could not be unbound and remains attached
                    // to the context; keep the reported size consistent with it.
                    self.size.set(size);
                }
            }
            if matches!(device.context_surface_info(context), Ok(None)) {
                self.size.set(PhysicalSize::new(0, 0));
            }
            return Err(error);
        }

        if let Some(old_surface) = old_surface {
            if let Err(error) = destroy_surface_or_forget(device, context, old_surface) {
                warn!("Failed to destroy previous window surface: {error:?}");
            }
        }
        self.size.set(size);
        Ok(())
    }

    pub fn surfman_details(&self) -> (RefMut<'_, Device>, RefMut<'_, Context>) {
        (
            self.surfman_context.device.borrow_mut(),
            self.surfman_context.context.borrow_mut(),
        )
    }
}

impl RenderingContext for WindowRenderingContext {
    fn prepare_for_rendering(&self) {
        self.surfman_context.prepare_for_rendering();
    }

    fn read_to_image(&self, source_rectangle: DeviceIntRect) -> Option<RgbaImage> {
        self.surfman_context.read_to_image(source_rectangle)
    }

    fn size(&self) -> PhysicalSize<u32> {
        self.size.get()
    }

    fn resize(&self, size: PhysicalSize<u32>) {
        if !self.surfman_context.has_bound_surface() {
            warn!("Ignoring resize without an attached surface: {size:?}");
            return;
        }
        match self.surfman_context.resize_bound_surface(size) {
            Ok(..) => self.size.set(size),
            Err(error) => warn!("Error resizing surface: {error:?}"),
        }
    }

    #[servo_tracing::instrument(skip_all, name = "WindowRenderingContext::present")]
    fn present(&self) {
        if let Err(error) = self.surfman_context.present_bound_surface() {
            warn!("Error presenting surface: {error:?}");
        }
    }

    fn make_current(&self) -> Result<(), Error> {
        self.surfman_context.make_current()
    }

    fn gleam_gl_api(&self) -> Rc<dyn gleam::gl::Gl> {
        self.surfman_context.gleam_gl.clone()
    }

    fn glow_gl_api(&self) -> Arc<glow::Context> {
        self.surfman_context.glow_gl.clone()
    }

    fn create_texture(
        &self,
        surface: Surface,
    ) -> Option<(SurfaceTexture, u32, UntypedSize2D<i32>)> {
        self.surfman_context.create_texture(surface)
    }

    fn destroy_texture(&self, surface_texture: SurfaceTexture) -> Option<Surface> {
        self.surfman_context.destroy_texture(surface_texture)
    }

    fn connection(&self) -> Option<Connection> {
        self.surfman_context.connection()
    }

    fn refresh_driver(&self) -> Option<Rc<dyn RefreshDriver>> {
        self.surfman_context.refresh_driver()
    }

    fn adapter(&self) -> Option<Adapter> {
        self.surfman_context.adapter()
    }
}

struct Framebuffer {
    gl: Rc<dyn Gl>,
    framebuffer_id: gl::GLuint,
    renderbuffer_id: gl::GLuint,
    texture_id: gl::GLuint,
}

impl Framebuffer {
    fn bind(&self) {
        trace!("Binding FBO {}", self.framebuffer_id);
        self.gl
            .bind_framebuffer(gl::FRAMEBUFFER, self.framebuffer_id)
    }
}

impl Drop for Framebuffer {
    fn drop(&mut self) {
        self.gl.bind_framebuffer(gl::FRAMEBUFFER, 0);
        self.gl.delete_textures(&[self.texture_id]);
        self.gl.delete_renderbuffers(&[self.renderbuffer_id]);
        self.gl.delete_framebuffers(&[self.framebuffer_id]);
    }
}

impl Framebuffer {
    fn new(gl: Rc<dyn Gl>, size: PhysicalSize<u32>) -> Self {
        let framebuffer_ids = gl.gen_framebuffers(1);
        gl.bind_framebuffer(gl::FRAMEBUFFER, framebuffer_ids[0]);

        let texture_ids = gl.gen_textures(1);
        gl.bind_texture(gl::TEXTURE_2D, texture_ids[0]);
        gl.tex_image_2d(
            gl::TEXTURE_2D,
            0,
            gl::RGBA as gl::GLint,
            size.width as gl::GLsizei,
            size.height as gl::GLsizei,
            0,
            gl::RGBA,
            gl::UNSIGNED_BYTE,
            None,
        );
        gl.tex_parameter_i(
            gl::TEXTURE_2D,
            gl::TEXTURE_MAG_FILTER,
            gl::NEAREST as gl::GLint,
        );
        gl.tex_parameter_i(
            gl::TEXTURE_2D,
            gl::TEXTURE_MIN_FILTER,
            gl::NEAREST as gl::GLint,
        );

        gl.framebuffer_texture_2d(
            gl::FRAMEBUFFER,
            gl::COLOR_ATTACHMENT0,
            gl::TEXTURE_2D,
            texture_ids[0],
            0,
        );

        gl.bind_texture(gl::TEXTURE_2D, 0);

        let renderbuffer_ids = gl.gen_renderbuffers(1);
        let depth_rb = renderbuffer_ids[0];
        gl.bind_renderbuffer(gl::RENDERBUFFER, depth_rb);
        gl.renderbuffer_storage(
            gl::RENDERBUFFER,
            gl::DEPTH_COMPONENT24,
            size.width as gl::GLsizei,
            size.height as gl::GLsizei,
        );
        gl.framebuffer_renderbuffer(
            gl::FRAMEBUFFER,
            gl::DEPTH_ATTACHMENT,
            gl::RENDERBUFFER,
            depth_rb,
        );

        Self {
            gl,
            framebuffer_id: *framebuffer_ids
                .first()
                .expect("Guaranteed by GL operations"),
            renderbuffer_id: *renderbuffer_ids
                .first()
                .expect("Guaranteed by GL operations"),
            texture_id: *texture_ids.first().expect("Guaranteed by GL operations"),
        }
    }

    fn read_to_image(&self, source_rectangle: DeviceIntRect) -> Option<RgbaImage> {
        Self::read_framebuffer_to_image(&self.gl, self.framebuffer_id, source_rectangle)
    }

    fn read_framebuffer_to_image(
        gl: &Rc<dyn Gl>,
        framebuffer_id: u32,
        source_rectangle: DeviceIntRect,
    ) -> Option<RgbaImage> {
        gl.bind_framebuffer(gl::FRAMEBUFFER, framebuffer_id);

        // For some reason, OSMesa fails to render on the 3rd
        // attempt in headless mode, under some conditions.
        // I think this can only be some kind of synchronization
        // bug in OSMesa, but explicitly un-binding any vertex
        // array here seems to work around that bug.
        // See https://github.com/servo/servo/issues/18606.
        gl.bind_vertex_array(0);

        let mut pixels = gl.read_pixels(
            source_rectangle.min.x,
            source_rectangle.min.y,
            source_rectangle.width(),
            source_rectangle.height(),
            gl::RGBA,
            gl::UNSIGNED_BYTE,
        );
        let gl_error = gl.get_error();
        if gl_error != gl::NO_ERROR {
            warn!("GL error code 0x{gl_error:x} set after read_pixels");
        }

        // flip image vertically (texture is upside down)
        let source_rectangle = source_rectangle.to_usize();
        let stride = source_rectangle.width() * 4;
        let height = source_rectangle.height();
        for y in 0..height / 2 {
            let (top, bottom) = pixels.split_at_mut((height - y - 1) * stride);
            top[y * stride..(y + 1) * stride].swap_with_slice(&mut bottom[..stride]);
        }

        RgbaImage::from_raw(
            source_rectangle.width() as u32,
            source_rectangle.height() as u32,
            pixels,
        )
    }
}

pub struct OffscreenRenderingContext {
    parent_context: Rc<WindowRenderingContext>,
    size: Cell<PhysicalSize<u32>>,
    framebuffer: RefCell<Framebuffer>,
}

type RenderToParentCallback = Box<dyn Fn(&glow::Context, Rect<i32>) + Send + Sync>;

impl OffscreenRenderingContext {
    fn new(parent_context: Rc<WindowRenderingContext>, size: PhysicalSize<u32>) -> Self {
        assert!(
            size.width != 0 && size.height != 0,
            "Dimensions must be at least 1x1, got {size:?}",
        );

        let framebuffer = RefCell::new(Framebuffer::new(parent_context.gleam_gl_api(), size));
        Self {
            parent_context,
            size: Cell::new(size),
            framebuffer,
        }
    }

    pub fn parent_context(&self) -> &WindowRenderingContext {
        &self.parent_context
    }

    pub fn render_to_parent_callback(&self) -> Option<RenderToParentCallback> {
        // Don't accept a `None` context for the source framebuffer.
        let front_framebuffer_id =
            NonZeroU32::new(self.framebuffer.borrow().framebuffer_id).map(NativeFramebuffer)?;
        let parent_context_framebuffer_id = self.parent_context.surfman_context.framebuffer();
        let size = self.size.get();
        let size = Size2D::new(size.width as i32, size.height as i32);
        Some(Box::new(move |gl, target_rect| {
            Self::blit_framebuffer(
                gl,
                Rect::new(Point2D::origin(), size.to_i32()),
                front_framebuffer_id,
                target_rect,
                parent_context_framebuffer_id,
            );
        }))
    }

    #[expect(unsafe_code)]
    fn blit_framebuffer(
        gl: &glow::Context,
        source_rect: Rect<i32>,
        source_framebuffer_id: NativeFramebuffer,
        target_rect: Rect<i32>,
        target_framebuffer_id: Option<NativeFramebuffer>,
    ) {
        use glow::HasContext as _;
        unsafe {
            gl.clear_color(0.0, 0.0, 0.0, 0.0);
            gl.scissor(
                target_rect.origin.x,
                target_rect.origin.y,
                target_rect.width(),
                target_rect.height(),
            );
            gl.enable(gl::SCISSOR_TEST);
            gl.clear(gl::COLOR_BUFFER_BIT);
            gl.disable(gl::SCISSOR_TEST);

            gl.bind_framebuffer(gl::READ_FRAMEBUFFER, Some(source_framebuffer_id));
            gl.bind_framebuffer(gl::DRAW_FRAMEBUFFER, target_framebuffer_id);

            gl.blit_framebuffer(
                source_rect.origin.x,
                source_rect.origin.y,
                source_rect.origin.x + source_rect.width(),
                source_rect.origin.y + source_rect.height(),
                target_rect.origin.x,
                target_rect.origin.y,
                target_rect.origin.x + target_rect.width(),
                target_rect.origin.y + target_rect.height(),
                gl::COLOR_BUFFER_BIT,
                gl::NEAREST,
            );
            gl.bind_framebuffer(gl::FRAMEBUFFER, target_framebuffer_id);
        }
    }
}

impl RenderingContext for OffscreenRenderingContext {
    fn size(&self) -> PhysicalSize<u32> {
        self.size.get()
    }

    fn resize(&self, new_size: PhysicalSize<u32>) {
        assert!(
            new_size.width != 0 && new_size.height != 0,
            "Dimensions must be at least 1x1, got {new_size:?}",
        );

        let old_size = self.size.get();
        if old_size == new_size {
            return;
        }

        let gl = self.parent_context.gleam_gl_api();
        let new_framebuffer = Framebuffer::new(gl.clone(), new_size);

        let old_framebuffer =
            std::mem::replace(&mut *self.framebuffer.borrow_mut(), new_framebuffer);
        self.size.set(new_size);

        let blit_size = new_size.min(old_size);
        let rect = Rect::new(
            Point2D::origin(),
            Size2D::new(blit_size.width, blit_size.height),
        )
        .to_i32();

        let Some(old_framebuffer_id) =
            NonZeroU32::new(old_framebuffer.framebuffer_id).map(NativeFramebuffer)
        else {
            return;
        };
        let new_framebuffer_id =
            NonZeroU32::new(self.framebuffer.borrow().framebuffer_id).map(NativeFramebuffer);
        Self::blit_framebuffer(
            &self.glow_gl_api(),
            rect,
            old_framebuffer_id,
            rect,
            new_framebuffer_id,
        );
    }

    fn prepare_for_rendering(&self) {
        self.framebuffer.borrow().bind();
    }

    fn present(&self) {}

    fn make_current(&self) -> Result<(), surfman::Error> {
        self.parent_context.make_current()
    }

    fn gleam_gl_api(&self) -> Rc<dyn gleam::gl::Gl> {
        self.parent_context.gleam_gl_api()
    }

    fn glow_gl_api(&self) -> Arc<glow::Context> {
        self.parent_context.glow_gl_api()
    }

    fn create_texture(
        &self,
        surface: Surface,
    ) -> Option<(SurfaceTexture, u32, UntypedSize2D<i32>)> {
        self.parent_context.create_texture(surface)
    }

    fn destroy_texture(&self, surface_texture: SurfaceTexture) -> Option<Surface> {
        self.parent_context.destroy_texture(surface_texture)
    }

    fn connection(&self) -> Option<Connection> {
        self.parent_context.connection()
    }

    fn read_to_image(&self, source_rectangle: DeviceIntRect) -> Option<RgbaImage> {
        self.framebuffer.borrow().read_to_image(source_rectangle)
    }

    fn refresh_driver(&self) -> Option<Rc<dyn RefreshDriver>> {
        self.parent_context().refresh_driver()
    }

    fn adapter(&self) -> Option<Adapter> {
        self.parent_context.adapter()
    }
}

fn print_diagnostics_information_on_context_creation_failure(
    device: &Device,
    desired_api: GLApi,
    desired_version: GLVersion,
) {
    println!("===============================================================");
    println!(
        "Could not create a {desired_api:?} {:?}.{:?} context when starting Servo.",
        desired_version.major, desired_version.minor
    );

    let version = surfman::GLVersion { major: 1, minor: 0 };
    match device
        .create_context_descriptor(&ContextAttributes {
            flags: ContextAttributeFlags::empty(),
            version,
        })
        .and_then(|context_descriptor| device.create_context(&context_descriptor, None))
    {
        Ok(mut context) => {
            #[expect(unsafe_code)]
            let glow_gl = unsafe {
                glow::Context::from_loader_function(|function_name| {
                    device.get_proc_address(&context, function_name)
                })
            };

            println!(
                "It's likely that your version of OpenGL ({:?}.{:?}) is too old.",
                glow_gl.version().major,
                glow_gl.version().minor
            );
            println!("If not, please file a bug at https://github.com/servo/servo/issues.");
            let _ = device.destroy_context(&mut context);
        },
        Err(_) => {
            println!("Could not create any {desired_api:?} context.");
            println!("Ensure that OpenGL is working on your system.");
            println!("If it is, please file a bug at https://github.com/servo/servo/issues.");
        },
    }
    println!("===============================================================\n");
}

#[cfg(test)]
mod test {
    use std::cell::Cell;
    use std::rc::Rc;

    use dpi::PhysicalSize;
    use euclid::{Box2D, Point2D, Size2D};
    use gleam::gl;
    use image::Rgba;
    use surfman::chains::PreserveBuffer;
    use surfman::{
        Connection, ContextAttributeFlags, ContextAttributes, Error, GLApi, GLVersion,
        SurfaceAccess, SurfaceType,
    };

    use super::{Framebuffer, SurfmanRenderingContext, WindowRenderingContext};
    use crate::rendering_context::{RenderingContext, SoftwareRenderingContext};

    struct FailpointReset {
        device: surfman::Device,
    }

    impl Drop for FailpointReset {
        fn drop(&mut self) {
            self.device.clear_make_current_failpoints_for_testing();
        }
    }

    fn reset_failpoints(device: &surfman::Device) -> FailpointReset {
        device.clear_make_current_failpoints_for_testing();
        FailpointReset {
            device: device.clone(),
        }
    }

    #[test]
    #[expect(unsafe_code)]
    fn test_read_pixels() -> Result<(), Error> {
        let connection = Connection::new()?;
        let adapter = connection.create_software_adapter()?;
        let device = connection.create_device(&adapter)?;
        let context_descriptor = device.create_context_descriptor(&ContextAttributes {
            version: GLVersion::new(3, 0),
            flags: ContextAttributeFlags::empty(),
        })?;
        let mut context = device.create_context(&context_descriptor, None)?;

        let gl = match connection.gl_api() {
            GLApi::GL => unsafe { gl::GlFns::load_with(|s| device.get_proc_address(&context, s)) },
            GLApi::GLES => unsafe {
                gl::GlesFns::load_with(|s| device.get_proc_address(&context, s))
            },
        };

        device.make_context_current(&context)?;

        {
            const SIZE: u32 = 16;
            let framebuffer = Framebuffer::new(gl, PhysicalSize::new(SIZE, SIZE));
            framebuffer.bind();
            framebuffer
                .gl
                .clear_color(12.0 / 255.0, 34.0 / 255.0, 56.0 / 255.0, 78.0 / 255.0);
            framebuffer.gl.clear(gl::COLOR_BUFFER_BIT);

            let rect = Box2D::from_origin_and_size(Point2D::zero(), Size2D::new(SIZE, SIZE));
            let img = framebuffer
                .read_to_image(rect.to_i32())
                .expect("Should have been able to read back image.");
            assert_eq!(img.width(), SIZE);
            assert_eq!(img.height(), SIZE);

            let expected_pixel: Rgba<u8> = Rgba([12, 34, 56, 78]);
            assert!(img.pixels().all(|&p| p == expected_pixel));
        }

        device.destroy_context(&mut context)?;

        Ok(())
    }

    #[test]
    fn test_take_window_resets_size_and_ignores_resize_without_surface() -> Result<(), Error> {
        let connection = Connection::new()?;
        let adapter = connection.create_software_adapter()?;
        let surfman_context = SurfmanRenderingContext::new(&connection, &adapter, None)?;
        let surface = surfman_context.create_surface(SurfaceType::Generic {
            size: Size2D::new(16, 16),
        })?;
        surfman_context.bind_surface(surface)?;
        surfman_context.make_current()?;

        let window = WindowRenderingContext {
            size: Cell::new(PhysicalSize::new(16, 16)),
            surfman_context,
        };
        window.take_window()?;
        assert_eq!(window.size(), PhysicalSize::new(0, 0));
        assert!(matches!(window.take_window(), Err(Error::Failed)));

        window.resize(PhysicalSize::new(32, 32));
        assert_eq!(window.size(), PhysicalSize::new(0, 0));
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_take_window_fallback_resets_size_when_destroy_make_current_fails() -> Result<(), Error>
    {
        let connection = Connection::new()?;
        let adapter = connection.create_software_adapter()?;
        let surfman_context = SurfmanRenderingContext::new(&connection, &adapter, None)?;
        let surface = surfman_context.create_surface(SurfaceType::Generic {
            size: Size2D::new(16, 16),
        })?;
        surfman_context.bind_surface(surface)?;
        surfman_context.make_current()?;
        let device = surfman_context.device.borrow().clone();
        let _failpoints = reset_failpoints(&device);

        // Fail make-current specifically inside destroy_surface. take_window
        // must still succeed, clear the surface without panicking, and reset
        // the reported size.
        device.fail_destroy_surface_make_current_for_testing(1);
        let window = WindowRenderingContext {
            size: Cell::new(PhysicalSize::new(16, 16)),
            surfman_context,
        };
        window.take_window()?;
        assert_eq!(window.size(), PhysicalSize::new(0, 0));
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn create_window_test_context(
        size: PhysicalSize<u32>,
    ) -> Result<(WindowRenderingContext, surfman::Device), Error> {
        let connection = Connection::new()?;
        let adapter = connection.create_software_adapter()?;
        let surfman_context = SurfmanRenderingContext::new(&connection, &adapter, None)?;
        let surface = surfman_context.create_surface(SurfaceType::Generic {
            size: Size2D::new(size.width as i32, size.height as i32),
        })?;
        surfman_context.bind_surface(surface)?;
        surfman_context.make_current()?;
        let device = surfman_context.device.borrow().clone();
        Ok((
            WindowRenderingContext {
                size: std::cell::Cell::new(size),
                surfman_context,
            },
            device,
        ))
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_swap_chain_resize_succeeds_when_destroying_old_surface_fails() -> Result<(), Error> {
        let software = SoftwareRenderingContext::new(PhysicalSize::new(16, 16))?;
        software.make_current()?;
        let device = software.surfman_rendering_info.device.borrow().clone();
        let _failpoints = reset_failpoints(&device);
        device.fail_destroy_surface_for_testing(1);

        let result = {
            let device = software.surfman_rendering_info.device.borrow();
            let mut context = software.surfman_rendering_info.context.borrow_mut();
            software
                .swap_chain
                .resize(&device, &mut context, Size2D::new(32, 32))
        };
        assert!(
            result.is_ok(),
            "cleanup failure after an applied resize must not return an error: {result:?}"
        );
        assert_eq!(software.swap_chain.size(), Size2D::new(32, 32));
        software.present();
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_software_present_and_resize_recover_from_make_current_failure() -> Result<(), Error> {
        let software = SoftwareRenderingContext::new(PhysicalSize::new(16, 16))?;
        software.make_current()?;
        let device = software.surfman_rendering_info.device.borrow().clone();
        let _failpoints = reset_failpoints(&device);

        // A failed unbind during swap_buffers must destroy the newly created
        // back buffer and leave the attached back buffer usable.
        device.fail_unbind_surface_make_current_for_testing(1);
        software.present();
        software.present();

        // The same failure during resize must clean up the new surface and
        // keep the old size so a later resize can succeed.
        device.fail_unbind_surface_make_current_for_testing(1);
        software.resize(PhysicalSize::new(32, 32));
        assert_eq!(software.size(), PhysicalSize::new(16, 16));
        software.resize(PhysicalSize::new(32, 32));
        assert_eq!(software.size(), PhysicalSize::new(32, 32));
        software.present();
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_take_window_resets_size_when_unbind_detaches_before_error() -> Result<(), Error> {
        let (window, device) = create_window_test_context(PhysicalSize::new(16, 16))?;
        let _failpoints = reset_failpoints(&device);
        device.fail_unbind_surface_after_detach_for_testing(1);
        let error = window
            .take_window()
            .expect_err("unbind failure must be reported");
        assert!(matches!(error, Error::Failed));
        assert_eq!(window.size(), PhysicalSize::new(0, 0));
        {
            let context = window.surfman_context.context.borrow();
            assert!(matches!(device.context_surface_info(&context), Ok(None)));
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_take_window_resets_size_when_destroy_fails() -> Result<(), Error> {
        let (window, device) = create_window_test_context(PhysicalSize::new(16, 16))?;
        let _failpoints = reset_failpoints(&device);
        device.fail_destroy_surface_for_testing(1);
        let error = window
            .take_window()
            .expect_err("destroy failure must be reported");
        assert!(matches!(error, Error::Failed));
        assert_eq!(window.size(), PhysicalSize::new(0, 0));
        assert!(matches!(window.take_window(), Err(Error::Failed)));
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_software_resize_updates_size_when_destroying_old_surface_fails() -> Result<(), Error> {
        let software = SoftwareRenderingContext::new(PhysicalSize::new(16, 16))?;
        software.make_current()?;
        let device = software.surfman_rendering_info.device.borrow().clone();
        let _failpoints = reset_failpoints(&device);

        device.fail_destroy_surface_for_testing(1);
        software.resize(PhysicalSize::new(32, 32));
        assert_eq!(software.size(), PhysicalSize::new(32, 32));
        assert_eq!(software.swap_chain.size(), Size2D::new(32, 32));
        software.present();
        assert_eq!(software.size(), PhysicalSize::new(32, 32));
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_software_present_failed_bind_poisons_back_buffer() -> Result<(), Error> {
        let software = SoftwareRenderingContext::new(PhysicalSize::new(16, 16))?;
        software.make_current()?;
        let device = software.surfman_rendering_info.device.borrow().clone();
        let _failpoints = reset_failpoints(&device);
        device.fail_bind_surface_for_testing(1);

        {
            let device = software.surfman_rendering_info.device.borrow();
            let mut context = software.surfman_rendering_info.context.borrow_mut();
            let error = software
                .swap_chain
                .swap_buffers(&device, &mut context, PreserveBuffer::No)
                .expect_err("bind failure must fail swap_buffers");
            assert!(matches!(error, Error::Failed));
            // The poisoned state must reject reuse instead of pretending to be
            // attached with no surface; dropping it must also not panic.
            assert!(matches!(
                software
                    .swap_chain
                    .resize(&device, &mut context, Size2D::new(32, 32)),
                Err(Error::Failed)
            ));
            assert!(matches!(
                software
                    .swap_chain
                    .swap_buffers(&device, &mut context, PreserveBuffer::No),
                Err(Error::Failed)
            ));
        }
        drop(software);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_set_window_restores_surface_when_bind_fails() -> Result<(), Error> {
        let (window, device) = create_window_test_context(PhysicalSize::new(16, 16))?;
        let _failpoints = reset_failpoints(&device);
        let new_surface = {
            let context = window.surfman_context.context.borrow();
            device.create_surface(
                &context,
                SurfaceAccess::GPUOnly,
                SurfaceType::Generic {
                    size: Size2D::new(32, 32),
                },
            )?
        };
        device.fail_bind_surface_for_testing(1);
        let mut context = window.surfman_context.context.borrow_mut();
        let error = window
            .replace_bound_surface(
                &device,
                &mut context,
                new_surface,
                PhysicalSize::new(32, 32),
            )
            .expect_err("bind failure must be reported");
        assert!(matches!(error, Error::Failed));
        assert_eq!(window.size(), PhysicalSize::new(16, 16));
        let info = device
            .context_surface_info(&context)?
            .expect("old surface must be restored");
        assert_eq!(info.size, Size2D::new(16, 16));
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_set_window_resets_size_when_bind_and_restore_fail() -> Result<(), Error> {
        let (window, device) = create_window_test_context(PhysicalSize::new(16, 16))?;
        let _failpoints = reset_failpoints(&device);
        let new_surface = {
            let context = window.surfman_context.context.borrow();
            device.create_surface(
                &context,
                SurfaceAccess::GPUOnly,
                SurfaceType::Generic {
                    size: Size2D::new(32, 32),
                },
            )?
        };
        device.fail_bind_surface_for_testing(2);
        let mut context = window.surfman_context.context.borrow_mut();
        let error = window
            .replace_bound_surface(
                &device,
                &mut context,
                new_surface,
                PhysicalSize::new(32, 32),
            )
            .expect_err("both bind attempts must fail");
        assert!(matches!(error, Error::Failed));
        assert_eq!(window.size(), PhysicalSize::new(0, 0));
        assert!(matches!(device.context_surface_info(&context), Ok(None)));
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_set_window_resets_size_when_unbind_detaches_before_error() -> Result<(), Error> {
        let (window, device) = create_window_test_context(PhysicalSize::new(16, 16))?;
        let _failpoints = reset_failpoints(&device);
        let new_surface = {
            let context = window.surfman_context.context.borrow();
            device.create_surface(
                &context,
                SurfaceAccess::GPUOnly,
                SurfaceType::Generic {
                    size: Size2D::new(32, 32),
                },
            )?
        };
        device.fail_unbind_surface_after_detach_for_testing(1);
        let mut context = window.surfman_context.context.borrow_mut();
        let error = window
            .replace_bound_surface(
                &device,
                &mut context,
                new_surface,
                PhysicalSize::new(32, 32),
            )
            .expect_err("unbind failure must be reported");
        assert!(matches!(error, Error::Failed));
        assert_eq!(window.size(), PhysicalSize::new(0, 0));
        assert!(matches!(device.context_surface_info(&context), Ok(None)));
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_set_window_keeps_new_surface_when_destroying_old_fails() -> Result<(), Error> {
        let (window, device) = create_window_test_context(PhysicalSize::new(16, 16))?;
        let _failpoints = reset_failpoints(&device);
        let new_surface = {
            let context = window.surfman_context.context.borrow();
            device.create_surface(
                &context,
                SurfaceAccess::GPUOnly,
                SurfaceType::Generic {
                    size: Size2D::new(32, 32),
                },
            )?
        };
        device.fail_destroy_surface_for_testing(1);
        let mut context = window.surfman_context.context.borrow_mut();
        window.replace_bound_surface(
            &device,
            &mut context,
            new_surface,
            PhysicalSize::new(32, 32),
        )?;
        assert_eq!(window.size(), PhysicalSize::new(32, 32));
        let info = device
            .context_surface_info(&context)?
            .expect("new surface must remain attached");
        assert_eq!(info.size, Size2D::new(32, 32));
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_set_window_rolls_back_when_make_current_fails_after_bind() -> Result<(), Error> {
        let (window, device) = create_window_test_context(PhysicalSize::new(16, 16))?;
        let _failpoints = reset_failpoints(&device);
        let new_surface = {
            let context = window.surfman_context.context.borrow();
            device.create_surface(
                &context,
                SurfaceAccess::GPUOnly,
                SurfaceType::Generic {
                    size: Size2D::new(32, 32),
                },
            )?
        };
        device.fail_make_context_current_call_for_testing(1);
        let mut context = window.surfman_context.context.borrow_mut();
        let error = window
            .replace_bound_surface(
                &device,
                &mut context,
                new_surface,
                PhysicalSize::new(32, 32),
            )
            .expect_err("make-current failure must be reported");
        assert!(matches!(error, Error::MakeCurrentFailed(_)));
        assert_eq!(window.size(), PhysicalSize::new(16, 16));
        let info = device
            .context_surface_info(&context)?
            .expect("old surface must be restored after rollback");
        assert_eq!(info.size, Size2D::new(16, 16));
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_software_drop_survives_make_current_failure() -> Result<(), Error> {
        let software = SoftwareRenderingContext::new(PhysicalSize::new(16, 16))?;
        software.make_current()?;
        let device = software.surfman_rendering_info.device.borrow().clone();
        let _failpoints = reset_failpoints(&device);

        // Fail unbind during swap-chain destruction and make-current during
        // context teardown. Dropping the context must not panic.
        device.fail_unbind_surface_make_current_for_testing(1);
        device.fail_destroy_surface_make_current_for_testing(1);
        drop(software);
        Ok(())
    }

    #[test]
    fn test_offscreen_child_context() -> Result<(), Error> {
        let connection = Connection::new()?;
        let adapter = connection.create_software_adapter()?;
        let surfman_context = SurfmanRenderingContext::new(&connection, &adapter, None)?;
        let surface = surfman_context.create_surface(SurfaceType::Generic {
            size: Size2D::new(16, 16),
        })?;
        surfman_context.bind_surface(surface)?;
        surfman_context.make_current()?;

        let window = Rc::new(WindowRenderingContext {
            size: Cell::new(PhysicalSize::new(16, 16)),
            surfman_context,
        });
        let offscreen = window.offscreen_context(PhysicalSize::new(8, 8));
        assert_eq!(offscreen.size(), PhysicalSize::new(8, 8));
        assert!(std::ptr::eq(offscreen.parent_context(), window.as_ref()));
        offscreen.make_current()?;
        offscreen.prepare_for_rendering();
        let rect = Box2D::from_origin_and_size(Point2D::zero(), Size2D::new(8, 8));
        let image = offscreen
            .read_to_image(rect.to_i32())
            .expect("offscreen context should be readable");
        assert_eq!((image.width(), image.height()), (8, 8));
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[expect(unsafe_code)]
    fn test_destroy_surface_switches_to_own_context() -> Result<(), Error> {
        let connection = Connection::new()?;
        let adapter = connection.create_software_adapter()?;
        let device = connection.create_device(&adapter)?;
        let context_descriptor = device.create_context_descriptor(&ContextAttributes {
            version: GLVersion::new(3, 0),
            flags: ContextAttributeFlags::empty(),
        })?;
        let mut context = device.create_context(&context_descriptor, None)?;
        device.make_context_current(&context)?;
        let gl = match connection.gl_api() {
            GLApi::GL => unsafe {
                gl::GlFns::load_with(|symbol| device.get_proc_address(&context, symbol))
            },
            GLApi::GLES => unsafe {
                gl::GlesFns::load_with(|symbol| device.get_proc_address(&context, symbol))
            },
        };
        let mut surface = device.create_surface(
            &context,
            SurfaceAccess::GPUOnly,
            SurfaceType::Generic {
                size: Size2D::new(16, 16),
            },
        )?;
        let surface_framebuffer = device
            .surface_info(&surface)
            .framebuffer_object
            .expect("surface should have a framebuffer");

        // Creating a second context makes it current; the first context's
        // surface remains attached but its GL objects must not be deleted from
        // the second context.
        let second_descriptor = device.create_context_descriptor(&ContextAttributes {
            version: GLVersion::new(3, 0),
            flags: ContextAttributeFlags::empty(),
        })?;
        let mut second_context = device.create_context(&second_descriptor, None)?;
        device.make_context_current(&second_context)?;
        let marker_framebuffer = gl.gen_framebuffers(1)[0];
        gl.bind_framebuffer(gl::FRAMEBUFFER, marker_framebuffer);
        let marker_texture = gl.gen_textures(1)[0];
        gl.bind_texture(gl::TEXTURE_2D, marker_texture);
        gl.bind_texture(gl::TEXTURE_2D, 0);
        gl.bind_framebuffer(gl::FRAMEBUFFER, 0);
        assert_ne!(gl.is_framebuffer(marker_framebuffer), 0);
        assert_ne!(gl.is_texture(marker_texture), 0);

        device.destroy_surface(&mut context, &mut surface)?;

        assert_ne!(gl.is_framebuffer(marker_framebuffer), 0);
        assert_ne!(gl.is_texture(marker_texture), 0);

        device.make_context_current(&context)?;
        assert_eq!(gl.is_framebuffer(surface_framebuffer.0.get()), 0);

        device.make_context_current(&second_context)?;
        gl.delete_textures(&[marker_texture]);
        gl.delete_framebuffers(&[marker_framebuffer]);
        device.destroy_context(&mut second_context)?;
        device.destroy_context(&mut context)?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_failed_make_current_during_texture_creation_cleans_surface() -> Result<(), Error> {
        let connection = Connection::new()?;
        let adapter = connection.create_software_adapter()?;
        let surfman_context = SurfmanRenderingContext::new(&connection, &adapter, None)?;
        surfman_context.make_current()?;
        let surface = surfman_context.create_surface(SurfaceType::Generic {
            size: Size2D::new(16, 16),
        })?;

        // The first failure aborts `create_surface_texture`; the cleanup
        // `destroy_surface` then takes its non-GL fallback path. This must
        // clear the surface state without panicking in `Surface::drop`.
        let device = surfman_context.device.borrow().clone();
        let _failpoints = reset_failpoints(&device);
        device.fail_make_context_current_for_testing(1);
        device.fail_destroy_surface_make_current_for_testing(1);
        assert!(surfman_context.create_texture(surface).is_none());
        surfman_context.make_current()?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[expect(unsafe_code)]
    fn test_destroy_surface_texture_checks_owner_and_switches_context() -> Result<(), Error> {
        let connection = Connection::new()?;
        let adapter = connection.create_software_adapter()?;
        let device = connection.create_device(&adapter)?;
        let descriptor = device.create_context_descriptor(&ContextAttributes {
            version: GLVersion::new(3, 0),
            flags: ContextAttributeFlags::empty(),
        })?;
        let mut context = device.create_context(&descriptor, None)?;
        let mut second_context = device.create_context(&descriptor, None)?;
        let surface = device.create_surface(
            &context,
            SurfaceAccess::GPUOnly,
            SurfaceType::Generic {
                size: Size2D::new(16, 16),
            },
        )?;
        let texture = device
            .create_surface_texture(&mut second_context, surface)
            .map_err(|(error, _)| error)?;
        let texture_name = device
            .surface_texture_object(&texture)
            .expect("surface texture should have a GL texture");
        device.make_context_current(&context)?;

        let (error, texture) = device
            .destroy_surface_texture(&mut context, texture)
            .expect_err("wrong context must be rejected");
        assert!(matches!(error, Error::IncompatibleSurfaceTexture));
        assert!(device.surface_texture_object(&texture).is_some());

        let mut surface = device
            .destroy_surface_texture(&mut second_context, texture)
            .map_err(|(error, _)| error)?;
        device.make_context_current(&second_context)?;
        let gl = match connection.gl_api() {
            GLApi::GL => unsafe {
                gl::GlFns::load_with(|symbol| device.get_proc_address(&second_context, symbol))
            },
            GLApi::GLES => unsafe {
                gl::GlesFns::load_with(|symbol| device.get_proc_address(&second_context, symbol))
            },
        };
        assert_eq!(gl.is_texture(texture_name.0.get()), 0);
        device.destroy_surface(&mut context, &mut surface)?;

        let surface = device.create_surface(
            &context,
            SurfaceAccess::GPUOnly,
            SurfaceType::Generic {
                size: Size2D::new(16, 16),
            },
        )?;
        let texture = device
            .create_surface_texture(&mut second_context, surface)
            .map_err(|(error, _)| error)?;
        let _failpoints = reset_failpoints(&device);
        device.fail_make_context_current_for_testing(1);
        let mut surface = device
            .destroy_surface_texture(&mut second_context, texture)
            .expect("make-current fallback should still return the surface");
        device.destroy_surface(&mut context, &mut surface)?;
        device.destroy_context(&mut second_context)?;
        device.destroy_context(&mut context)?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[expect(unsafe_code)]
    fn test_present_switches_to_owning_context_and_preserves_other_context() -> Result<(), Error> {
        let connection = Connection::new()?;
        let adapter = connection.create_software_adapter()?;
        let device = connection.create_device(&adapter)?;
        let descriptor = device.create_context_descriptor(&ContextAttributes {
            version: GLVersion::new(3, 0),
            flags: ContextAttributeFlags::empty(),
        })?;
        let mut context = device.create_context(&descriptor, None)?;
        let mut second_context = device.create_context(&descriptor, None)?;
        let surface = device.create_surface(
            &context,
            SurfaceAccess::GPUOnly,
            SurfaceType::Generic {
                size: Size2D::new(16, 16),
            },
        )?;
        device
            .bind_surface_to_context(&mut context, surface)
            .map_err(|(error, _)| error)?;

        device.make_context_current(&second_context)?;
        let gl = match connection.gl_api() {
            GLApi::GL => unsafe {
                gl::GlFns::load_with(|symbol| device.get_proc_address(&second_context, symbol))
            },
            GLApi::GLES => unsafe {
                gl::GlesFns::load_with(|symbol| device.get_proc_address(&second_context, symbol))
            },
        };
        let marker_framebuffer = gl.gen_framebuffers(1)[0];
        gl.bind_framebuffer(gl::FRAMEBUFFER, marker_framebuffer);
        let marker_texture = gl.gen_textures(1)[0];
        gl.bind_texture(gl::TEXTURE_2D, marker_texture);
        gl.bind_texture(gl::TEXTURE_2D, 0);
        gl.bind_framebuffer(gl::FRAMEBUFFER, 0);
        assert_ne!(gl.is_framebuffer(marker_framebuffer), 0);
        assert_ne!(gl.is_texture(marker_texture), 0);

        let _failpoints = reset_failpoints(&device);
        assert!(matches!(
            device.present_bound_surface(&mut context),
            Err(Error::NoWidgetAttached)
        ));
        assert_ne!(gl.is_framebuffer(marker_framebuffer), 0);
        assert_ne!(gl.is_texture(marker_texture), 0);

        device.fail_make_context_current_for_testing(1);
        assert!(matches!(
            device.present_bound_surface(&mut context),
            Err(Error::MakeCurrentFailed(_))
        ));
        assert_ne!(gl.is_framebuffer(marker_framebuffer), 0);
        assert_ne!(gl.is_texture(marker_texture), 0);

        let mut surface = device
            .unbind_surface_from_context(&mut context)?
            .expect("surface should be attached");
        assert!(matches!(
            device.present_surface(&second_context, &mut surface),
            Err(Error::IncompatibleSurface)
        ));
        device.fail_make_context_current_for_testing(1);
        assert!(matches!(
            device.present_surface(&context, &mut surface),
            Err(Error::MakeCurrentFailed(_))
        ));
        assert!(matches!(
            device.present_surface(&context, &mut surface),
            Err(Error::NoWidgetAttached)
        ));
        assert_ne!(gl.is_framebuffer(marker_framebuffer), 0);
        assert_ne!(gl.is_texture(marker_texture), 0);

        gl.delete_textures(&[marker_texture]);
        gl.delete_framebuffers(&[marker_framebuffer]);
        device.destroy_surface(&mut context, &mut surface)?;
        device.destroy_context(&mut second_context)?;
        device.destroy_context(&mut context)?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_destroy_context_cleans_attached_surface_on_make_current_failure() -> Result<(), Error> {
        let connection = Connection::new()?;
        let adapter = connection.create_software_adapter()?;
        let surfman_context = SurfmanRenderingContext::new(&connection, &adapter, None)?;
        surfman_context.make_current()?;
        let surface = surfman_context.create_surface(SurfaceType::Generic {
            size: Size2D::new(16, 16),
        })?;
        surfman_context.bind_surface(surface)?;
        let device = surfman_context.device.borrow().clone();
        let _failpoints = reset_failpoints(&device);
        device.fail_destroy_surface_make_current_for_testing(1);
        // Dropping the rendering context must release the attached CGL context
        // and clear the surface state even though make-current fails.
        drop(surfman_context);
        Ok(())
    }

    #[test]
    fn test_minimum_size_error() {
        let result = SoftwareRenderingContext::new(PhysicalSize {
            width: 0,
            height: 1,
        });
        match result {
            Err(surfman::Error::Failed) => (),
            _ => panic!("Expected {:?}", surfman::Error::Failed),
        }
    }

    #[test]
    fn test_window_size_bounds() {
        let size = WindowRenderingContext::window_size(PhysicalSize::new(800, 600))
            .expect("valid window size should be accepted");
        assert_eq!((size.width, size.height), (800, 600));

        assert!(WindowRenderingContext::window_size(PhysicalSize::new(0, 10)).is_err());
        assert!(WindowRenderingContext::window_size(PhysicalSize::new(10, 0)).is_err());
        assert!(WindowRenderingContext::window_size(PhysicalSize::new(u32::MAX, 10)).is_err());
        assert!(
            WindowRenderingContext::window_size(PhysicalSize::new(10, i32::MAX as u32 + 1))
                .is_err()
        );
    }
}
