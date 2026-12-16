//! A handle to the device. (This is a no-op, because handles are implicit in Apple's Core OpenGL.)

use super::connection::Connection;
use crate::base::io_surface::device::{Adapter as SystemAdapter, Device as SystemDevice};
use crate::cgl::context::{CurrentContextGuard, NativeContext};
use crate::cgl::error::ToWindowingApiError;
use crate::cgl::ffi::{CGLReleaseContext, CGLRetainContext};
use crate::cgl::surface::{surface_bind_to_gl_texture, NativeSurface};
use crate::context::{ContextID, CREATE_CONTEXT_MUTEX};
use crate::renderbuffers::Renderbuffers;
use crate::surface::Framebuffer;
use crate::{
    gl, gl_utils, Context, GLVersion, NativeWidget, Surface, SurfaceAccess, SurfaceInfo,
    SurfaceTexture, SurfaceType, WindowingApiError,
};
use crate::{ContextAttributeFlags, ContextAttributes, ContextDescriptor, Error, GLApi, Gl};
use cgl::{
    kCGLPFAAllowOfflineRenderers, kCGLPFAAlphaSize, kCGLPFADepthSize, kCGLPFAOpenGLProfile,
    kCGLPFAStencilSize, CGLChoosePixelFormat, CGLContextObj, CGLCreateContext,
    CGLDescribePixelFormat, CGLError, CGLGetPixelFormat, CGLPixelFormatAttribute,
    CGLRetainPixelFormat, CGLSetCurrentContext,
};
use euclid::default::Size2D;
use glow::HasContext;
use glow::Texture;
use log::warn;
use objc2_core_foundation::{CFBundle, CFRetained, CFString};
use objc2_io_surface::IOSurfaceRef;
use std::fmt::Debug;
use std::marker::PhantomData;
use std::os::raw::c_void;
use std::rc::Rc;
use std::{mem, ptr};

pub use crate::base::io_surface::device::NativeDevice;

const SURFACE_GL_TEXTURE_TARGET: u32 = gl::TEXTURE_RECTANGLE;

// No CGL error occurred.
#[allow(non_upper_case_globals)]
const kCGLNoError: CGLError = 0;

// Choose a renderer compatible with GL 1.0.
#[allow(non_upper_case_globals)]
const kCGLOGLPVersion_Legacy: CGLPixelFormatAttribute = 0x1000;
// Choose a renderer capable of GL3.2 or later.
#[allow(non_upper_case_globals)]
const kCGLOGLPVersion_3_2_Core: CGLPixelFormatAttribute = 0x3200;
// Choose a renderer capable of GL4.1 or later.
#[allow(non_upper_case_globals)]
const kCGLOGLPVersion_GL4_Core: CGLPixelFormatAttribute = 0x4100;

thread_local! {
    static OPENGL_FRAMEWORK: CFRetained<CFBundle> = {
        static OPENGL_FRAMEWORK_IDENTIFIER: &str = "com.apple.opengl";
        let framework_identifier = CFString::from_str(OPENGL_FRAMEWORK_IDENTIFIER);
        let framework = CFBundle::bundle_with_identifier(Some(&framework_identifier));
        framework.unwrap()
    };
}

#[cfg(any(test, feature = "sm-failpoints"))]
thread_local! {
    static FAIL_MAKE_CURRENT_STATE: std::cell::Cell<(u32, u32)> =
        const { std::cell::Cell::new((0, 0)) };
    static FAIL_DESTROY_SURFACE_MAKE_CURRENT_COUNT: std::cell::Cell<u32> =
        const { std::cell::Cell::new(0) };
    static FAIL_UNBIND_SURFACE_MAKE_CURRENT_COUNT: std::cell::Cell<u32> =
        const { std::cell::Cell::new(0) };
    static FAIL_UNBIND_SURFACE_AFTER_DETACH_COUNT: std::cell::Cell<u32> =
        const { std::cell::Cell::new(0) };
    static FAIL_DESTROY_SURFACE_COUNT: std::cell::Cell<u32> =
        const { std::cell::Cell::new(0) };
    static FAIL_BIND_SURFACE_COUNT: std::cell::Cell<u32> =
        const { std::cell::Cell::new(0) };
    static FAIL_MAKE_CONTEXT_CURRENT_CALL_COUNT: std::cell::Cell<u32> =
        const { std::cell::Cell::new(0) };
}

/// Represents a hardware display adapter that can be used for rendering (including the CPU).
///
/// Adapters can be sent between threads. To render with an adapter, open a thread-local `Device`.
#[derive(Clone, Debug)]
pub struct Adapter(pub(crate) SystemAdapter);

/// A thread-local handle to a device.
///
/// Devices contain most of the relevant surface management methods.
#[derive(Clone)]
pub struct Device(pub(crate) SystemDevice);

impl Device {
    /// Returns the native device corresponding to this device.
    #[inline]
    pub fn native_device(&self) -> NativeDevice {
        self.0.native_device()
    }

    /// Returns the display server connection that this device was created with.
    #[inline]
    pub fn connection(&self) -> Connection {
        Connection(self.0.connection())
    }

    /// Returns the adapter that this device was created with.
    #[inline]
    pub fn adapter(&self) -> Adapter {
        Adapter(self.0.adapter())
    }

    /// Returns the OpenGL API flavor that this device supports (OpenGL or OpenGL ES).
    #[inline]
    pub fn gl_api(&self) -> GLApi {
        GLApi::GL
    }

    /// Creates a context descriptor with the given attributes.
    ///
    /// Context descriptors are local to this device.
    pub fn create_context_descriptor(
        &self,
        attributes: &ContextAttributes,
    ) -> Result<ContextDescriptor, Error> {
        if attributes
            .flags
            .contains(ContextAttributeFlags::COMPATIBILITY_PROFILE)
            && attributes.version.major > 2
        {
            return Err(Error::UnsupportedGLProfile);
        };

        let profile = if attributes.version.major >= 4 {
            kCGLOGLPVersion_GL4_Core
        } else if attributes.version.major == 3 {
            kCGLOGLPVersion_3_2_Core
        } else {
            kCGLOGLPVersion_Legacy
        };

        let flags = attributes.flags;
        let alpha_size = if flags.contains(ContextAttributeFlags::ALPHA) {
            8
        } else {
            0
        };
        let depth_size = if flags.contains(ContextAttributeFlags::DEPTH) {
            24
        } else {
            0
        };
        let stencil_size = if flags.contains(ContextAttributeFlags::STENCIL) {
            8
        } else {
            0
        };

        let mut cgl_pixel_format_attributes = vec![
            kCGLPFAOpenGLProfile,
            profile,
            kCGLPFAAlphaSize,
            alpha_size,
            kCGLPFADepthSize,
            depth_size,
            kCGLPFAStencilSize,
            stencil_size,
        ];

        // This means "opt into the integrated GPU".
        //
        // https://supermegaultragroovy.com/2016/12/10/auto-graphics-switching/
        if self.adapter().0.is_low_power {
            cgl_pixel_format_attributes.push(kCGLPFAAllowOfflineRenderers);
        }

        cgl_pixel_format_attributes.extend_from_slice(&[0, 0]);

        unsafe {
            let (mut cgl_pixel_format, mut cgl_pixel_format_count) = (ptr::null_mut(), 0);
            let err = CGLChoosePixelFormat(
                cgl_pixel_format_attributes.as_ptr(),
                &mut cgl_pixel_format,
                &mut cgl_pixel_format_count,
            );
            if err != kCGLNoError {
                return Err(Error::PixelFormatSelectionFailed(
                    err.to_windowing_api_error(),
                ));
            }
            if cgl_pixel_format_count == 0 {
                return Err(Error::NoPixelFormatFound);
            }

            Ok(ContextDescriptor { cgl_pixel_format })
        }
    }

