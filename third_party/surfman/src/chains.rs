/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! An implementation of thread-safe swap chains for the `surfman` surface manager.
//!
//! The role of a swap chain is to allow surfaces to be communicated between contexts,
//! often in different threads. Each swap chain has a *producer* context,
//! responsible for creating and destroying surfaces, and a number of *consumer* contexts,
//! (usually just one) which take surfaces from the swap chain, and return them for recycling.
//!
//! Each swap chain has a *back buffer*, that is the current surface that the producer context may draw to.
//! Each swap chain has a *front buffer*, that is the most recent surface the producer context finished drawing to.
//!
//! The producer may *swap* these buffers when it has finished drawing and has a surface ready to display.
//!
//! The consumer may *take* the front buffer, display it, then *recycle* it.
//!
//! Each producer context has one *attached* swap chain, whose back buffer is the current surface of the context.
//! The producer may change the attached swap chain, attaching a currently unattached swap chain,
//! and detaching the currently attached one.

#![allow(missing_docs)]

use crate::device::Device as DeviceAPI;
use crate::{ContextID, Error, SurfaceAccess, SurfaceInfo, SurfaceType};
use euclid::default::Size2D;
use fnv::{FnvHashMap, FnvHashSet};
use glow as gl;
use glow::Context as Gl;
use glow::HasContext;
use log::{debug, warn};
use std::collections::hash_map::Entry;
use std::fmt::Debug;
use std::hash::Hash;
use std::mem;
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

// The data stored for each swap chain.
struct SwapChainData<Device: DeviceAPI> {
    // The size of the back buffer
    size: Size2D<i32>,
    // The id of the producer context
    context_id: ContextID,
    // The surface access mode for the context.
    surface_access: SurfaceAccess,
    // The back buffer of the swap chain.
    back_buffer: BackBuffer<Device>,
    // Some if the producing context has finished drawing a new front buffer, ready to be displayed.
    pending_surface: Option<Device::Surface>,
    // All of the surfaces that have already been displayed, ready to be recycled.
    recycled_surfaces: Vec<Device::Surface>,
    // Whether cleanup has already consumed the chain's surfaces, possibly with a
    // logged destruction error, so a retry can finish removing the chain.
    destroyed: bool,
}

pub enum PreserveBuffer<'a> {
    Yes(&'a Gl),
    No,
}

enum BackBuffer<Device: DeviceAPI> {
    Attached,
    Detached(Device::Surface),
    TakenAttached,
    TakenDetached,
    Poisoned,
}

fn destroy_surface_or_leak<Device: DeviceAPI>(
    device: &Device,
    context: &mut Device::Context,
    mut surface: Device::Surface,
) -> Result<(), Error> {
    match device.destroy_surface(context, &mut surface) {
        Ok(()) => Ok(()),
        Err(error) => {
            warn!("Failed to destroy surface: {error:?}; leaking it to avoid panicking during drop");
            mem::forget(surface);
            Err(error)
        },
    }
}

/// Restores the GL state saved by `clear_surface` on every exit path, including
/// early errors during rollback, so failed clears do not leak FBO, clear-value,
/// mask, scissor, or rasterizer state into the caller's context.
struct ClearSurfaceStateGuard<'a> {
    gl: &'a Gl,
    draw_fbo: Option<glow::NativeFramebuffer>,
    read_fbo: Option<glow::NativeFramebuffer>,
    clear_color: [f32; 4],
    clear_depth: f32,
    clear_stencil: i32,
    color_mask: [bool; 4],
    depth_mask: bool,
    stencil_front_mask: i32,
    stencil_back_mask: i32,
    scissor_enabled: bool,
    rasterizer_enabled: bool,
}

impl<'a> ClearSurfaceStateGuard<'a> {
    fn new(gl: &'a Gl) -> Self {
        let mut clear_color = [0., 0., 0., 0.];
        let mut clear_depth = [0.];
        let mut clear_stencil = [0];
        let mut stencil_front_mask = [0];
        let mut stencil_back_mask = [0];
        let scissor_enabled = unsafe { gl.is_enabled(gl::SCISSOR_TEST) };
        let rasterizer_enabled = unsafe { gl.is_enabled(gl::RASTERIZER_DISCARD) };
        let (
            draw_fbo,
            read_fbo,
            clear_depth,
            clear_stencil,
            depth_mask,
            stencil_front_mask,
            stencil_back_mask,
            color_mask,
        ) = unsafe {
            let draw_fbo = gl.get_parameter_framebuffer(gl::DRAW_FRAMEBUFFER_BINDING);
            let read_fbo = gl.get_parameter_framebuffer(gl::READ_FRAMEBUFFER_BINDING);
            gl.get_parameter_f32_slice(gl::COLOR_CLEAR_VALUE, &mut clear_color[..]);
            gl.get_parameter_f32_slice(gl::DEPTH_CLEAR_VALUE, &mut clear_depth[..]);
            gl.get_parameter_i32_slice(gl::STENCIL_CLEAR_VALUE, &mut clear_stencil[..]);
            let depth_mask = gl.get_parameter_bool(gl::DEPTH_WRITEMASK);
            gl.get_parameter_i32_slice(gl::STENCIL_WRITEMASK, &mut stencil_front_mask[..]);
            gl.get_parameter_i32_slice(gl::STENCIL_BACK_WRITEMASK, &mut stencil_back_mask[..]);
            let color_mask = gl.get_parameter_bool_array::<4>(gl::COLOR_WRITEMASK);
            (
                draw_fbo,
                read_fbo,
                clear_depth[0],
                clear_stencil[0],
                depth_mask,
                stencil_front_mask[0],
                stencil_back_mask[0],
                color_mask,
            )
        };
        Self {
            gl,
            draw_fbo,
            read_fbo,
            clear_color,
            clear_depth,
            clear_stencil,
            color_mask,
            depth_mask,
            stencil_front_mask,
            stencil_back_mask,
            scissor_enabled,
            rasterizer_enabled,
        }
    }
}

