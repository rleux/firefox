/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use super::*;
use super::super::{hal, DmaBufImage, Options, SurfaceWindow};
use crate::internal_types::{FastHashMap, RenderTargetInfo};
use api::ImageBufferKind;
use ash::vk;
use raw_window_handle::{HasDisplayHandle, RawDisplayHandle, RawWindowHandle};
use std::ffi::c_void;
use std::fs::File;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::rc::Rc;

#[repr(C)]
struct Op {
    picture: u64,
    sx: i32,
    sy: i32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    color: [u16; 4],
    over: u32,
}

extern "C" {
    fn wr_xr_open(display: *mut c_void, window: u64) -> *mut c_void;
    fn wr_xr_close(ctx: *mut c_void);
    fn wr_xr_window(ctx: *mut c_void, display: *mut c_void, window: u64) -> bool;
    fn wr_xr_import(ctx: *mut c_void, fd: i32, bytes: u32, w: u16, h: u16, pitch: u16) -> u64;
    fn wr_xr_canvas(ctx: *mut c_void, id: u64, channel: u8, width: i32, height: i32,
                    flip: bool, ready: unsafe extern "C" fn(i32) -> bool) -> u64;
    fn wr_xr_cancel(ctx: *mut c_void);
    fn wr_xr_begin(ctx: *mut c_void) -> bool;
    fn wr_xr_free(ctx: *mut c_void, picture: u64);
    fn wr_xr_drain(ctx: *mut c_void) -> bool;
    fn wr_xr_draw(ctx: *mut c_void, ops: *const Op, count: usize) -> bool;
}

unsafe extern "C" fn canvas_ready(fd: i32) -> bool {
    fd >= 0 && super::super::SyncFileWait::ready(unsafe { BorrowedFd::borrow_raw(fd) }).unwrap_or(false)
}

struct Tile {
    allocation: Arc<DmaBufImage>,
    texture: Arc<core::resource::Texture>,
    file: File,
    picture: u64,
    foreign: bool,
    needed: bool,
}

// Export the same submission that releases the pictures. X's implicit
// DMA-BUF reads must see the write fence before any XRender request is sent.
struct PictureSignal {
    owner: Arc<Device>,
    semaphore: vk::Semaphore,
    last: Option<core::SubmissionIndex>,
}

impl PictureSignal {
    fn new(owner: &Arc<Device>) -> Option<Self> {
        let hal = owner.raw_device();
        if hal.shared_instance().instance_api_version() < vk::API_VERSION_1_1
            || !hal.enabled_device_extensions().contains(&ash::khr::external_semaphore_fd::NAME)
        {
            return None;
        }
        let kind = vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD;
        let mut properties = vk::ExternalSemaphoreProperties::default();
        unsafe {
            hal.shared_instance().raw_instance().get_physical_device_external_semaphore_properties(
                hal.raw_physical_device(),
                &vk::PhysicalDeviceExternalSemaphoreInfo::default().handle_type(kind),
                &mut properties,
            );
        }
        if !properties.external_semaphore_features.contains(vk::ExternalSemaphoreFeatureFlags::EXPORTABLE) {
            return None;
        }
        let mut export = vk::ExportSemaphoreCreateInfo::default().handle_types(kind);
        let semaphore = unsafe {
            hal.raw_device().create_semaphore(
                &vk::SemaphoreCreateInfo::default().push_next(&mut export), None,
            )
        }.ok()?;
        Some(Self { owner: owner.clone(), semaphore, last: None })
    }

    fn submit(&mut self, commands: &[Arc<core::command::CommandBuffer>]) -> Result<core::SubmissionIndex> {
        let owner = &self.owner;
        owner.check().map_err(|e| e.to_string())?;
        // Keep the HAL hook and its consuming submit indivisible, including
        // on a shared device. Never leave a signal staged on a rejected batch.
        let (index, unused) = {
            let _guard = owner.queue_access();
            let queue = unsafe { owner.queue.clone().as_hal::<hal::api::Vulkan>() }
                .expect("XRender requires Vulkan");
            queue.add_signal_semaphore(self.semaphore, None);
            let result = owner.queue.submit(commands);
            (result, queue.remove_signal_semaphore(self.semaphore))
        };
        if !unused {
            self.last = index;
        }
        owner.check().map_err(|e| e.to_string())?;
        if unused {
            return Err("XRender signal was not submitted".into());
        }
        index.ok_or_else(|| "No XRender submission index".into())
    }