    /// Creates a new OpenGL context.
    ///
    /// The context initially has no surface attached. Until a surface is bound to it, rendering
    /// commands will fail or have no effect.
    pub fn create_context(
        &self,
        descriptor: &ContextDescriptor,
        share_with: Option<&Context>,
    ) -> Result<Context, Error> {
        // Take a lock so that we're only creating one context at a time. `CGLChoosePixelFormat`
        // will fail, returning `kCGLBadConnection`, if multiple threads try to open a display
        // connection simultaneously.
        let mut next_context_id = CREATE_CONTEXT_MUTEX.lock().unwrap();

        unsafe {
            // Create the CGL context.
            let mut cgl_context = ptr::null_mut();
            let err = CGLCreateContext(
                descriptor.cgl_pixel_format,
                share_with.map_or(ptr::null_mut(), |ctx| ctx.cgl_context),
                &mut cgl_context,
            );
            if err != kCGLNoError {
                return Err(Error::ContextCreationFailed(err.to_windowing_api_error()));
            }
            debug_assert_ne!(cgl_context, ptr::null_mut());

            make_cgl_context_current(cgl_context)?;
            // Wrap and return the context.
            let context = Context {
                cgl_context,
                id: *next_context_id,
                framebuffer: Framebuffer::None,
                gl: Rc::new(Gl::from_loader_function(get_proc_address)),
            };
            next_context_id.0 += 1;
            Ok(context)
        }
    }

    /// Wraps a `CGLContext` in a `surfman` context and returns it.
    ///
    /// This function takes ownership of the native context and does not adjust its reference
    /// count.
    pub unsafe fn create_context_from_native_context(
        &self,
        native_context: NativeContext,
    ) -> Result<Context, Error> {
        let mut next_context_id = CREATE_CONTEXT_MUTEX.lock().unwrap();
        let context = Context {
            cgl_context: native_context.0,
            id: *next_context_id,
            framebuffer: Framebuffer::None,
            gl: Rc::new(Gl::from_loader_function(get_proc_address)),
        };
        next_context_id.0 += 1;
        mem::forget(native_context);
        Ok(context)
    }

    /// Destroys a context.
    ///
    /// The context must have been created on this device.
    pub fn destroy_context(&self, context: &mut Context) -> Result<(), Error> {
        if context.cgl_context.is_null() {
            return Ok(());
        }

        if let Framebuffer::Surface(mut surface) =
            mem::replace(&mut context.framebuffer, Framebuffer::None)
        {
            self.destroy_surface(context, &mut surface)?;
        }

        unsafe {
            CGLSetCurrentContext(ptr::null_mut());
            CGLReleaseContext(context.cgl_context);
            context.cgl_context = ptr::null_mut();
        }

        Ok(())
    }

    /// Returns the descriptor that this context was created with.
    #[inline]
    pub fn context_descriptor(&self, context: &Context) -> ContextDescriptor {
        unsafe {
            let mut cgl_pixel_format = CGLGetPixelFormat(context.cgl_context);
            cgl_pixel_format = CGLRetainPixelFormat(cgl_pixel_format);
            ContextDescriptor { cgl_pixel_format }
        }
    }

    /// Makes the context the current OpenGL context for this thread.
    ///
    /// After calling this function, it is valid to use OpenGL rendering commands.
    pub fn make_context_current(&self, context: &Context) -> Result<(), Error> {
        #[cfg(any(test, feature = "sm-failpoints"))]
        let fail = FAIL_MAKE_CONTEXT_CURRENT_CALL_COUNT.with(|count| {
            let remaining = count.get();
            if remaining > 0 {
                count.set(remaining - 1);
                true
            } else {
                false
            }
        });
        #[cfg(any(test, feature = "sm-failpoints"))]
        if fail {
            return Err(Error::MakeCurrentFailed(WindowingApiError::Failed));
        }
        self.make_context_current_inner(context)
    }

    fn make_context_current_inner(&self, context: &Context) -> Result<(), Error> {
        make_cgl_context_current(context.cgl_context)
    }

    /// Removes the current OpenGL context from this thread.
    ///
    /// After calling this function, OpenGL rendering commands will fail until a new context is
    /// made current.
    pub fn make_no_context_current(&self) -> Result<(), Error> {
        unsafe {
            let err = CGLSetCurrentContext(ptr::null_mut());
            if err != kCGLNoError {
                return Err(Error::MakeCurrentFailed(err.to_windowing_api_error()));
            }
            Ok(())
        }
    }

    pub(crate) fn temporarily_make_context_current(
        &self,
        context: &Context,
    ) -> Result<CurrentContextGuard, Error> {
        #[cfg(any(test, feature = "sm-failpoints"))]
        let fail = FAIL_MAKE_CURRENT_STATE.with(|state| {
            let (skip, fail) = state.get();
            if fail == 0 {
                false
            } else if skip > 0 {
                state.set((skip - 1, fail));
                false
            } else {
                state.set((0, fail - 1));
                true
            }
        });
        #[cfg(any(test, feature = "sm-failpoints"))]
        if fail {
            return Err(Error::MakeCurrentFailed(WindowingApiError::Failed));
        }
        let guard = CurrentContextGuard::new();
        self.make_context_current_inner(context)?;
        Ok(guard)
    }

    /// Fail the next `times` calls to temporarily make a context current.
    /// This is only available in tests and with the `sm-failpoints` feature.
    #[cfg(any(test, feature = "sm-failpoints"))]
    #[doc(hidden)]
    pub fn fail_make_context_current_for_testing(&self, times: u32) {
        self.fail_make_context_current_after_for_testing(0, times);
    }

    /// Skip `successes` temporary make-current calls, then fail the next
    /// `failures` calls. Only available in tests with `sm-failpoints`.
    #[cfg(any(test, feature = "sm-failpoints"))]
    #[doc(hidden)]
    pub fn fail_make_context_current_after_for_testing(&self, successes: u32, failures: u32) {
        FAIL_MAKE_CURRENT_STATE.with(|state| state.set((successes, failures)));
    }

    /// Fail make-current inside `destroy_surface` without depending on the
    /// number of make-current calls made by callers.
    #[cfg(any(test, feature = "sm-failpoints"))]
    #[doc(hidden)]
    pub fn fail_destroy_surface_make_current_for_testing(&self, times: u32) {
        FAIL_DESTROY_SURFACE_MAKE_CURRENT_COUNT.with(|count| count.set(times));
    }

    /// Fail make-current inside `unbind_surface_from_context` without
    /// depending on the number of make-current calls made by callers.
    #[cfg(any(test, feature = "sm-failpoints"))]
    #[doc(hidden)]
    pub fn fail_unbind_surface_make_current_for_testing(&self, times: u32) {
        FAIL_UNBIND_SURFACE_MAKE_CURRENT_COUNT.with(|count| count.set(times));
    }