impl Drop for ClearSurfaceStateGuard<'_> {
    fn drop(&mut self) {
        unsafe {
            self.gl.bind_framebuffer(gl::DRAW_FRAMEBUFFER, self.draw_fbo);
            self.gl.bind_framebuffer(gl::READ_FRAMEBUFFER, self.read_fbo);
            self.gl.clear_color(
                self.clear_color[0],
                self.clear_color[1],
                self.clear_color[2],
                self.clear_color[3],
            );
            self.gl.color_mask(
                self.color_mask[0],
                self.color_mask[1],
                self.color_mask[2],
                self.color_mask[3],
            );
            self.gl.clear_depth(self.clear_depth as f64);
            self.gl.clear_stencil(self.clear_stencil);
            self.gl.depth_mask(self.depth_mask);
            self.gl
                .stencil_mask_separate(gl::FRONT, self.stencil_front_mask as _);
            self.gl
                .stencil_mask_separate(gl::BACK, self.stencil_back_mask as _);
            if self.scissor_enabled {
                self.gl.enable(gl::SCISSOR_TEST);
            }
            if self.rasterizer_enabled {
                self.gl.enable(gl::RASTERIZER_DISCARD);
            }
        }
    }
}

impl<Device: DeviceAPI> BackBuffer<Device> {
    fn take_surface(
        &mut self,
        device: &Device,
        context: &mut Device::Context,
    ) -> Result<Device::Surface, Error> {
        if matches!(self, BackBuffer::Attached) {
            // Unbind before changing the state so a failed make-current leaves
            // the back buffer attached and usable for a later retry.
            match device.unbind_surface_from_context(context) {
                Ok(Some(surface)) => {
                    *self = BackBuffer::TakenAttached;
                    return Ok(surface);
                },
                Ok(None) => {
                    // The back buffer claimed to be attached, but the context has
                    // no surface to take. Poison it so destroy can still finish.
                    *self = BackBuffer::Poisoned;
                    return Err(Error::Failed);
                },
                Err(error) => {
                    // Some backends detach the surface before reporting an error.
                    // In that case the attached surface is gone, so poison the
                    // back buffer instead of leaving destroy stuck retrying an
                    // attached/empty mismatch forever.
                    if matches!(device.context_surface_info(context), Ok(None)) {
                        warn!(
                            "Surface unbind failed after detaching; poisoning swap-chain back buffer"
                        );
                        *self = BackBuffer::Poisoned;
                    }
                    return Err(error);
                },
            }
        }

        if matches!(self, BackBuffer::Detached(_)) {
            let BackBuffer::Detached(surface) = mem::replace(self, BackBuffer::TakenDetached)
            else {
                unreachable!();
            };
            return Ok(surface);
        }

        Err(Error::Failed)
    }
    fn take_surface_texture(
        &mut self,
        device: &Device,
        context: &mut Device::Context,
    ) -> Result<Device::SurfaceTexture, Error> {
        let surface = self.take_surface(device, context)?;
        device
            .create_surface_texture(context, surface)
            .map_err(|(err, surface)| {
                let _ = self.replace_surface(device, context, surface);
                err
            })
    }
    fn replace_surface(
        &mut self,
        device: &Device,
        context: &mut Device::Context,
        surface: Device::Surface,
    ) -> Result<(), Error> {
        let new_back_buffer = match self {
            BackBuffer::TakenAttached => {
                if let Err((err, surface)) = device.bind_surface_to_context(context, surface) {
                    debug!("Oh no, destroying surface");
                    // The surface could not be attached, so the swap chain can no
                    // longer provide a usable back buffer until it is recreated.
                    *self = BackBuffer::Poisoned;
                    let _ = destroy_surface_or_leak(device, context, surface);
                    return Err(err);
                }
                BackBuffer::Attached
            }
            BackBuffer::TakenDetached => BackBuffer::Detached(surface),
            _ => return Err(Error::Failed),
        };
        *self = new_back_buffer;
        Ok(())
    }
    fn replace_surface_texture(
        &mut self,
        device: &Device,
        context: &mut Device::Context,
        surface_texture: Device::SurfaceTexture,
    ) -> Result<(), Error> {
        let surface = match device.destroy_surface_texture(context, surface_texture) {
            Ok(surface) => surface,
            Err((err, surface_texture)) => {
                warn!(
                    "Failed to destroy surface texture: {err:?}; leaking it to avoid panicking during drop"
                );
                mem::forget(surface_texture);
                return Err(err);
            },
        };
        self.replace_surface(device, context, surface)
    }
}