    fn publish(&self, tiles: &FastHashMap<u32, Tile>) -> Result<()> {
        // SYNC_FD export consumes the binary payload and resets the semaphore.
        let fd = unsafe {
            self.owner.external_semaphore_fd().get_semaphore_fd(
                &vk::SemaphoreGetFdInfoKHR::default().semaphore(self.semaphore)
                    .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD),
            )
        }.map_err(|e| e.to_string())?;
        if fd == -1 { return Ok(()); } // already signalled
        let file = unsafe { OwnedFd::from_raw_fd(fd) };
        // linux/dma-buf.h: DMA_BUF_IOCTL_IMPORT_SYNC_FILE, DMA_BUF_SYNC_WRITE.
        #[repr(C)]
        struct Import { flags: u32, fd: i32 }
        const IMPORT: libc::Ioctl = libc::_IOW::<Import>(b'b' as u32, 3);
        let fence = Import { flags: 2, fd: file.as_raw_fd() };
        for tile in tiles.values().filter(|t| t.needed) {
            if unsafe { libc::ioctl(tile.file.as_raw_fd(), IMPORT, &fence) } != 0 {
                return Err(std::io::Error::last_os_error().to_string());
            }
        }
        Ok(())
    }
}

impl Drop for PictureSignal {
    fn drop(&mut self) {
        if let Some(index) = self.last {
            let _ = self.owner.wait_for(index);
        }
        unsafe { self.owner.raw_device().raw_device().destroy_semaphore(self.semaphore, None) };
    }
}

pub(super) struct Presenter {
    ctx: *mut c_void,
    _display: Rc<dyn HasDisplayHandle>,
    attached: bool,
    tiles: FastHashMap<u32, Tile>,
    ops: Vec<Op>,
    max_size: [u32; 2],
    pub(super) queued: bool,
    pending: bool,
    signal: Option<PictureSignal>,
    signalled: bool,
    pub(super) log: bool,
}

fn usage() -> wgt::TextureUses {
    use wgt::TextureUses as U;
    U::COPY_SRC | U::COPY_DST | U::RESOURCE | U::COLOR_TARGET
}

fn range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR)
        .level_count(1).layer_count(1)
}

impl Presenter {
    pub(super) fn new(owner: &Arc<Device>, options: &Options) -> Option<Self> {
        let window = options.window.as_ref()?;
        let RawDisplayHandle::Xlib(d) = window.display_handle().ok()?.as_raw() else { return None };
        let RawWindowHandle::Xlib(w) = window.window_handle().ok()?.as_raw() else { return None };
        if !owner.raw_device().enabled_device_extensions().contains(&ash::ext::queue_family_foreign::NAME) {
            return None;
        }
        let format = owner.dma_buf_formats(wgt::TextureFormat::Bgra8Unorm, usage()).ok()?
            .into_iter().find(|f| f.modifier() == 0 && f.exportable())?;
        let display = options.display_owner.as_ref()?;
        let ctx = unsafe { wr_xr_open(d.display?.as_ptr(), w.window as u64) };
        if ctx.is_null() { return None; }
        let log = std::env::var_os("WR_XRENDER_LOG").is_some();
        let signal = PictureSignal::new(owner);
        if log { eprintln!("WR XR open window={:#x} sync_file={}", w.window, signal.is_some()); }
        Some(Self { ctx, _display: display.clone(), attached: true, tiles: FastHashMap::default(), ops: Vec::new(),
            max_size: format.max_size(), queued: false, pending: false, signal, signalled: false, log })
    }

    pub(super) fn begin(&self) -> Result<()> {
        if !unsafe { wr_xr_begin(self.ctx) } {
            return Err("XRender canvas read did not retire".into());
        }
        Ok(())
    }