    /// Detach the context surface and then return an error from `unbind_surface_from_context`
    /// for the next `times` calls.
    #[cfg(any(test, feature = "sm-failpoints"))]
    #[doc(hidden)]
    pub fn fail_unbind_surface_after_detach_for_testing(&self, times: u32) {
        FAIL_UNBIND_SURFACE_AFTER_DETACH_COUNT.with(|count| count.set(times));
    }

    /// Make `destroy_surface` fail for the next `times` calls, simulating a
    /// backend that could not destroy a surface even after detaching it.
    #[cfg(any(test, feature = "sm-failpoints"))]
    #[doc(hidden)]
    pub fn fail_destroy_surface_for_testing(&self, times: u32) {
        FAIL_DESTROY_SURFACE_COUNT.with(|count| count.set(times));
    }

    /// Make `bind_surface_to_context` fail for the next `times` calls without
    /// changing the context framebuffer.
    #[cfg(any(test, feature = "sm-failpoints"))]
    #[doc(hidden)]
    pub fn fail_bind_surface_for_testing(&self, times: u32) {
        FAIL_BIND_SURFACE_COUNT.with(|count| count.set(times));
    }

    /// Fail the next `times` direct `make_context_current` calls without
    /// affecting the internal temporary make-current path.
    #[cfg(any(test, feature = "sm-failpoints"))]
    #[doc(hidden)]
    pub fn fail_make_context_current_call_for_testing(&self, times: u32) {
        FAIL_MAKE_CONTEXT_CURRENT_CALL_COUNT.with(|count| count.set(times));
    }

    /// Reset all make-current and surface failpoint counters on this thread.
    #[cfg(any(test, feature = "sm-failpoints"))]
    #[doc(hidden)]
    pub fn clear_make_current_failpoints_for_testing(&self) {
        FAIL_MAKE_CURRENT_STATE.with(|state| state.set((0, 0)));
        FAIL_DESTROY_SURFACE_MAKE_CURRENT_COUNT.with(|count| count.set(0));
        FAIL_UNBIND_SURFACE_MAKE_CURRENT_COUNT.with(|count| count.set(0));
        FAIL_UNBIND_SURFACE_AFTER_DETACH_COUNT.with(|count| count.set(0));
        FAIL_DESTROY_SURFACE_COUNT.with(|count| count.set(0));
        FAIL_BIND_SURFACE_COUNT.with(|count| count.set(0));
        FAIL_MAKE_CONTEXT_CURRENT_CALL_COUNT.with(|count| count.set(0));
    }

    /// Attaches a surface to a context for rendering.
    ///
    /// This function takes ownership of the surface. The surface must have been created with this
    /// context, or an `IncompatibleSurface` error is returned.
    ///
    /// If this function is called with a surface already bound, a `SurfaceAlreadyBound` error is
    /// returned. To avoid this error, first unbind the existing surface with
    /// `unbind_surface_from_context`.
    ///
    /// If an error is returned, the surface is returned alongside it.
    pub fn bind_surface_to_context(
        &self,
        context: &mut Context,
        new_surface: Surface,
    ) -> Result<(), (Error, Surface)> {
        match context.framebuffer {
            Framebuffer::External(_) => return Err((Error::ExternalRenderTarget, new_surface)),
            Framebuffer::Surface(_) => return Err((Error::SurfaceAlreadyBound, new_surface)),
            Framebuffer::None => {}
        }

        if new_surface.context_id != context.id {
            return Err((Error::IncompatibleSurface, new_surface));
        }

        #[cfg(any(test, feature = "sm-failpoints"))]
        let fail = FAIL_BIND_SURFACE_COUNT.with(|count| {
            let remaining = count.get();
            if remaining > 0 {
                count.set(remaining - 1);
                true
            } else {
                false
            }
        });
        #[cfg(any(test, feature = "sm-failpoints"))]
        if fail {
            return Err((Error::Failed, new_surface));
        }

        context.framebuffer = Framebuffer::Surface(new_surface);
        Ok(())
    }

    /// Removes and returns any attached surface from this context.
    ///
    /// Any pending OpenGL commands targeting this surface will be automatically flushed, so the
    /// surface is safe to read from immediately when this function returns.
    pub fn unbind_surface_from_context(
        &self,
        context: &mut Context,
    ) -> Result<Option<Surface>, Error> {
        match context.framebuffer {
            Framebuffer::External(_) => return Err(Error::ExternalRenderTarget),
            Framebuffer::None => return Ok(None),
            Framebuffer::Surface(_) => {}
        }

        // Make the context current before detaching the surface. If this fails,
        // the surface stays attached to the context and is not dropped without
        // `destroy_surface` (which would panic).
        #[cfg(any(test, feature = "sm-failpoints"))]
        let fail_make_current = FAIL_UNBIND_SURFACE_MAKE_CURRENT_COUNT.with(|count| {
            let remaining = count.get();
            if remaining > 0 {
                count.set(remaining - 1);
                true
            } else {
                false
            }
        });
        #[cfg(any(test, feature = "sm-failpoints"))]
        let make_current_result = if fail_make_current {
            Err(Error::MakeCurrentFailed(WindowingApiError::Failed))
        } else {
            self.temporarily_make_context_current(context)
        };
        #[cfg(not(any(test, feature = "sm-failpoints")))]
        let make_current_result = self.temporarily_make_context_current(context);
        let _guard = make_current_result?;
        let gl = context.gl.clone();
        // Make sure all changes are synchronized. Apple requires this.
        //
        // TODO(pcwalton): Use `glClientWaitSync` instead to avoid starving the window
        // server.
        unsafe {
            gl.flush();
        }

        let Framebuffer::Surface(surface) =
            mem::replace(&mut context.framebuffer, Framebuffer::None)
        else {
            unreachable!()
        };

        #[cfg(any(test, feature = "sm-failpoints"))]
        let fail_after_detach = FAIL_UNBIND_SURFACE_AFTER_DETACH_COUNT.with(|count| {
            let remaining = count.get();
            if remaining > 0 {
                count.set(remaining - 1);
                true
            } else {
                false
            }
        });
        #[cfg(any(test, feature = "sm-failpoints"))]
        if fail_after_detach {
            mem::forget(surface);
            return Err(Error::Failed);
        }

        if let Some(framebuffer) = surface.framebuffer_object {
            gl_utils::unbind_framebuffer_if_necessary(&gl, framebuffer);
        }
        Ok(Some(surface))
    }

    /// Displays the contents of the currently bound surface to the screen, if
    /// it is a widget surface.
    ///
    /// Widget surfaces are internally double-buffered, so changes to them don't
    /// show up in their associated widgets until this method is called.
    pub fn present_bound_surface(&self, context: &mut Context) -> Result<(), Error> {
        if !matches!(context.framebuffer, Framebuffer::Surface(_)) {
            return Ok(());
        }

        // GL object names and CGLTexImageIOSurface2D are local to the current
        // context, so make the owning context current before flushing or
        // rebinding the IOSurface.
        let _guard = self.temporarily_make_context_current(context)?;
        let Framebuffer::Surface(surface) = &mut context.framebuffer else {
            return Ok(());
        };
        // Presenting the surface is not a GL operation on macOS, it's just
        // CoreAnimation and IOSurface management. This means that it will
        // leave any unprocessed OpenGL commands in the pipeline. Flushing
        // here ensures that doesn't happen.
        unsafe { context.gl.flush() };

        self.0.present_surface(&mut surface.system_surface)?;
        surface.bind_to_texture(&context.gl);
        Ok(())
    }