impl<Device: DeviceAPI> SwapChainData<Device> {
    // Returns `Ok` if `context` is the producer context for this swap chain.
    fn validate_context(&self, device: &Device, context: &Device::Context) -> Result<(), Error> {
        if self.context_id == device.context_id(context) {
            Ok(())
        } else {
            Err(Error::IncompatibleContext)
        }
    }

    // Swap the back and front buffers.
    // Called by the producer.
    // Returns an error if `context` is not the producer context for this swap chain.
    fn swap_buffers(
        &mut self,
        device: &Device,
        context: &mut Device::Context,
        preserve_buffer: PreserveBuffer<'_>,
    ) -> Result<(), Error> {
        debug!("Swap buffers on context {:?}", self.context_id);
        self.validate_context(device, context)?;

        // Recycle the old front buffer
        if let Some(old_front_buffer) = self.pending_surface.take() {
            let SurfaceInfo { id, size, .. } = device.surface_info(&old_front_buffer);
            debug!(
                "Recycling surface {:?} ({:?}) for context {:?}",
                id, size, self.context_id
            );
            self.recycle_surface(old_front_buffer);
        }

        // Fetch a new back buffer, recycling presented buffers if possible.
        let new_back_buffer = self
            .recycled_surfaces
            .iter()
            .position(|surface| device.surface_info(surface).size == self.size)
            .map(|index| {
                debug!("Recycling surface for context {:?}", self.context_id);
                Ok(self.recycled_surfaces.swap_remove(index))
            })
            .unwrap_or_else(|| {
                debug!(
                    "Creating a new surface ({:?}) for context {:?}",
                    self.size, self.context_id
                );
                let surface_type = SurfaceType::Generic { size: self.size };
                device.create_surface(context, self.surface_access, surface_type)
            })?;

        let back_info = device.surface_info(&new_back_buffer);

        // Swap the buffers
        debug!(
            "Surface {:?} is the new back buffer for context {:?}",
            device.surface_info(&new_back_buffer).id,
            self.context_id
        );
        let new_front_buffer = match self.back_buffer.take_surface(device, context) {
            Ok(surface) => surface,
            Err(error) => {
                let _ = destroy_surface_or_leak(device, context, new_back_buffer);
                return Err(error);
            },
        };
        if let Err(error) = self
            .back_buffer
            .replace_surface(device, context, new_back_buffer)
        {
            let _ = destroy_surface_or_leak(device, context, new_front_buffer);
            return Err(error);
        }

        if let PreserveBuffer::Yes(gl) = preserve_buffer {
            let front_info = device.surface_info(&new_front_buffer);
            unsafe {
                gl.bind_framebuffer(gl::READ_FRAMEBUFFER, front_info.framebuffer_object);
                debug_assert_eq!(gl.get_error(), gl::NO_ERROR);
                gl.bind_framebuffer(gl::DRAW_FRAMEBUFFER, back_info.framebuffer_object);
                debug_assert_eq!(gl.get_error(), gl::NO_ERROR);
                gl.blit_framebuffer(
                    0,
                    0,
                    front_info.size.width,
                    front_info.size.height,
                    0,
                    0,
                    back_info.size.width,
                    back_info.size.height,
                    gl::COLOR_BUFFER_BIT | gl::DEPTH_BUFFER_BIT | gl::STENCIL_BUFFER_BIT,
                    gl::NEAREST,
                );
                debug_assert_eq!(gl.get_error(), gl::NO_ERROR);
            }
        }

        // Update the state
        debug!(
            "Surface {:?} is the new front buffer for context {:?}",
            device.surface_info(&new_front_buffer).id,
            self.context_id
        );
        self.pending_surface = Some(new_front_buffer);
        Ok(())
    }