    pub(super) fn replace(&mut self, window: Option<&Rc<dyn SurfaceWindow>>) -> bool {
        let (display, id) = if let Some(window) = window {
            let Ok(RawDisplayHandle::Xlib(d)) = window.display_handle().map(|h| h.as_raw()) else { return false };
            let Ok(RawWindowHandle::Xlib(w)) = window.window_handle().map(|h| h.as_raw()) else { return false };
            let Some(display) = d.display else { return false };
            (display.as_ptr(), w.window as u64)
        } else {
            (std::ptr::null_mut(), 0)
        };
        self.attached = id != 0;
        unsafe { wr_xr_window(self.ctx, display, id) }
    }

    pub(super) fn remove(&mut self, id: u32) {
        if let Some(tile) = self.tiles.remove(&id) {
            unsafe { wr_xr_free(self.ctx, tile.picture) };
        }
    }

    pub(super) fn create(&mut self, owner: &Arc<Device>, store: &mut TextureStore,
                         size: DeviceIntSize, filter: TextureFilter) -> Result<Texture> {
        if !self.attached || size.width <= 0 || size.height <= 0 || size.width as u32 > self.max_size[0]
            || size.height as u32 > self.max_size[1] || filter == TextureFilter::Trilinear {
            return Err("unsupported picture".into());
        }
        let dims = [size.width as u32, size.height as u32];
        let (allocation, file, bytes) = DmaBufImage::export_picture(owner, dims, usage())?;
        let d = allocation.descriptor();
        let image = allocation.image;
        // Core accepts initialized external textures. Clear the complete image
        // once, including rows the viewport has never visited.
        let init = owner.create_command_encoder("XR initialize").map_err(|e| e.to_string())?;
        let hal = owner.raw_device();
        let raw = hal.raw_device();
        unsafe {
            init.as_hal_mut::<hal::api::Vulkan, _, _>(|enc| {
                let cmd = enc.unwrap().raw_handle();
                raw.cmd_pipeline_barrier(cmd, vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[], &[],
                    &[vk::ImageMemoryBarrier::default().image(image).subresource_range(range())
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .old_layout(vk::ImageLayout::UNDEFINED)
                        .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                        .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)]);
                raw.cmd_clear_color_image(cmd, image, vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &vk::ClearColorValue { float32: [0.0; 4] }, &[range()]);
            });
        }
        let index = owner.submit(&[init.finish(&Default::default())]).map_err(|e| e.to_string())?;
        owner.wait_for(index).map_err(|e| e.to_string())?;
        let desc = core::resource::TextureDescriptor {
            label: Some("WR XRender picture".into()),
            size: wgt::Extent3d { width: dims[0], height: dims[1], depth_or_array_layers: 1 },
            mip_level_count: 1, sample_count: 1, dimension: wgt::TextureDimension::D2,
            format: d.format, texture_binding_view_dimension: None, view_formats: Vec::new(),
            usage: wgt::TextureUsages::TEXTURE_BINDING | wgt::TextureUsages::RENDER_ATTACHMENT
                | wgt::TextureUsages::COPY_SRC | wgt::TextureUsages::COPY_DST,
        };
        let (texture, error) = unsafe {
            owner.device.create_texture_from_hal(allocation.hal_texture(), &desc, wgt::TextureUses::COPY_DST, true)
        };
        if let Some(e) = error { return Err(e.to_string()); }
        let picture = unsafe {
            wr_xr_import(self.ctx, file.as_raw_fd(), bytes, dims[0] as u16, dims[1] as u16, d.row_pitch as u16)
        };
        if picture == 0 { return Err("DRI3 pixmap import failed".into()); }
        let view = texture.create_view(&Default::default());
        let target = Arc::new(Image {
            raw: texture.clone(), sampled: view.clone(), levels: smallvec::smallvec![view], filter,
        });
        let handle = store.insert(ImageBufferKind::Texture2D, ImageFormat::RGBA8, size, filter,
            Some(RenderTargetInfo { has_depth: true }), target)
            .map_err(|e| { unsafe { wr_xr_free(self.ctx, picture) }; e })?;
        self.tiles.insert(handle.id, Tile {
            allocation, texture, picture, file, foreign: false, needed: false,
        });
        if self.log { eprintln!("WR XR tile id={} size={:?}",handle.id,size); }
        Ok(handle)
    }

    fn plan(&mut self, ops: &[XRenderOp<'_>]) -> Option<bool> {
        self.ops.clear();
        let mut publish = false;
        for tile in self.tiles.values_mut() { tile.needed = false; }
        for op in ops {
            let picture = if let Some((image, size, flip)) = op.canvas {
                let picture = unsafe {
                    wr_xr_canvas(self.ctx, image.id.0, image.channel_index, size.width, size.height, flip, canvas_ready)
                };
                if self.log {
                    eprintln!("WR XR canvas id={} size={:?} flip={flip} channel={} picture={picture}",
                              image.id.0, size, image.channel_index);
                }
                if picture == 0 { return None; }
                picture
            } else if let Some(t) = op.texture {
                let tile = self.tiles.get_mut(&t.id)?;
                tile.needed = true;
                publish |= !tile.foreign;
                tile.picture
            } else { 0 };
            self.ops.push(Op { picture, sx: op.source.x, sy: op.source.y, x: op.target.min.x,
                y: op.target.min.y, w: op.target.width(), h: op.target.height(),
                color: op.color.map(|f| (f * 65535.0).round() as u16), over: op.over as u32 });
        }
        Some(publish)
    }

    fn barrier(owner: &Device, tile: &Tile, cmd: vk::CommandBuffer, acquire: bool) {
        let hal = owner.raw_device();
        let family = hal.queue_family_index();
        let raw = hal.raw_device();
        let other = vk::QUEUE_FAMILY_FOREIGN_EXT;
        let general = vk::ImageLayout::GENERAL;
        let sampled = vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL;
        let same = vk::QUEUE_FAMILY_IGNORED;
        let empty = vk::AccessFlags::empty();
        let read = vk::AccessFlags::SHADER_READ;
        let stages = vk::PipelineStageFlags::ALL_COMMANDS;
        let barriers = if acquire {
            [(general, general, other, family, empty, read),
             (general, sampled, same, same, empty, read)]
        } else {
            [(sampled, general, same, same, vk::AccessFlags::MEMORY_WRITE | read, empty),
             (general, general, family, other, vk::AccessFlags::MEMORY_WRITE, empty)]
        };
        for (old, new, from, to, src, dst) in barriers {
            unsafe {
                raw.cmd_pipeline_barrier(cmd, stages, stages, vk::DependencyFlags::empty(), &[], &[],
                    &[vk::ImageMemoryBarrier::default().image(tile.allocation.image)
                        .subresource_range(range()).old_layout(old).new_layout(new)
                        .src_queue_family_index(from).dst_queue_family_index(to)
                        .src_access_mask(src).dst_access_mask(dst)]);
            }
        }
    }

    pub(super) fn acquire(&mut self, owner: &Device, commands: &mut Vec<Arc<core::command::CommandBuffer>>) -> Result<()> {
        if !self.pending { return Ok(()); }
        // X must dispatch the reads before polling the DMA-BUF reservation fences.
        if !unsafe { wr_xr_drain(self.ctx) } { return Err("XRender drain failed".into()); }
        self.pending = false;
        let encoder = owner.create_command_encoder("XR acquire").map_err(|e| e.to_string())?;
        for tile in self.tiles.values().filter(|t| t.foreign) {
            let mut fd = libc::pollfd { fd: tile.file.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
            loop {
                let result = unsafe { libc::poll(&mut fd, 1, 2000) };
                if result == 1 && fd.revents & libc::POLLOUT != 0 { break; }
                if result < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted { continue; }
                return Err("XRender picture did not retire".into());
            }
        }
        unsafe {
            encoder.as_hal_mut::<hal::api::Vulkan, _, _>(|enc| {
                let cmd = enc.unwrap().raw_handle();
                for tile in self.tiles.values().filter(|t| t.foreign) {
                    Self::barrier(owner, tile, cmd, true);
                }
            });
        }
        commands.insert(0, encoder.finish(&Default::default()));
        // Raw and tracked commands cannot share an encoder. Keep the images
        // live through acquisition even if this frame never samples them.
        let encoder = owner.create_command_encoder("XR acquired images").map_err(|e| e.to_string())?;
        encoder.transition_resources(std::iter::empty(), self.tiles.values().filter(|t| t.foreign)
            .map(|t| wgt::TextureTransition { texture: t.texture.clone(), selector: None, state: wgt::TextureUses::RESOURCE }));
        commands.insert(1, encoder.finish(&Default::default()));
        for tile in self.tiles.values_mut() { tile.foreign = false; }
        Ok(())
    }

    pub(super) fn release(&mut self, owner: &Device, commands: &mut Vec<Arc<core::command::CommandBuffer>>) -> Result<()> {
        let encoder = owner.create_command_encoder("XR release").map_err(|e| e.to_string())?;
        unsafe {
            encoder.as_hal_mut::<hal::api::Vulkan, _, _>(|enc| {
                let cmd = enc.unwrap().raw_handle();
                for tile in self.tiles.values_mut().filter(|t| t.needed) {
                    Self::barrier(owner, tile, cmd, false);
                    tile.foreign = true;
                }
            });
        }
        commands.push(encoder.finish(&Default::default()));
        Ok(())
    }

    pub(super) fn prepare_release(&self, encoder: &Arc<core::command::CommandEncoder>) {
        encoder.transition_resources(
            std::iter::empty(),
            self.tiles.values().filter(|t| t.needed).map(|t| wgt::TextureTransition {
                texture: t.texture.clone(),
                selector: None,
                state: wgt::TextureUses::RESOURCE,
            }),
        );
    }

    pub(super) fn submit_pictures(
        &mut self,
        commands: &[Arc<core::command::CommandBuffer>],
    ) -> Option<Result<core::SubmissionIndex>> {
        let signal = self.signal.as_mut()?;
        let index = signal.submit(commands);
        self.signalled = index.is_ok();
        Some(index)
    }

    pub(super) fn present(
        &mut self,
        owner: &Device,
        submission: Option<core::SubmissionIndex>,
    ) -> Result<()> {
        self.queued = false;
        let mut asynchronous = false;
        if let Some(index) = submission {
            if std::mem::take(&mut self.signalled) {
                match self.signal.as_ref().unwrap().publish(&self.tiles) {
                    Ok(()) => asynchronous = true,
                    Err(error) => {
                        // This kernel or exporter cannot attach sync files.
                        // Finish the batch even if only some FDs were updated.
                        if self.log { eprintln!("WR XR sync_file fallback: {error}"); }
                        // The failed export can still have a signal in flight.
                        // Keep its semaphore alive until the submit retires.
                        owner.wait_for(index).map_err(|e| e.to_string())?;
                        self.signal.as_mut().unwrap().last = None;
                        self.signal = None;
                    }
                }
            } else {
                owner.wait_for(index).map_err(|e| e.to_string())?;
            }
        }
        if !unsafe { wr_xr_draw(self.ctx, self.ops.as_ptr(), self.ops.len()) } {
            return Err("XRender canvas read did not retire".into());
        }
        self.pending = true;
        if self.log {
            eprintln!("WR XR draw ops={} publish={} async={asynchronous}", self.ops.len(), submission.is_some());
        }
        Ok(())
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        unsafe {
            for tile in self.tiles.values() { wr_xr_free(self.ctx, tile.picture); }
            wr_xr_close(self.ctx);
        }
    }
}

impl RenderDevice {
    pub(super) fn queue_xrender(&mut self, ops: &[XRenderOp<'_>]) -> bool {
        let Some(xr) = &mut self.xrender else { return false };
        let surface = &mut self.surface;
        let Some(new_tiles) = xr.plan(ops).filter(|_| {
            surface.as_mut().is_some_and(|s| s.use_xrender())
        }) else {
            unsafe { wr_xr_cancel(xr.ctx) };
            return false;
        };
        // External images are still locked here. Submit only after their
        // releases have joined this frame's native recording.
        xr.queued = true;
        self.window_unchanged = !new_tiles;
        true
    }
}