    /// If the currently bound surface is a widget surface, resize it,
    pub fn resize_bound_surface(
        &self,
        context: &mut Context,
        size: Size2D<i32>,
    ) -> Result<(), Error> {
        match context.framebuffer {
            Framebuffer::External(_) => return Err(Error::ExternalRenderTarget),
            Framebuffer::None => return Err(Error::Failed),
            Framebuffer::Surface(_) => {}
        }

        let _guard = self.temporarily_make_context_current(context)?;
        let context_descriptor = self.context_descriptor(context);
        let context_attributes = self.context_descriptor_attributes(&context_descriptor);
        let gl = context.gl.clone();
        match &mut context.framebuffer {
            Framebuffer::Surface(surface) => self.resize_inner(surface, size, &gl, context_attributes),
            _ => unreachable!(),
        }
    }

    /// Returns the attributes that the context descriptor was created with.
    pub fn context_descriptor_attributes(
        &self,
        context_descriptor: &ContextDescriptor,
    ) -> ContextAttributes {
        unsafe {
            let alpha_size = get_pixel_format_attribute(context_descriptor, kCGLPFAAlphaSize);
            let depth_size = get_pixel_format_attribute(context_descriptor, kCGLPFADepthSize);
            let stencil_size = get_pixel_format_attribute(context_descriptor, kCGLPFAStencilSize);
            let gl_profile = get_pixel_format_attribute(context_descriptor, kCGLPFAOpenGLProfile);

            let mut attribute_flags = ContextAttributeFlags::empty();
            attribute_flags.set(ContextAttributeFlags::ALPHA, alpha_size != 0);
            attribute_flags.set(ContextAttributeFlags::DEPTH, depth_size != 0);
            attribute_flags.set(ContextAttributeFlags::STENCIL, stencil_size != 0);

            let mut version = GLVersion::new(
                ((gl_profile >> 12) & 0xf) as u8,
                ((gl_profile >> 8) & 0xf) as u8,
            );
            if version.major <= 2 {
                version.major = 2;
                version.minor = 1;
                attribute_flags.insert(ContextAttributeFlags::COMPATIBILITY_PROFILE);
            }

            return ContextAttributes {
                flags: attribute_flags,
                version,
            };
        }

        unsafe fn get_pixel_format_attribute(
            context_descriptor: &ContextDescriptor,
            attribute: CGLPixelFormatAttribute,
        ) -> i32 {
            let mut value = 0;
            let err = CGLDescribePixelFormat(
                context_descriptor.cgl_pixel_format,
                0,
                attribute,
                &mut value,
            );
            debug_assert_eq!(err, kCGLNoError);
            value
        }
    }

    /// Fetches the address of an OpenGL function associated with this context.
    ///
    /// OpenGL functions are local to a context. You should not use OpenGL functions on one context
    /// with any other context.
    ///
    /// This method is typically used with a function like `gl::load_with()` from the `gl` crate to
    /// load OpenGL function pointers.
    #[inline]
    pub fn get_proc_address(&self, _: &Context, symbol_name: &str) -> *const c_void {
        get_proc_address(symbol_name)
    }

    /// Returns various information about the surface attached to a context.
    ///
    /// This includes, most notably, the OpenGL framebuffer object needed to render to the surface.
    pub fn context_surface_info(&self, context: &Context) -> Result<Option<SurfaceInfo>, Error> {
        match context.framebuffer {
            Framebuffer::None => Ok(None),
            Framebuffer::External(_) => Err(Error::ExternalRenderTarget),
            Framebuffer::Surface(ref surface) => Ok(Some(self.surface_info(surface))),
        }
    }

    /// Returns a unique ID representing a context.
    ///
    /// This ID is unique to all currently-allocated contexts. If you destroy a context and create
    /// a new one, the new context might have the same ID as the destroyed one.
    #[inline]
    pub fn context_id(&self, context: &Context) -> ContextID {
        context.id
    }

    /// Given a context, returns its underlying CGL context object.
    ///
    /// The reference count on that context is incremented via `CGLRetainContext()` before
    /// returning.
    #[inline]
    pub fn native_context(&self, context: &Context) -> NativeContext {
        unsafe { NativeContext(CGLRetainContext(context.cgl_context)) }
    }

    /// Creates either a generic or a widget surface, depending on the supplied surface type.
    ///
    /// Only the given context may ever render to the surface, but generic surfaces can be wrapped
    /// up in a `SurfaceTexture` for reading by other contexts.
    pub fn create_surface(
        &self,
        context: &Context,
        access: SurfaceAccess,
        surface_type: SurfaceType<NativeWidget>,
    ) -> Result<Surface, Error> {
        let mut system_surface = self.0.create_surface(access, surface_type)?;
        self.0.set_surface_flipped(&mut system_surface, true);

        let _guard = match self.temporarily_make_context_current(context) {
            Ok(guard) => guard,
            Err(error) => {
                let _ = self.0.destroy_surface(&mut system_surface);
                return Err(error);
            },
        };
        let gl = &context.gl;
        unsafe {
            let texture_object =
                self.bind_to_gl_texture(gl, &system_surface.io_surface, &system_surface.size);

            let framebuffer_object = gl.create_framebuffer().unwrap();
            let _guard =
                self.temporarily_bind_framebuffer(context.gl.clone(), Some(framebuffer_object));

            gl.framebuffer_texture_2d(
                gl::FRAMEBUFFER,
                gl::COLOR_ATTACHMENT0,
                SURFACE_GL_TEXTURE_TARGET,
                Some(texture_object),
                0,
            );

            let context_descriptor = self.context_descriptor(context);
            let context_attributes = self.context_descriptor_attributes(&context_descriptor);

            let mut renderbuffers =
                Renderbuffers::new(gl, &system_surface.size, &context_attributes);
            renderbuffers.bind_to_current_framebuffer(gl);

            if gl.get_error() != gl::NO_ERROR
                || gl.check_framebuffer_status(gl::FRAMEBUFFER) != gl::FRAMEBUFFER_COMPLETE
            {
                // On macos, surface creation can fail silently (e.g. due to OOM) and AFAICT
                // the way to tell that it has failed is to look at the framebuffer status
                // while the surface is attached.
                renderbuffers.destroy(gl);
                gl.delete_framebuffer(framebuffer_object);
                gl.delete_texture(texture_object);
                let _ = self.0.destroy_surface(&mut system_surface);
                // TODO: convert the GL error into a surfman error?
                return Err(Error::SurfaceCreationFailed(WindowingApiError::Failed));
            }

            Ok(Surface {
                system_surface,
                context_id: context.id,
                framebuffer_object: Some(framebuffer_object),
                texture_object: Some(texture_object),
                renderbuffers,
            })
        }
    }