    // Swap the attached swap chain.
    // Called by the producer.
    // Returns an error if `context` is not the producer context for both swap chains.
    // Returns an error if this swap chain is attached, or the other swap chain is detached.
    fn take_attachment_from(
        &mut self,
        device: &Device,
        context: &mut Device::Context,
        other: &mut SwapChainData<Device>,
    ) -> Result<(), Error> {
        self.validate_context(device, context)?;
        other.validate_context(device, context)?;
        let our_surface = self.back_buffer.take_surface(device, context)?;
        let their_surface = match other.back_buffer.take_surface(device, context) {
            Ok(surface) => surface,
            Err(error) => {
                if let Err(restore_error) =
                    self.back_buffer.replace_surface(device, context, our_surface)
                {
                    warn!(
                        "Failed to restore back buffer after failed attachment swap: {restore_error:?}"
                    );
                }
                return Err(error);
            },
        };
        mem::swap(&mut self.back_buffer, &mut other.back_buffer);
        if let Err(error) = self
            .back_buffer
            .replace_surface(device, context, our_surface)
        {
            if let Err(restore_error) =
                other.back_buffer.replace_surface(device, context, their_surface)
            {
                warn!(
                    "Failed to restore other back buffer after failed attachment swap: {restore_error:?}"
                );
            }
            return Err(error);
        }
        other
            .back_buffer
            .replace_surface(device, context, their_surface)?;
        Ok(())
    }

    // Resize the swap chain.
    // This creates a new back buffer of the appropriate size,
    // and destroys the old one.
    // Called by the producer.
    // Returns an error if `context` is not the producer context for this swap chain.
    // Returns an error if `size` is smaller than (1, 1).
    fn resize(
        &mut self,
        device: &Device,
        context: &mut Device::Context,
        size: Size2D<i32>,
    ) -> Result<(), Error> {
        debug!(
            "Resizing context {:?} to {:?}",
            device.context_id(context),
            size
        );
        self.validate_context(device, context)?;
        if (size.width < 1) || (size.height < 1) {
            return Err(Error::Failed);
        }
        let surface_type = SurfaceType::Generic { size };
        let new_back_buffer = device.create_surface(context, self.surface_access, surface_type)?;
        let old_back_buffer = match self.back_buffer.take_surface(device, context) {
            Ok(surface) => surface,
            Err(error) => {
                let _ = destroy_surface_or_leak(device, context, new_back_buffer);
                return Err(error);
            },
        };
        if let Err(error) = self
            .back_buffer
            .replace_surface(device, context, new_back_buffer)
        {
            let _ = destroy_surface_or_leak(device, context, old_back_buffer);
            return Err(error);
        }
        // The new back buffer is already attached and the swap chain has
        // adopted the new size. Cleanup failures for the replaced surfaces are
        // reported only via the log: returning an error here would make callers
        // abandon framebuffer/WebRender updates even though the resize is live.
        self.size = size;
        if let Err(error) = destroy_surface_or_leak(device, context, old_back_buffer) {
            warn!("Failed to destroy old back buffer after resize: {error:?}");
        }
        let recycled_surfaces: Vec<_> = self.recycled_surfaces.drain(..).collect();
        for surface in recycled_surfaces {
            if let Err(error) = destroy_surface_or_leak(device, context, surface) {
                warn!("Failed to destroy recycled surface after resize: {error:?}");
            }
        }
        Ok(())
    }

    // Get the current size.
    // Called by a consumer.
    fn size(&self) -> Size2D<i32> {
        self.size
    }

    // Take the current back buffer.
    // Called by a producer.
    fn take_surface_texture(
        &mut self,
        device: &Device,
        context: &mut Device::Context,
    ) -> Result<Device::SurfaceTexture, Error> {
        self.validate_context(device, context)?;
        self.back_buffer.take_surface_texture(device, context)
    }

    // Recycle the current back buffer.
    // Called by a producer.
    fn recycle_surface_texture(
        &mut self,
        device: &Device,
        context: &mut Device::Context,
        surface_texture: Device::SurfaceTexture,
    ) -> Result<(), Error> {
        self.validate_context(device, context)?;
        self.back_buffer
            .replace_surface_texture(device, context, surface_texture)
    }

    // Take the current front buffer.
    // Returns the most recent recycled surface if there is no current front buffer.
    // Called by a consumer.
    fn take_surface(&mut self) -> Option<Device::Surface> {
        self.pending_surface
            .take()
            .or_else(|| self.recycled_surfaces.pop())
    }

    // Take the current front buffer.
    // Returns `None` if there is no current front buffer.
    // Called by a consumer.
    fn take_pending_surface(&mut self) -> Option<Device::Surface> {
        self.pending_surface.take()
    }

    // Recycle the current front buffer.
    // Called by a consumer.
    fn recycle_surface(&mut self, surface: Device::Surface) {
        self.recycled_surfaces.push(surface)
    }

    fn rollback_detached_surface_binding(
        &mut self,
        device: &Device,
        context: &mut Device::Context,
        reattach: Option<Device::Surface>,
    ) -> Result<(), Error> {
        let mut reattach = reattach;
        let old_surface = match device.unbind_surface_from_context(context) {
            Ok(Some(old_surface)) => old_surface,
            Ok(None) => {
                warn!("Cleared swap-chain surface was not attached during clear_surface rollback");
                if let Some(reattach_surface) = reattach.take() {
                    if let Err((restore_error, returned_surface)) =
                        device.bind_surface_to_context(context, reattach_surface)
                    {
                        warn!(
                            "Failed to restore previous context surface during clear_surface rollback: {restore_error:?}"
                        );
                        // Do not destroy a surface whose context rollback could
                        // not be confirmed; leaking is safer than double-free.
                        mem::forget(returned_surface);
                    }
                }
                self.back_buffer = BackBuffer::Poisoned;
                return Err(Error::Failed);
            },
            Err(error) => {
                warn!(
                    "Failed to unbind cleared swap-chain surface during clear_surface rollback: {error:?}; marking back buffer attached"
                );
                // The context still owns this swap chain's surface, so it is
                // attached rather than poisoned.
                self.back_buffer = BackBuffer::Attached;
                if let Some(reattach_surface) = reattach.take() {
                    warn!(
                        "Cannot restore previous context surface while the cleared surface remains attached; leaking it"
                    );
                    mem::forget(reattach_surface);
                }
                return Err(error);
            },
        };

        if let Some(reattach_surface) = reattach.take() {
            if let Err((bind_error, returned_surface)) =
                device.bind_surface_to_context(context, reattach_surface)
            {
                warn!(
                    "Failed to restore previous context surface after clear_surface: {bind_error:?}"
                );
                // Confirm the swap-chain rollback before disposing of the
                // surface that failed to reattach.
                if let Err(restore_error) =
                    self.back_buffer.replace_surface(device, context, old_surface)
                {
                    warn!(
                        "Failed to restore swap-chain back buffer after clear_surface: {restore_error:?}; poisoning back buffer"
                    );
                    self.back_buffer = BackBuffer::Poisoned;
                    mem::forget(returned_surface);
                } else {
                    let _ = destroy_surface_or_leak(device, context, returned_surface);
                }
                return Err(bind_error);
            }
        }

        if let Err(restore_error) = self.back_buffer.replace_surface(device, context, old_surface) {
            warn!(
                "Failed to restore swap-chain back buffer after clear_surface: {restore_error:?}; poisoning back buffer"
            );
            self.back_buffer = BackBuffer::Poisoned;
            return Err(restore_error);
        }
        Ok(())
    }

    // Clear the current back buffer.
    // Called by the producer.
    // Returns an error if `context` is not the producer context for this swap chain.
    fn clear_surface(
        &mut self,
        device: &Device,
        context: &mut Device::Context,
        gl: &Gl,
        color: [f32; 4],
    ) -> Result<(), Error> {
        self.validate_context(device, context)?;
        let _gl_state = ClearSurfaceStateGuard::new(gl);

        // Make the back buffer the current surface
        let detached = !self.is_attached();
        let reattach = if !detached {
            None
        } else {
            let surface = self.back_buffer.take_surface(device, context)?;
            let reattach = match device.unbind_surface_from_context(context) {
                Ok(reattach) => reattach,
                Err(error) => {
                    if let Err(restore_error) =
                        self.back_buffer.replace_surface(device, context, surface)
                    {
                        warn!(
                            "Failed to restore detached back buffer after unbind failure: {restore_error:?}; poisoning back buffer"
                        );
                        self.back_buffer = BackBuffer::Poisoned;
                    }
                    return Err(error);
                },
            };
            if let Err((bind_error, returned_surface)) =
                device.bind_surface_to_context(context, surface)
            {
                debug!("Oh no, restoring detached swap-chain surface after bind failure");
                let swap_chain_restored = match self
                    .back_buffer
                    .replace_surface(device, context, returned_surface)
                {
                    Ok(()) => true,
                    Err(restore_error) => {
                        warn!(
                            "Failed to restore detached back buffer after bind failure: {restore_error:?}; poisoning back buffer"
                        );
                        self.back_buffer = BackBuffer::Poisoned;
                        false
                    },
                };
                if let Some(reattach_surface) = reattach {
                    if let Err((restore_err, returned_surface)) =
                        device.bind_surface_to_context(context, reattach_surface)
                    {
                        warn!(
                            "Failed to restore previous surface after clear_surface bind failure: {restore_err:?}"
                        );
                        if swap_chain_restored {
                            let _ = destroy_surface_or_leak(device, context, returned_surface);
                        } else {
                            mem::forget(returned_surface);
                        }
                    } else if let Err(error) = device.make_context_current(context) {
                        warn!("Failed to make restored context current: {error:?}");
                    }
                }
                return Err(bind_error);
            }
            reattach
        };

        // Clear it
        let surface_info = match device.context_surface_info(context) {
            Ok(Some(surface_info)) => surface_info,
            Ok(None) => {
                if detached {
                    if let Err(rollback_error) = self.rollback_detached_surface_binding(
                        device,
                        context,
                        reattach,
                    ) {
                        warn!(
                            "Failed to roll back clear_surface after missing context surface: {rollback_error:?}"
                        );
                    }
                }
                return Err(Error::Failed);
            },
            Err(error) => {
                if detached {
                    if let Err(rollback_error) = self.rollback_detached_surface_binding(
                        device,
                        context,
                        reattach,
                    ) {
                        warn!(
                            "Failed to roll back clear_surface after surface info error: {rollback_error:?}"
                        );
                    }
                }
                return Err(error);
            },
        };
        let fbo = surface_info.framebuffer_object;
        unsafe {
            gl.bind_framebuffer(gl::FRAMEBUFFER, fbo);
            gl.clear_color(color[0], color[1], color[2], color[3]);
            gl.clear_depth(1.);
            gl.clear_stencil(0);
            gl.disable(gl::SCISSOR_TEST);
            gl.disable(gl::RASTERIZER_DISCARD);
            gl.depth_mask(true);
            gl.stencil_mask(0xFFFFFFFF);
            gl.color_mask(true, true, true, true);
            gl.clear(gl::COLOR_BUFFER_BIT | gl::DEPTH_BUFFER_BIT | gl::STENCIL_BUFFER_BIT);
        }

        if detached {
            self.rollback_detached_surface_binding(device, context, reattach)?;
        }

        Ok(())
    }