    /// Creates a surface texture from an existing generic surface for use with the given context.
    ///
    /// The surface texture is local to the supplied context and takes ownership of the surface.
    /// Destroying the surface texture allows you to retrieve the surface again.
    ///
    /// *The supplied context does not have to be the same context that the surface is associated
    /// with.* This allows you to render to a surface in one context and sample from that surface
    /// in another context.
    ///
    /// Calling this method on a widget surface returns a `WidgetAttached` error.
    pub fn create_surface_texture(
        &self,
        context: &mut Context,
        surface: Surface,
    ) -> Result<SurfaceTexture, (Error, Surface)> {
        if surface.system_surface.view_info.is_some() {
            return Err((Error::WidgetAttached, surface));
        }

        let _guard = match self.temporarily_make_context_current(context) {
            Ok(guard) => guard,
            Err(error) => return Err((error, surface)),
        };

        let texture_object = self.bind_to_gl_texture(
            &context.gl,
            &surface.system_surface.io_surface,
            &surface.system_surface.size,
        );
        Ok(SurfaceTexture {
            surface,
            context_id: context.id,
            texture_object: Some(texture_object),
            phantom: PhantomData,
        })
    }

    fn bind_to_gl_texture(
        &self,
        gl: &Gl,
        io_surface: &IOSurfaceRef,
        size: &Size2D<i32>,
    ) -> Texture {
        unsafe {
            let texture = gl.create_texture().unwrap();

            gl.bind_texture(gl::TEXTURE_RECTANGLE, Some(texture));
            surface_bind_to_gl_texture(io_surface, size.width, size.height, true);

            gl.tex_parameter_i32(
                gl::TEXTURE_RECTANGLE,
                gl::TEXTURE_MAG_FILTER,
                gl::NEAREST as _,
            );
            gl.tex_parameter_i32(
                gl::TEXTURE_RECTANGLE,
                gl::TEXTURE_MIN_FILTER,
                gl::NEAREST as _,
            );
            gl.tex_parameter_i32(
                gl::TEXTURE_RECTANGLE,
                gl::TEXTURE_WRAP_S,
                gl::CLAMP_TO_EDGE as _,
            );
            gl.tex_parameter_i32(
                gl::TEXTURE_RECTANGLE,
                gl::TEXTURE_WRAP_T,
                gl::CLAMP_TO_EDGE as _,
            );

            gl.bind_texture(gl::TEXTURE_RECTANGLE, None);

            debug_assert_eq!(gl.get_error(), gl::NO_ERROR);

            texture
        }
    }

    /// Destroys a surface.
    ///
    /// The supplied context must be the context the surface is associated with, or this returns
    /// an `IncompatibleSurface` error.
    ///
    /// You must explicitly call this method to dispose of a surface. Otherwise, a panic occurs in
    /// the `drop` method.
    pub fn destroy_surface(
        &self,
        context: &mut Context,
        surface: &mut Surface,
    ) -> Result<(), Error> {
        if context.id != surface.context_id {
            return Err(Error::IncompatibleSurface);
        }

        #[cfg(any(test, feature = "sm-failpoints"))]
        let fail = FAIL_DESTROY_SURFACE_COUNT.with(|count| {
            let remaining = count.get();
            if remaining > 0 {
                count.set(remaining - 1);
                true
            } else {
                false
            }
        });
        #[cfg(any(test, feature = "sm-failpoints"))]
        if fail {
            return Err(Error::Failed);
        }

        // Make the owning context current before deleting GL objects; otherwise
        // their names would be looked up in whichever context happens to be
        // current on this thread (for example a SoftwareRenderingContext).
        // If switching fails, clear the ownership state without issuing GL
        // calls (leaking the GL names until context destruction) and still
        // destroy the native surface below so dropping it does not panic.
        #[cfg(any(test, feature = "sm-failpoints"))]
        let fail_make_current = FAIL_DESTROY_SURFACE_MAKE_CURRENT_COUNT.with(|count| {
            let remaining = count.get();
            if remaining > 0 {
                count.set(remaining - 1);
                true
            } else {
                false
            }
        });
        #[cfg(any(test, feature = "sm-failpoints"))]
        let make_current_result = if fail_make_current {
            Err(Error::MakeCurrentFailed(WindowingApiError::Failed))
        } else {
            self.temporarily_make_context_current(context)
        };
        #[cfg(not(any(test, feature = "sm-failpoints")))]
        let make_current_result = self.temporarily_make_context_current(context);
        match make_current_result {
            Ok(_guard) => {
                let gl = &context.gl;
                unsafe {
                    if let Some(fbo) = surface.framebuffer_object.take() {
                        gl_utils::destroy_framebuffer(gl, fbo);
                    }

                    surface.renderbuffers.destroy(gl);
                    if let Some(texture) = surface.texture_object.take() {
                        gl.delete_texture(texture);
                    }
                }
            },
            Err(error) => {
                warn!(
                    "Could not make context current before destroying surface: {error:?}; leaking GL objects until context destruction"
                );
                surface.framebuffer_object = None;
                surface.texture_object = None;
                surface.renderbuffers.discard_without_gl();
            },
        }

        self.0.destroy_surface(&mut surface.system_surface)
    }

    /// Destroys a surface texture and returns the underlying surface.
    ///
    /// The supplied context must be the same context the surface texture was created with, or an
    /// `IncompatibleSurfaceTexture` error is returned.
    ///
    /// All surface textures must be explicitly destroyed with this function, or a panic will
    /// occur.
    pub fn destroy_surface_texture(
        &self,
        context: &mut Context,
        mut surface_texture: SurfaceTexture,
    ) -> Result<Surface, (Error, SurfaceTexture)> {
        if context.id != surface_texture.context_id {
            return Err((Error::IncompatibleSurfaceTexture, surface_texture));
        }

        match self.temporarily_make_context_current(context) {
            Ok(_guard) => {
                if let Some(texture) = surface_texture.texture_object.take() {
                    unsafe {
                        context.gl.delete_texture(texture);
                    }
                }
            },
            Err(error) => {
                warn!(
                    "Could not make context current before destroying surface texture: {error:?}; leaking texture object"
                );
                surface_texture.texture_object = None;
            },
        }

        Ok(surface_texture.surface)
    }

    /// Returns the OpenGL texture object containing the contents of this surface.
    ///
    /// It is only legal to read from, not write to, this texture object.
    #[inline]
    pub fn surface_texture_object(&self, surface_texture: &SurfaceTexture) -> Option<Texture> {
        surface_texture.texture_object
    }

    /// Returns the OpenGL texture target needed to read from this surface texture.
    ///
    /// This will be `GL_TEXTURE_2D` or `GL_TEXTURE_RECTANGLE`, depending on platform.
    #[inline]
    pub fn surface_gl_texture_target(&self) -> u32 {
        SURFACE_GL_TEXTURE_TARGET
    }

    /// Displays the contents of a widget surface on screen.
    ///
    /// Widget surfaces are internally double-buffered, so changes to them don't show up in their
    /// associated widgets until this method is called.
    ///
    /// The supplied context must match the context the surface was created with, or an
    /// `IncompatibleSurface` error is returned.
    pub fn present_surface(&self, context: &Context, surface: &mut Surface) -> Result<(), Error> {
        if context.id != surface.context_id {
            return Err(Error::IncompatibleSurface);
        }

        let _guard = self.temporarily_make_context_current(context)?;
        self.0.present_surface(&mut surface.system_surface)?;
        surface.bind_to_texture(&context.gl);
        Ok(())
    }