    /// Is this the attached swap chain?
    fn is_attached(&self) -> bool {
        match self.back_buffer {
            BackBuffer::Attached | BackBuffer::TakenAttached => true,
            BackBuffer::Detached(_) | BackBuffer::TakenDetached | BackBuffer::Poisoned => false,
        }
    }

    // Destroy the swap chain.
    // Called by the producer.
    // Returns an error if `context` is not the producer context for this swap chain.
    fn destroy(&mut self, device: &Device, context: &mut Device::Context) -> Result<(), Error> {
        self.validate_context(device, context)?;
        if self.destroyed {
            return Ok(());
        }

        // Unbind/take the back buffer first. If unbinding fails, leave the
        // pending and recycled surfaces in place so a retry can finish cleanup
        // with the context still attached.
        let back_buffer = match self.back_buffer {
            BackBuffer::Attached | BackBuffer::Detached(_) => match self
                .back_buffer
                .take_surface(device, context)
            {
                Ok(surface) => {
                    self.back_buffer = BackBuffer::Poisoned;
                    self.destroyed = true;
                    Some(surface)
                }
                Err(error) => return Err(error),
            },
            BackBuffer::Poisoned => {
                self.destroyed = true;
                None
            }
            BackBuffer::TakenAttached | BackBuffer::TakenDetached => return Err(Error::Failed),
        };

        let mut first_error = None;
        let pending_surface = self.pending_surface.take();
        let recycled_surfaces: Vec<_> = self.recycled_surfaces.drain(..).collect();
        for surface in pending_surface
            .into_iter()
            .chain(back_buffer)
            .chain(recycled_surfaces)
        {
            if let Err(error) = destroy_surface_or_leak(device, context, surface) {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

/// A thread-safe swap chain.
pub struct SwapChain<Device: DeviceAPI>(Arc<Mutex<SwapChainData<Device>>>);

// We can't derive Clone unfortunately
impl<Device: DeviceAPI> Clone for SwapChain<Device> {
    fn clone(&self) -> Self {
        SwapChain(self.0.clone())
    }
}

impl<Device: DeviceAPI> SwapChain<Device> {
    // Guarantee unique access to the swap chain data
    fn lock(&self) -> MutexGuard<'_, SwapChainData<Device>> {
        self.0.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn context_id(&self) -> ContextID {
        self.lock().context_id
    }

    fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Swap the back and front buffers.
    /// Called by the producer.
    /// Returns an error if `context` is not the producer context for this swap chain.
    pub fn swap_buffers(
        &self,
        device: &Device,
        context: &mut Device::Context,
        preserve_buffer: PreserveBuffer<'_>,
    ) -> Result<(), Error> {
        self.lock().swap_buffers(device, context, preserve_buffer)
    }

    /// Swap the attached swap chain.
    /// Called by the producer.
    /// Returns an error if `context` is not the producer context for both swap chains.
    /// Returns an error if this swap chain is attached, or the other swap chain is detached.
    pub fn take_attachment_from(
        &self,
        device: &Device,
        context: &mut Device::Context,
        other: &SwapChain<Device>,
    ) -> Result<(), Error> {
        self.lock()
            .take_attachment_from(device, context, &mut *other.lock())
    }

    /// Resize the swap chain.
    /// This creates a new back buffer of the appropriate size,
    /// and destroys the old one.
    /// Called by the producer.
    /// Returns an error if `context` is not the producer context for this swap chain.
    pub fn resize(
        &self,
        device: &Device,
        context: &mut Device::Context,
        size: Size2D<i32>,
    ) -> Result<(), Error> {
        self.lock().resize(device, context, size)
    }

    /// Get the current size.
    /// Called by a consumer.
    pub fn size(&self) -> Size2D<i32> {
        self.lock().size()
    }

    /// Take the current back buffer.
    /// Called by a producer.
    pub fn take_surface_texture(
        &self,
        device: &Device,
        context: &mut Device::Context,
    ) -> Result<Device::SurfaceTexture, Error> {
        self.lock().take_surface_texture(device, context)
    }

    /// Recycle the current back buffer.
    /// Called by a producer.
    pub fn recycle_surface_texture(
        &self,
        device: &Device,
        context: &mut Device::Context,
        surface_texture: Device::SurfaceTexture,
    ) -> Result<(), Error> {
        self.lock()
            .recycle_surface_texture(device, context, surface_texture)
    }

    /// Take the current front buffer.
    /// Returns `None` if there is no current front buffer.
    /// Called by a consumer.
    pub fn take_pending_surface(&self) -> Option<Device::Surface> {
        self.lock().take_pending_surface()
    }

    /// Clear the current back buffer.
    /// Called by the producer.
    /// Returns an error if `context` is not the producer context for this swap chain.
    pub fn clear_surface(
        &self,
        device: &Device,
        context: &mut Device::Context,
        gl: &Gl,
        color: [f32; 4],
    ) -> Result<(), Error> {
        self.lock().clear_surface(device, context, gl, color)
    }

    /// Is this the attached swap chain?
    pub fn is_attached(&self) -> bool {
        self.lock().is_attached()
    }

    /// Destroy the swap chain.
    /// Called by the producer.
    /// Returns an error if `context` is not the producer context for this swap chain.
    pub fn destroy(&self, device: &Device, context: &mut Device::Context) -> Result<(), Error> {
        self.lock().destroy(device, context)
    }

    /// Create a new attached swap chain
    pub fn create_attached(
        device: &Device,
        context: &mut Device::Context,
        surface_access: SurfaceAccess,
    ) -> Result<SwapChain<Device>, Error> {
        let size = device
            .context_surface_info(context)?
            .ok_or(Error::Failed)?
            .size;
        Ok(SwapChain(Arc::new(Mutex::new(SwapChainData {
            size,
            context_id: device.context_id(context),
            surface_access,
            back_buffer: BackBuffer::Attached,
            pending_surface: None,
            recycled_surfaces: Vec::new(),
            destroyed: false,
        }))))
    }

    /// Create a new detached swap chain
    pub fn create_detached(
        device: &Device,
        context: &mut Device::Context,
        surface_access: SurfaceAccess,
        size: Size2D<i32>,
    ) -> Result<SwapChain<Device>, Error> {
        let surface_type = SurfaceType::Generic { size };
        let surface = device.create_surface(context, surface_access, surface_type)?;
        Ok(SwapChain(Arc::new(Mutex::new(SwapChainData {
            size,
            context_id: device.context_id(context),
            surface_access,
            back_buffer: BackBuffer::Detached(surface),
            pending_surface: None,
            recycled_surfaces: Vec::new(),
            destroyed: false,
        }))))
    }
}

impl<Device> SwapChainAPI for SwapChain<Device>
where
    Device: 'static + DeviceAPI,
    Device::Surface: Send,
{
    type Surface = Device::Surface;

    /// Take the current front buffer.
    /// Returns the most recent recycled surface if there is no current front buffer.
    /// Called by a consumer.
    fn take_surface(&self) -> Option<Device::Surface> {
        self.lock().take_surface()
    }

    /// Recycle the current front buffer.
    /// Called by a consumer.
    fn recycle_surface(&self, surface: Device::Surface) {
        self.lock().recycle_surface(surface)
    }
}

/// A thread-safe collection of swap chains.
#[derive(Default)]
pub struct SwapChains<SwapChainID: Eq + Hash, Device: DeviceAPI> {
    // The swap chain ids, indexed by context id
    ids: Arc<Mutex<FnvHashMap<ContextID, FnvHashSet<SwapChainID>>>>,
    // The swap chains, indexed by swap chain id
    table: Arc<RwLock<FnvHashMap<SwapChainID, SwapChain<Device>>>>,
}

// We can't derive Clone unfortunately
impl<SwapChainID: Eq + Hash, Device: DeviceAPI> Clone for SwapChains<SwapChainID, Device> {
    fn clone(&self) -> Self {
        SwapChains {
            ids: self.ids.clone(),
            table: self.table.clone(),
        }
    }
}

impl<SwapChainID, Device> SwapChains<SwapChainID, Device>
where
    SwapChainID: Clone + Eq + Hash + Debug,
    Device: DeviceAPI,
{
    /// Create a new collection.
    pub fn new() -> SwapChains<SwapChainID, Device> {
        SwapChains {
            ids: Arc::new(Mutex::new(FnvHashMap::default())),
            table: Arc::new(RwLock::new(FnvHashMap::default())),
        }
    }

    // Lock the ids
    fn ids(&self) -> MutexGuard<'_, FnvHashMap<ContextID, FnvHashSet<SwapChainID>>> {
        self.ids.lock().unwrap_or_else(|err| err.into_inner())
    }

    // Lock the lookup table
    fn table(&self) -> RwLockReadGuard<'_, FnvHashMap<SwapChainID, SwapChain<Device>>> {
        self.table.read().unwrap_or_else(|err| err.into_inner())
    }

    // Lock the lookup table for writing
    fn table_mut(&self) -> RwLockWriteGuard<'_, FnvHashMap<SwapChainID, SwapChain<Device>>> {
        self.table.write().unwrap_or_else(|err| err.into_inner())
    }

    /// Create a new attached swap chain and insert it in the table.
    /// Returns an error if the `id` is already in the table.
    pub fn create_attached_swap_chain(
        &self,
        id: SwapChainID,
        device: &Device,
        context: &mut Device::Context,
        surface_access: SurfaceAccess,
    ) -> Result<(), Error> {
        let mut table = self.table_mut();
        match table.entry(id.clone()) {
            Entry::Occupied(_) => Err(Error::Failed)?,
            Entry::Vacant(entry) => {
                entry.insert(SwapChain::create_attached(device, context, surface_access)?)
            }
        };
        self.ids()
            .entry(device.context_id(context))
            .or_default()
            .insert(id);
        Ok(())
    }

    /// Create a new dettached swap chain and insert it in the table.
    /// Returns an error if the `id` is already in the table.
    pub fn create_detached_swap_chain(
        &self,
        id: SwapChainID,
        size: Size2D<i32>,
        device: &Device,
        context: &mut Device::Context,
        surface_access: SurfaceAccess,
    ) -> Result<(), Error> {
        let mut table = self.table_mut();
        match table.entry(id.clone()) {
            Entry::Occupied(_) => Err(Error::Failed)?,
            Entry::Vacant(entry) => entry.insert(SwapChain::create_detached(
                device,
                context,
                surface_access,
                size,
            )?),
        };
        self.ids()
            .entry(device.context_id(context))
            .or_default()
            .insert(id);
        Ok(())
    }

    /// Destroy a swap chain.
    /// Called by the producer.
    /// Returns an error if `context` is not the producer context for the swap chain.
    pub fn destroy(
        &self,
        id: SwapChainID,
        device: &Device,
        context: &mut Device::Context,
    ) -> Result<(), Error> {
        let context_id = device.context_id(context);
        let swap_chain = {
            let table = self.table();
            let Some(swap_chain) = table.get(&id) else {
                return Ok(());
            };
            if swap_chain.context_id() != context_id {
                // Do not remove the chain when it belongs to another context:
                // dropping it here would drop live surfaces without destroy.
                return Err(Error::IncompatibleContext);
            }
            swap_chain.clone()
        };

        // Keep the chain registered until cleanup succeeds so a failed destroy
        // can be retried and callers cannot create a replacement for an ID whose
        // cleanup is still pending.
        swap_chain.destroy(device, context)?;

        let mut table = self.table_mut();
        if table
            .get(&id)
            .is_some_and(|current| current.ptr_eq(&swap_chain))
        {
            table.remove(&id);
            if let Some(ids) = self.ids().get_mut(&context_id) {
                ids.remove(&id);
            }
        }
        Ok(())
    }

    /// Iterate over all the swap chains for a particular producer context.
    /// Called by the producer.
    pub fn iter(
        &self,
        device: &Device,
        context: &mut Device::Context,
    ) -> impl Iterator<Item = (SwapChainID, SwapChain<Device>)> {
        let context_id = device.context_id(context);
        // Copy the ids while holding only the ids lock so we never take the
        // table and ids locks in opposite orders.
        let ids: Vec<SwapChainID> = {
            let ids = self.ids();
            ids.get(&context_id)
                .map(|ids| ids.iter().cloned().collect())
                .unwrap_or_default()
        };
        ids.into_iter()
            .filter_map(|id| Some((id.clone(), self.table().get(&id)?.clone())))
            .collect::<Vec<_>>()
            .into_iter()
    }
}

impl<SwapChainID, Device> SwapChainsAPI<SwapChainID> for SwapChains<SwapChainID, Device>
where
    SwapChainID: 'static + Clone + Eq + Hash + Debug + Sync + Send,
    Device: 'static + DeviceAPI,
    Device::Surface: Send,
{
    type Surface = Device::Surface;
    type SwapChain = SwapChain<Device>;

    /// Get a swap chain
    fn get(&self, id: SwapChainID) -> Option<SwapChain<Device>> {
        debug!("Getting swap chain {:?}", id);
        self.table().get(&id).cloned()
    }
}

/// The consumer's view of a swap chain
pub trait SwapChainAPI: 'static + Clone + Send {
    type Surface;

    /// Take the current front buffer.
    fn take_surface(&self) -> Option<Self::Surface>;

    /// Recycle the current front buffer.
    fn recycle_surface(&self, surface: Self::Surface);
}

/// The consumer's view of a collection of swap chains
pub trait SwapChainsAPI<SwapChainID>: 'static + Clone + Send {
    type Surface;
    type SwapChain: SwapChainAPI<Surface = Self::Surface>;

    /// Get a swap chain
    fn get(&self, id: SwapChainID) -> Option<Self::SwapChain>;
}