    /// Resizes a widget surface.
    pub fn resize_surface(
        &self,
        context: &Context,
        surface: &mut Surface,
        size: Size2D<i32>,
    ) -> Result<(), Error> {
        if context.id != surface.context_id {
            return Err(Error::IncompatibleSurface);
        }

        let _guard = self.temporarily_make_context_current(context)?;
        let context_descriptor = self.context_descriptor(context);
        let context_attributes = self.context_descriptor_attributes(&context_descriptor);
        self.resize_inner(surface, size, &context.gl, context_attributes)
    }

    pub(crate) fn resize_inner(
        &self,
        surface: &mut Surface,
        size: Size2D<i32>,
        gl: &Rc<gl::Context>,
        context_attributes: ContextAttributes,
    ) -> Result<(), Error> {
        let _guard = self.temporarily_bind_framebuffer(gl.clone(), surface.framebuffer_object);

        self.0.resize_surface(&mut surface.system_surface, size)?;

        unsafe {
            // Recreate the GL texture and bind it to the FBO
            let texture_object =
                self.bind_to_gl_texture(gl, &surface.system_surface.io_surface, &size);
            gl.framebuffer_texture_2d(
                gl::FRAMEBUFFER,
                gl::COLOR_ATTACHMENT0,
                SURFACE_GL_TEXTURE_TARGET,
                Some(texture_object),
                0,
            );

            // Recreate the GL renderbuffers and bind them to the FBO
            let renderbuffers = Renderbuffers::new(gl, &size, &context_attributes);
            renderbuffers.bind_to_current_framebuffer(gl);

            if let Some(texture) = surface.texture_object {
                gl.delete_texture(texture);
            }
            surface.renderbuffers.destroy(gl);

            surface.texture_object = Some(texture_object);
            surface.renderbuffers = renderbuffers;

            debug_assert_eq!(
                (gl.get_error(), gl.check_framebuffer_status(gl::FRAMEBUFFER)),
                (gl::NO_ERROR, gl::FRAMEBUFFER_COMPLETE),
            );
        }

        Ok(())
    }

    fn temporarily_bind_framebuffer(
        &self,
        gl: Rc<Gl>,
        new_framebuffer: Option<glow::Framebuffer>,
    ) -> FramebufferGuard {
        unsafe {
            let current_draw_framebuffer =
                gl.get_parameter_framebuffer(gl::DRAW_FRAMEBUFFER_BINDING);
            let current_read_framebuffer =
                gl.get_parameter_framebuffer(gl::READ_FRAMEBUFFER_BINDING);
            gl.bind_framebuffer(gl::FRAMEBUFFER, new_framebuffer);
            FramebufferGuard {
                gl,
                draw: current_draw_framebuffer,
                read: current_read_framebuffer,
            }
        }
    }

    /// Returns various information about the surface, including the framebuffer object needed to
    /// render to this surface.
    ///
    /// Before rendering to a surface attached to a context, you must call `glBindFramebuffer()`
    /// on the framebuffer object returned by this function. This framebuffer object may or not be
    /// 0, the default framebuffer, depending on platform.
    #[inline]
    pub fn surface_info(&self, surface: &Surface) -> SurfaceInfo {
        let system_surface_info = self.0.surface_info(&surface.system_surface);
        SurfaceInfo {
            size: system_surface_info.size,
            id: system_surface_info.id,
            context_id: surface.context_id,
            framebuffer_object: surface.framebuffer_object,
        }
    }

    /// Returns the native `IOSurface` corresponding to this surface.
    ///
    /// The reference count is increased on the `IOSurface` before returning.
    #[inline]
    pub fn native_surface(&self, surface: &Surface) -> NativeSurface {
        self.0.native_surface(&surface.system_surface)
    }
}

fn make_cgl_context_current(cgl_context: CGLContextObj) -> Result<(), Error> {
    unsafe {
        let err = CGLSetCurrentContext(cgl_context);
        if err != kCGLNoError {
            return Err(Error::MakeCurrentFailed(err.to_windowing_api_error()));
        }
        Ok(())
    }
}

fn get_proc_address(symbol_name: &str) -> *const c_void {
    OPENGL_FRAMEWORK.with(|framework| {
        let symbol_name = CFString::from_str(symbol_name);
        framework.function_pointer_for_name(Some(&symbol_name))
    })
}

#[must_use]
struct FramebufferGuard {
    gl: Rc<Gl>,
    draw: Option<glow::Framebuffer>,
    read: Option<glow::Framebuffer>,
}

impl Drop for FramebufferGuard {
    fn drop(&mut self) {
        unsafe {
            self.gl.bind_framebuffer(gl::READ_FRAMEBUFFER, self.read);
            self.gl.bind_framebuffer(gl::DRAW_FRAMEBUFFER, self.draw);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cgl::connection::Connection;
    use crate::cgl::context::Context;
    use crate::renderbuffers::Renderbuffers;
    use euclid::default::Size2D;
    use glow::HasContext;

    fn create_software_device() -> Device {
        let connection = Connection::new().expect("Failed to create CGL connection");
        let adapter = connection
            .create_software_adapter()
            .expect("Failed to create software adapter");
        connection
            .create_device(&adapter)
            .expect("Failed to create software device")
    }

    fn create_context(device: &Device, flags: ContextAttributeFlags) -> Context {
        let descriptor = device
            .create_context_descriptor(&ContextAttributes {
                version: GLVersion::new(3, 0),
                flags,
            })
            .expect("Failed to create context descriptor");
        device
            .create_context(&descriptor, None)
            .expect("Failed to create context")
    }

    fn create_surface(device: &Device, context: &Context) -> Surface {
        device
            .create_surface(
                context,
                SurfaceAccess::GPUOnly,
                SurfaceType::Generic {
                    size: Size2D::new(16, 16),
                },
            )
            .expect("Failed to create surface")
    }

    #[test]
    fn destroy_surface_removes_own_gl_objects() {
        let device = create_software_device();
        let flags = ContextAttributeFlags::ALPHA
            | ContextAttributeFlags::DEPTH
            | ContextAttributeFlags::STENCIL;
        let mut context = create_context(&device, flags);
        device
            .make_context_current(&context)
            .expect("Failed to make context current");
        let mut surface = create_surface(&device, &context);
        let gl = context.gl.clone();
        let framebuffer = surface
            .framebuffer_object
            .expect("Surface should have a framebuffer");
        let texture = surface
            .texture_object
            .expect("Surface should have a texture");
        let renderbuffer = match &surface.renderbuffers {
            Renderbuffers::CombinedDepthStencil(Some(renderbuffer)) => *renderbuffer,
            _ => panic!("Context with DEPTH|STENCIL should have a combined renderbuffer"),
        };
        unsafe {
            assert!(gl.is_framebuffer(framebuffer));
            assert!(gl.is_texture(texture));
            assert!(gl.is_renderbuffer(renderbuffer));
        }

        device
            .destroy_surface(&mut context, &mut surface)
            .expect("Failed to destroy surface");
        unsafe {
            assert!(!gl.is_framebuffer(framebuffer));
            assert!(!gl.is_texture(texture));
            assert!(!gl.is_renderbuffer(renderbuffer));
        }

        device
            .destroy_context(&mut context)
            .expect("Failed to destroy context");
    }

    #[test]
    fn destroy_surface_fallback_clears_state_without_gl_calls() {
        let device = create_software_device();
        device.clear_make_current_failpoints_for_testing();
        let flags = ContextAttributeFlags::DEPTH | ContextAttributeFlags::STENCIL;
        let mut context = create_context(&device, flags);
        device
            .make_context_current(&context)
            .expect("Failed to make context current");
        let mut surface = create_surface(&device, &context);
        assert!(surface.framebuffer_object.is_some());
        assert!(surface.texture_object.is_some());
        assert!(matches!(
            &surface.renderbuffers,
            Renderbuffers::CombinedDepthStencil(Some(_))
        ));

        device.fail_destroy_surface_make_current_for_testing(1);
        device
            .destroy_surface(&mut context, &mut surface)
            .expect("Fallback destroy should succeed");
        assert!(surface.framebuffer_object.is_none());
        assert!(surface.texture_object.is_none());
        assert!(matches!(
            &surface.renderbuffers,
            Renderbuffers::CombinedDepthStencil(None)
        ));
        assert!(surface.system_surface.destroyed);
        drop(surface);

        // Simulate a failed create_surface_texture followed by the cleanup
        // performed by RenderingContext::create_texture when make-current keeps
        // failing: the returned surface must not panic in Surface::drop.
        let surface = create_surface(&device, &context);
        device.fail_make_context_current_for_testing(1);
        device.fail_destroy_surface_make_current_for_testing(1);
        let (error, surface) = device
            .create_surface_texture(&mut context, surface)
            .expect_err("Surface texture creation should fail");
        assert!(matches!(error, Error::MakeCurrentFailed(_)));
        let mut surface = surface;
        device
            .destroy_surface(&mut context, &mut surface)
            .expect("Fallback destroy should succeed");
        drop(surface);

        device.clear_make_current_failpoints_for_testing();
        device
            .destroy_context(&mut context)
            .expect("Failed to destroy context");
    }

    #[test]
    fn destroy_surface_texture_checks_owner_and_uses_own_context() {
        let device = create_software_device();
        device.clear_make_current_failpoints_for_testing();
        let mut context = create_context(&device, ContextAttributeFlags::empty());
        let mut second_context = create_context(&device, ContextAttributeFlags::empty());

        // Successful destruction from a foreign current context must switch to
        // the texture's owning context before deleting the GL texture.
        let surface = create_surface(&device, &context);
        let texture = device
            .create_surface_texture(&mut second_context, surface)
            .expect("Failed to create surface texture");
        let texture_name = device
            .surface_texture_object(&texture)
            .expect("Surface texture should have a GL texture");
        device
            .make_context_current(&context)
            .expect("Failed to make first context current");
        let surface = device
            .destroy_surface_texture(&mut second_context, texture)
            .expect("Failed to destroy surface texture");
        device
            .make_context_current(&second_context)
            .expect("Failed to make second context current");
        assert!(!unsafe { second_context.gl.is_texture(texture_name) });
        let mut surface = surface;
        device
            .destroy_surface(&mut context, &mut surface)
            .expect("Failed to destroy surface");

        // Wrong owning context returns the texture untouched; a subsequent
        // make-current failure must not panic or drop the underlying surface.
        let surface = create_surface(&device, &context);
        let texture = device
            .create_surface_texture(&mut second_context, surface)
            .expect("Failed to create surface texture");
        let (error, texture) = device
            .destroy_surface_texture(&mut context, texture)
            .expect_err("Wrong context must be rejected");
        assert!(matches!(error, Error::IncompatibleSurfaceTexture));
        assert!(device.surface_texture_object(&texture).is_some());
        device.fail_make_context_current_for_testing(1);
        let surface = device
            .destroy_surface_texture(&mut second_context, texture)
            .expect("Fallback destruction should return the surface");
        device.clear_make_current_failpoints_for_testing();
        let mut surface = surface;
        device
            .destroy_surface(&mut context, &mut surface)
            .expect("Failed to destroy surface");

        device
            .destroy_context(&mut second_context)
            .expect("Failed to destroy second context");
        device
            .destroy_context(&mut context)
            .expect("Failed to destroy context");
    }

    #[test]
    fn clear_surface_detached_restores_state_and_surfaces_on_error() {
        use crate::chains::{SwapChains, SwapChainsAPI};

        let device = create_software_device();
        device.clear_make_current_failpoints_for_testing();
        let mut context = create_context(&device, ContextAttributeFlags::empty());
        let chains = SwapChains::<u32, Device>::new();
        chains
            .create_detached_swap_chain(
                1,
                Size2D::new(16, 16),
                &device,
                &mut context,
                SurfaceAccess::GPUOnly,
            )
            .expect("Failed to create detached swap chain");

        let attached_surface = create_surface(&device, &context);
        device
            .bind_surface_to_context(&mut context, attached_surface)
            .map_err(|(error, _)| error)
            .expect("Failed to bind context surface");
        device
            .make_context_current(&context)
            .expect("Failed to make context current");
        let attached_id = device
            .context_surface_info(&context)
            .expect("Failed to query context surface")
            .expect("Context surface must be present")
            .id;
        let gl = context.gl.clone();
        let chain = chains.get(1).expect("Detached swap chain must exist");

        unsafe {
            gl.enable(gl::SCISSOR_TEST);
            gl.stencil_mask_separate(gl::FRONT, 0x0F);
            gl.stencil_mask_separate(gl::BACK, 0xF0);
        }
        device.fail_unbind_surface_make_current_for_testing(1);
        let error = chain
            .clear_surface(&device, &mut context, gl.as_ref(), [0.0; 4])
            .expect_err("make-current failure must fail clear_surface");
        assert!(matches!(error, Error::MakeCurrentFailed(_)));
        assert!(
            unsafe { gl.is_enabled(gl::SCISSOR_TEST) },
            "clear_surface must restore GL state on error"
        );
        assert_eq!(unsafe { gl.get_parameter_i32(gl::STENCIL_WRITEMASK) }, 0x0F);
        assert_eq!(
            unsafe { gl.get_parameter_i32(gl::STENCIL_BACK_WRITEMASK) },
            0xF0
        );
        assert_eq!(
            device
                .context_surface_info(&context)
                .expect("Failed to query context surface")
                .expect("Context surface must remain attached")
                .id,
            attached_id
        );

        chain
            .clear_surface(&device, &mut context, gl.as_ref(), [0.0; 4])
            .expect("Retry after rollback should succeed");
        assert!(unsafe { gl.is_enabled(gl::SCISSOR_TEST) });
        assert_eq!(unsafe { gl.get_parameter_i32(gl::STENCIL_WRITEMASK) }, 0x0F);
        assert_eq!(
            unsafe { gl.get_parameter_i32(gl::STENCIL_BACK_WRITEMASK) },
            0xF0
        );
        assert_eq!(
            device
                .context_surface_info(&context)
                .expect("Failed to query context surface")
                .expect("Context surface must remain attached")
                .id,
            attached_id
        );
        unsafe {
            gl.disable(gl::SCISSOR_TEST);
            gl.stencil_mask(0xFFFFFFFF);
        }
        device.clear_make_current_failpoints_for_testing();
        chains
            .destroy(1, &device, &mut context)
            .expect("Failed to destroy detached swap chain");
        device
            .destroy_context(&mut context)
            .expect("Failed to destroy context");
    }

    #[test]
    fn destroy_with_wrong_context_preserves_swap_chain_and_destroys_cleanly() {
        use crate::chains::{PreserveBuffer, SwapChains, SwapChainsAPI};

        let device = create_software_device();
        device.clear_make_current_failpoints_for_testing();
        let mut context = create_context(&device, ContextAttributeFlags::empty());
        let mut wrong_context = create_context(&device, ContextAttributeFlags::empty());
        let chains = SwapChains::<u32, Device>::new();
        chains
            .create_detached_swap_chain(
                1,
                Size2D::new(16, 16),
                &device,
                &mut context,
                SurfaceAccess::GPUOnly,
            )
            .expect("Failed to create detached swap chain");

        let surface = create_surface(&device, &context);
        device
            .bind_surface_to_context(&mut context, surface)
            .map_err(|(error, _)| error)
            .expect("Failed to bind surface for attached swap chain");
        chains
            .create_attached_swap_chain(2, &device, &mut context, SurfaceAccess::GPUOnly)
            .expect("Failed to create attached swap chain");
        let attached = chains.get(2).expect("Attached swap chain must exist");
        attached
            .swap_buffers(&device, &mut context, PreserveBuffer::No)
            .expect("Failed to populate pending surface");

        for id in [1, 2] {
            let error = chains
                .destroy(id, &device, &mut wrong_context)
                .expect_err("Wrong context must be rejected");
            assert!(matches!(error, Error::IncompatibleContext));
            assert!(
                chains.get(id).is_some(),
                "Swap chain must remain registered after wrong-context destroy"
            );
        }

        chains
            .destroy(1, &device, &mut context)
            .expect("Failed to destroy detached swap chain");
        chains
            .destroy(2, &device, &mut context)
            .expect("Failed to destroy attached swap chain");
        device
            .destroy_context(&mut wrong_context)
            .expect("Failed to destroy wrong context");
        device
            .destroy_context(&mut context)
            .expect("Failed to destroy context");
    }

    #[test]
    fn destroy_retains_swap_chain_after_cleanup_error_and_retries() {
        use crate::chains::{SwapChains, SwapChainsAPI};

        let device = create_software_device();
        device.clear_make_current_failpoints_for_testing();
        let mut context = create_context(&device, ContextAttributeFlags::empty());
        let surface = create_surface(&device, &context);
        device
            .bind_surface_to_context(&mut context, surface)
            .map_err(|(error, _)| error)
            .expect("Failed to bind surface");
        device
            .make_context_current(&context)
            .expect("Failed to make context current");
        let chains = SwapChains::<u32, Device>::new();
        chains
            .create_attached_swap_chain(1, &device, &mut context, SurfaceAccess::GPUOnly)
            .expect("Failed to create attached swap chain");

        device.fail_destroy_surface_for_testing(1);
        let error = chains
            .destroy(1, &device, &mut context)
            .expect_err("cleanup failure must fail destroy");
        assert!(matches!(error, Error::Failed));
        assert!(
            chains.get(1).is_some(),
            "failed destroy must retain the swap chain for retry"
        );
        assert!(
            device.context_surface_info(&context).unwrap().is_none(),
            "the failed destroy detached the context surface"
        );
        // Creating a new attached chain without a context surface must return an
        // error instead of panicking in SwapChain::create_attached.
        assert!(matches!(
            chains.create_attached_swap_chain(2, &device, &mut context, SurfaceAccess::GPUOnly),
            Err(Error::Failed)
        ));

        chains
            .destroy(1, &device, &mut context)
            .expect("retry after cleanup failure must finish destroying the chain");
        assert!(chains.get(1).is_none());
        assert_eq!(chains.iter(&device, &mut context).count(), 0);
        device
            .destroy_context(&mut context)
            .expect("Failed to destroy context");
    }

    #[test]
    fn destroy_retains_swap_chain_after_unbind_error_and_retries() {
        use crate::chains::{SwapChains, SwapChainsAPI};

        let device = create_software_device();
        device.clear_make_current_failpoints_for_testing();
        let mut context = create_context(&device, ContextAttributeFlags::empty());
        let surface = create_surface(&device, &context);
        device
            .bind_surface_to_context(&mut context, surface)
            .map_err(|(error, _)| error)
            .expect("Failed to bind surface");
        let chains = SwapChains::<u32, Device>::new();
        chains
            .create_attached_swap_chain(1, &device, &mut context, SurfaceAccess::GPUOnly)
            .expect("Failed to create attached swap chain");

        device.fail_unbind_surface_make_current_for_testing(1);
        let error = chains
            .destroy(1, &device, &mut context)
            .expect_err("unbind failure must fail destroy");
        assert!(matches!(error, Error::MakeCurrentFailed(_)));
        assert!(
            chains.get(1).is_some(),
            "failed destroy must retain the swap chain for retry"
        );
        assert!(
            device.context_surface_info(&context).unwrap().is_some(),
            "the context surface must remain attached after a failed unbind"
        );

        chains
            .destroy(1, &device, &mut context)
            .expect("retry after unbind failure must destroy the chain");
        assert!(chains.get(1).is_none());
        assert!(device.context_surface_info(&context).unwrap().is_none());
        device
            .destroy_context(&mut context)
            .expect("Failed to destroy context");
    }

    #[test]
    fn destroy_retries_after_unbind_detaches_before_error() {
        use crate::chains::{SwapChains, SwapChainsAPI};

        let device = create_software_device();
        device.clear_make_current_failpoints_for_testing();
        let mut context = create_context(&device, ContextAttributeFlags::empty());
        let surface = create_surface(&device, &context);
        device
            .bind_surface_to_context(&mut context, surface)
            .map_err(|(error, _)| error)
            .expect("Failed to bind surface");
        let chains = SwapChains::<u32, Device>::new();
        chains
            .create_attached_swap_chain(1, &device, &mut context, SurfaceAccess::GPUOnly)
            .expect("Failed to create attached swap chain");

        device.fail_unbind_surface_after_detach_for_testing(1);
        let error = chains
            .destroy(1, &device, &mut context)
            .expect_err("unbind failure after detach must fail destroy");
        assert!(matches!(error, Error::Failed));
        assert!(
            chains.get(1).is_some(),
            "failed destroy must retain the swap chain for retry"
        );
        assert!(
            device.context_surface_info(&context).unwrap().is_none(),
            "the backend detached the surface before reporting the error"
        );

        chains
            .destroy(1, &device, &mut context)
            .expect("retry must retire the poisoned chain");
        assert!(chains.get(1).is_none());
        assert_eq!(chains.iter(&device, &mut context).count(), 0);

        let replacement = create_surface(&device, &context);
        device
            .bind_surface_to_context(&mut context, replacement)
            .map_err(|(error, _)| error)
            .expect("Failed to bind replacement surface");
        chains
            .create_attached_swap_chain(2, &device, &mut context, SurfaceAccess::GPUOnly)
            .expect("replacement swap chain must be creatable after retry");
        chains
            .destroy(2, &device, &mut context)
            .expect("Failed to destroy replacement swap chain");
        device
            .destroy_context(&mut context)
            .expect("Failed to destroy context");
    }
}
