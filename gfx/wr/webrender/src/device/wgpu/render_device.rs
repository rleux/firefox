/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use super::{core, wgt, Device};
use super::{
    images::Image, pipeline::DrawPipeline, program_store::ProgramStore,
    renderer_properties::RendererProperties, samplers::Samplers, shader::select_draw_shader,
    texture_store::TextureStore, upload_buffers::UploadBuffers, vertex_array::VertexArrayStore,
};
use crate::device::*;
use api::{units::*, ImageFormat};
use euclid::default::Transform3D;
use std::{
    borrow::Cow,
    cell::{Cell, OnceCell},
    collections::VecDeque,
    convert::TryFrom,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

type Result<T, E = String> = std::result::Result<T, E>;

#[cfg(all(feature = "gecko", target_os = "linux"))]
#[path = "xrender.rs"]
mod xrender;

#[path = "replay.rs"]
mod replay;
use replay::Replay;
#[path = "indexed_tiles.rs"]
mod indexed_tiles;
use indexed_tiles::TileCache;
#[path = "primitive_pass.rs"]
mod primitive_pass;
use primitive_pass::PrimitivePipelines;

#[derive(Clone)]
enum DrawGeometry {
    Quad,
    Custom {
        vertices: Arc<core::resource::Buffer>,
        indices: Option<(Arc<core::resource::Buffer>, wgt::IndexFormat)>,
    },
}

#[derive(Clone)]
struct Draw {
    pipeline: Arc<DrawPipeline>,
    bindings: Arc<core::binding_model::BindGroup>,
    tile_textures: Option<Arc<core::binding_model::BindGroup>>,
    geometry: DrawGeometry,
    instances: Option<InstanceSlice>,
    first: u32,
    count: u32,
    instance_count: u32,
    scissor: DeviceIntRect,
}

#[cfg(test)]
enum PassCommand {
    Draw(Draw),
    Clear {
        rect: DeviceIntRect,
        color: Option<[f32; 4]>,
        depth: Option<f32>,
    },
}

#[cfg(test)]
impl From<Draw> for PassCommand {
    fn from(draw: Draw) -> Self { Self::Draw(draw) }
}

#[cfg(test)]
impl PassCommand {
    fn draw(&self) -> &Draw {
        match self { Self::Draw(draw) => draw, _ => panic!("expected draw") }
    }
}

struct Clear {
    rect: DeviceIntRect,
    color: Option<[f32; 4]>,
    depth: Option<f32>,
}

#[derive(Default)]
struct InlineDrawState {
    // Commands in the pass retain the resources whose addresses we compare.
    pipeline: Option<*const core::pipeline::RenderPipeline>,
    binding: Option<*const core::binding_model::BindGroup>,
    tile_textures: Option<*const core::binding_model::BindGroup>,
    viewport_set: bool,
    scissor: Option<DeviceIntRect>,
    quad_bound: bool,
}

#[derive(Clone)]
struct InstanceSlice {
    buffer: Arc<core::resource::Buffer>,
    offset: u64,
    size: u64,
}

struct InstancePage {
    image: Option<ash::vk::Image>,
    buffer: Arc<core::resource::Buffer>,
    ready: Option<Arc<std::sync::atomic::AtomicU8>>,
}

struct InstancePool {
    pending: Vec<InstancePage>,
    reusable: Vec<InstancePage>,
    outputs: Vec<InstancePage>,
    retained_bytes: u64,
    max_bytes: u64,
}

impl Default for InstancePool {
    fn default() -> Self {
        Self {
            pending: Vec::new(), reusable: Vec::new(), outputs: Vec::new(),
            retained_bytes: 0, max_bytes: 8 * 1024 * 1024,
        }
    }
}

impl InstancePool {
    const MAX_PAGES: usize = 64;

    fn take(&mut self, capacity: u64) -> Option<InstancePage> {
        let retained_bytes = &mut self.retained_bytes;
        self.reusable.retain(|p| {
            if p.ready.as_ref().unwrap().load(Ordering::Acquire) == 2 {
                *retained_bytes -= p.buffer.size();
                false
            } else {
                true
            }
        });
        let index = self.reusable.iter().enumerate()
            .filter(|(_, p)| p.buffer.size() >= capacity && p.ready.as_ref().unwrap().load(Ordering::Acquire) == 1)
            .min_by_key(|(_, p)| p.buffer.size()).map(|(i, _)| i)?;
        let page = self.reusable.swap_remove(index);
        self.retained_bytes -= page.buffer.size();
        Some(page)
    }

    fn take_output(&mut self, image: &mut Option<ash::vk::Image>) -> Option<InstancePage> {
        if self.pending.iter().any(|p| p.image == *image) {
            *image = None;
            return self.take(InstanceArena::PAGE_SIZE);
        }
        let index = self.outputs.iter().position(|p| p.image == *image)?;
        match self.outputs[index].ready.as_ref().unwrap().load(Ordering::Acquire) {
            1 => {
                let page = self.outputs.remove(index);
                self.retained_bytes -= page.buffer.size();
                Some(page)
            }
            2 => {
                self.retained_bytes -= self.outputs.remove(index).buffer.size();
                None
            }
            _ => {
                *image = None;
                self.take(InstanceArena::PAGE_SIZE)
            }
        }
    }

    fn submitted(&mut self) {
        for page in self.pending.drain(..) {
            let ready = page.ready.as_ref().unwrap();
            ready.store(0, Ordering::Relaxed);
            let complete = ready.clone();
            page.buffer.map_async(wgt::MapMode::Write, 0, None, Some(Box::new(move |result| {
                complete.store(if result.is_ok() { 1 } else { 2 }, Ordering::Release);
            })));
            if page.image.is_some() {
                // Keep a bounded set across swapchain changes. Handles are only reuse hints.
                if self.outputs.len() == 4 {
                    self.retained_bytes -= self.outputs.remove(0).buffer.size();
                }
                self.outputs.push(page);
            } else {
                self.reusable.push(page);
            }
        }
    }
}

#[derive(Default)]
// A page is writable again only after core completes its post-submission mapping.
struct InstanceArena {
    image: Option<ash::vk::Image>,
    pages: Vec<InstancePage>,
    used: u64,
    next_size: u64,
    #[cfg(test)]
    page_size: Option<u64>,
}

impl InstanceArena {
    const PAGE_SIZE: u64 = 16 * 1024;

    fn for_draw<'a>(
        &'a mut self,
        output: &'a mut Self,
        pass: &Pass,
        has_surface: bool,
    ) -> &'a mut Self {
        if !has_surface || !matches!(pass.descriptor.target, DrawTarget::Default { .. }) {
            return self;
        }
        if output.pages.is_empty() {
            // Borrow the acquired VkImage solely for identity. Never access it through this handle.
            output.image = unsafe { pass.color.raw.clone().as_hal::<super::hal::api::Vulkan>() }
                .map(|texture| unsafe { texture.raw_handle() });
        }
        output
    }

    fn append(&mut self, owner: &Device, pool: &mut InstancePool, data: &[u8]) -> Result<InstanceSlice> {
        let mut slice = self.reserve(owner, pool, data.len() as u64, false)?;
        {
            let mapping = slice.buffer.get_mapped_range(slice.offset, Some(slice.size))
                .map_err(|e| e.to_string())?;
            mapping.write_slice().slice(..data.len()).copy_from_slice(data);
        }
        slice.size = data.len() as u64;
        Ok(slice)
    }

    fn reserve(&mut self, owner: &Device, pool: &mut InstancePool, size: u64, upload: bool)
        -> Result<InstanceSlice>
    {
        let mapped_size = size
            .checked_add(wgt::COPY_BUFFER_ALIGNMENT - 1)
            .map(|n| n / wgt::COPY_BUFFER_ALIGNMENT * wgt::COPY_BUFFER_ALIGNMENT)
            .filter(|n| *n != 0 && *n <= owner.limits().max_buffer_size && *n <= isize::MAX as u64)
            .ok_or("Vulkan instance upload exceeds limits")?;
        let alignment = if upload { u64::from(wgt::COPY_BYTES_PER_ROW_ALIGNMENT) } else { wgt::MAP_ALIGNMENT };
        let offset = self
            .used
            .checked_add(alignment - 1)
            .map(|n| n / alignment * alignment)
            .ok_or("Vulkan instance offset overflow")?;
        let fits = self.pages.last().is_some_and(|page| {
            offset
                .checked_add(mapped_size)
                .is_some_and(|end| end <= page.buffer.size())
        });
        let offset = if fits {
            offset
        } else {
            #[cfg(test)]
            let page_size = self.page_size.unwrap_or(Self::PAGE_SIZE);
            #[cfg(not(test))]
            let page_size = Self::PAGE_SIZE;
            let page_size = if upload { 256 * 1024 } else { page_size };
            let primary = owner.features().contains(wgt::Features::MAPPABLE_PRIMARY_BUFFERS);
            let reusable = primary || upload;
            let growth = if reusable { page_size } else { self.next_size };
            let capacity = mapped_size.max(growth.min(owner.limits().max_buffer_size));
            let usage = if upload {
                wgt::BufferUsages::COPY_SRC | wgt::BufferUsages::MAP_WRITE
            } else if primary {
                wgt::BufferUsages::VERTEX | wgt::BufferUsages::MAP_WRITE
            } else {
                wgt::BufferUsages::VERTEX
            };
            let mut image = self.image.take().filter(|_| primary && capacity == Self::PAGE_SIZE);
            let reused = if image.is_some() {
                pool.take_output(&mut image)
            } else if usage.contains(wgt::BufferUsages::MAP_WRITE) {
                pool.take(capacity)
            } else {
                None
            };
            let buffer = match reused {
                Some(page) => page,
                None => InstancePage { image, buffer: owner.create_buffer(&core::resource::BufferDescriptor {
                    label: Some(if upload { "WR upload page" } else { "WR instance page" }.into()),
                    size: capacity,
                    usage,
                    mapped_at_creation: true,
                }).map_err(|e| e.to_string())?,
                    ready: reusable.then(|| Arc::new(std::sync::atomic::AtomicU8::new(0))),
                },
            };
            self.pages.push(buffer);
            self.next_size = capacity.min(page_size).saturating_mul(2).min(page_size);
            0
        };
        self.used = offset + mapped_size;
        Ok(InstanceSlice {
            buffer: self.pages.last().unwrap().buffer.clone(),
            offset,
            size: mapped_size,
        })
    }

    fn seal(&mut self, pool: &mut InstancePool) {
        for page in self.pages.drain(..) {
            page.buffer.unmap();
            if page.buffer.usage().contains(wgt::BufferUsages::MAP_WRITE)
                && page.buffer.size() <= pool.max_bytes - pool.retained_bytes
                && pool.pending.len() + pool.reusable.len() + pool.outputs.len() < InstancePool::MAX_PAGES {
                pool.retained_bytes += page.buffer.size();
                pool.pending.push(page);
            }
        }
        self.used = 0;
        self.next_size = 0;
    }
}

// Uploads share mapped pages, but keep disjoint ranges until their submission completes.
pub(super) struct TextureUploads {
    arena: InstanceArena,
    pool: InstancePool,
}

impl Default for TextureUploads {
    fn default() -> Self {
        Self { arena: InstanceArena::default(), pool: InstancePool {
            max_bytes: 32 * 1024 * 1024, ..InstancePool::default()
        }}
    }
}

impl TextureUploads {
    pub(super) fn allocate(&mut self, owner: &Device, size: u64)
        -> Result<(Arc<core::resource::Buffer>, u64)>
    {
        let slice = self.arena.reserve(owner, &mut self.pool, size, true)?;
        Ok((slice.buffer, slice.offset))
    }
}

type BindingKey = (usize, usize, smallvec::SmallVec<[(usize, u32); 8]>);

#[derive(Default)]
struct BindingCache {
    entries: crate::internal_types::FastHashMap<
        BindingKey, (Arc<core::binding_model::BindGroup>, usize, bool)
    >,
    has_transient: bool,
}

impl BindingCache {
    const CAPACITY: usize = 256;

    fn get(
        &mut self,
        pipeline: &Arc<DrawPipeline>,
        uniform: Option<&Arc<core::resource::Buffer>>,
        textures: &[(Cow<'_, Arc<core::resource::TextureView>>, TextureFilter)],
        samplers: &Samplers,
        frame: usize,
        transient: bool,
    ) -> Result<Arc<core::binding_model::BindGroup>> {
        // The cached group owns the layout and resources whose addresses form its key.
        let key = (
            Arc::as_ptr(&pipeline.prepared.layouts.bindings) as usize,
            uniform.map_or(0, |b| Arc::as_ptr(b) as usize),
            textures.iter().map(|(v, f)| (Arc::as_ptr(v.as_ref()) as usize, *f as u32)).collect(),
        );
        self.has_transient |= transient;
        if let Some((group, used, expires)) = self.entries.get_mut(&key) {
            *used = frame;
            *expires |= transient;
            return Ok(group.clone());
        }
        let textures: smallvec::SmallVec<[_; 8]> = textures.iter()
            .map(|(view, filter)| (Arc::clone(view.as_ref()), *filter)).collect();
        let group = pipeline.create_bindings(uniform.cloned(), &textures, &[], samplers)
            .map_err(|e| e.to_string())?;
        if self.entries.len() == Self::CAPACITY {
            let oldest = self.entries.iter().min_by_key(|(_, (_, used, _))| *used)
                .unwrap().0.clone();
            self.entries.remove(&oldest);
        }
        self.entries.insert(key, (group.clone(), frame, transient));
        Ok(group)
    }

    fn retire(&mut self, frame: usize) {
        // Owned textures evict their bindings on deletion; imports still expire.
        if !self.has_transient { return; }
        let mut has_transient = false;
        self.entries.retain(|_, (_, used, transient)| {
            let keep = !*transient || frame.saturating_sub(*used) <= 3;
            has_transient |= keep && *transient;
            keep
        });
        self.has_transient = has_transient;
    }

    fn forget_view(&mut self, view: &Arc<core::resource::TextureView>) {
        self.forget_view_key(Arc::as_ptr(view) as usize);
    }

    fn forget_view_key(&mut self, view: usize) {
        self.entries.retain(|(_, _, textures), _| !textures.iter().any(|(v, _)| *v == view));
    }
}

#[derive(Default)]
struct ProjectionCache {
    entries: Vec<(Transform3D<f32>, Arc<core::resource::Buffer>)>,
}

impl ProjectionCache {
    fn get(&mut self, owner: &Device, transform: &Transform3D<f32>)
        -> Result<Arc<core::resource::Buffer>>
    {
        if let Some((_, buffer)) = self.entries.iter().find(|(t, _)| t == transform) {
            return Ok(buffer.clone());
        }
        let buffer = owner.create_buffer_with_data(
            "WR projection", as_bytes(&projection(transform)), wgt::BufferUsages::UNIFORM,
        ).map_err(|e| e.to_string())?;
        if self.entries.len() == 32 {
            self.entries.remove(0);
        }
        self.entries.push((*transform, buffer.clone()));
        Ok(buffer)
    }
}

struct Pass {
    color: Arc<Image>,
    depth: Option<Arc<Image>>,
    descriptor: RenderPassDescriptor,
    level: u32,
    bounds: DeviceIntRect,
    viewport: DeviceIntRect,
    scissor: Option<DeviceIntRect>,
    started: bool,
    native: Option<core::command::RenderPass>,
    state: InlineDrawState,
    deferred: Option<Vec<Draw>>,
    #[cfg(test)]
    pending: Vec<PassCommand>,
}

struct InFlightSubmission {
    submission: core::SubmissionIndex,
    tail: core::SubmissionIndex,
}

pub(in crate::device) struct RenderDevice {
    pub owner: Arc<Device>,
    properties: RendererProperties,
    programs: ProgramStore,
    textures: TextureStore,
    vertex_arrays: VertexArrayStore,
    uploads: UploadBuffers,
    instance_pool: InstancePool,
    instances: InstanceArena,
    output_instances: InstanceArena,
    texture_uploads: TextureUploads,
    encoder: Option<Arc<core::command::CommandEncoder>>,
    ordered_commands: Vec<Arc<core::command::CommandBuffer>>,
    #[cfg(target_os = "linux")]
    external_images: Option<std::rc::Rc<super::ExternalTextureRegistry>>,
    pass: Option<Pass>,
    samplers: Samplers,
    tiles: TileCache,
    replay: Replay,
    primitives: PrimitivePipelines,
    bindings: BindingCache,
    projections: ProjectionCache,
    pending_mipmaps: Vec<Arc<Image>>,
    copy_scratch: Option<Arc<core::resource::Texture>>,
    blit_pipelines: crate::internal_types::FastHashMap<wgt::TextureFormat, Arc<DrawPipeline>>,
    quad: Arc<core::resource::Buffer>,
    quad_indices: Arc<core::resource::Buffer>,
    fallback: Arc<Image>,
    surface: Option<super::surface::Surface>,
    #[cfg(all(feature = "gecko", target_os = "linux"))]
    xrender: Option<xrender::Presenter>,
    skipped_pass: bool,
    frame: GpuFrameId,
    inside_frame: bool,
    capture_pending: bool,
    capture_this_frame: bool,
    window_unchanged: bool,
    pub(super) submitted: core::SubmissionIndex,
    completed: core::SubmissionIndex,
    last_callback_submission: Arc<AtomicU64>,
    in_flight: VecDeque<InFlightSubmission>,
    failure: OnceCell<String>,
    out_of_memory: Cell<bool>,
    warming_up: bool,
}

fn bounds(image: &Image) -> DeviceIntRect {
    DeviceIntRect::from_size(DeviceIntSize::new(
        image.size().width as i32,
        image.size().height as i32,
    ))
}
fn projection(transform: &Transform3D<f32>) -> [f32; 16] {
    // Passthrough needs the HAL viewport Y flip and GL-to-Vulkan depth conversion.
    let mut result = transform.to_array();
    for c in [0, 4, 8, 12] {
        result[c + 1] = -result[c + 1];
        result[c + 2] = (result[c + 2] + result[c + 3]) * 0.5;
    }
    result
}

impl RenderDevice {
    pub fn new_windowed(options: &super::Options) -> Result<Self> {
        let (owner, initial) = Device::new_with_surface(options)?;
        #[cfg(test)]
        eprintln!("Core Vulkan adapter: {:?}", owner.info());
        let mut result = Self::new(Arc::new(owner))?;
        #[cfg(all(feature = "gecko", target_os = "linux"))]
        if options.xrender {
            result.xrender = xrender::Presenter::new(&result.owner, options);
        }
        result.surface =
            initial.map(|initial| super::surface::Surface::new(&result.owner, initial));
        Ok(result)
    }
    pub fn new(owner: Arc<Device>) -> Result<Self> {
        let quad = owner
            .create_buffer_with_data(
                "WR quad",
                &[0, 0, 0, 0, 255, 0, 0, 0, 0, 255, 0, 0, 255, 255, 0, 0],
                wgt::BufferUsages::VERTEX,
            )
            .map_err(|e| e.to_string())?;
        let indices: Vec<_> = [0u16, 1, 2, 2, 1, 3]
            .iter()
            .flat_map(|v| v.to_ne_bytes())
            .collect();
        let quad_indices = owner
            .create_buffer_with_data("WR quad indices", &indices, wgt::BufferUsages::INDEX)
            .map_err(|e| e.to_string())?;
        let fallback = Image::new(
            &owner,
            1,
            1,
            wgt::TextureFormat::Rgba8Unorm,
            TextureFilter::Nearest,
            false,
        )?;
        let samplers = Samplers::new(&owner).map_err(|e| e.to_string())?;
        let mut result = Self {
            properties: RendererProperties::new(&owner),
            programs: ProgramStore::default(),
            textures: TextureStore::new(&owner),
            vertex_arrays: VertexArrayStore::default(),
            uploads: UploadBuffers::default(),
            instance_pool: InstancePool::default(),
            instances: InstanceArena::default(),
            output_instances: InstanceArena::default(),
            texture_uploads: TextureUploads::default(),
            encoder: None,
            ordered_commands: Vec::new(),
            #[cfg(target_os = "linux")]
            external_images: super::ExternalTextureRegistry::new(&owner).ok(),
            pass: None,
            samplers,
            tiles: TileCache::default(),
            replay: Replay::default(),
            primitives: PrimitivePipelines::default(),
            bindings: BindingCache::default(),
            projections: ProjectionCache::default(),
            pending_mipmaps: Vec::new(),
            copy_scratch: None,
            blit_pipelines: Default::default(),
            quad,
            quad_indices,
            fallback,
            surface: None,
            #[cfg(all(feature = "gecko", target_os = "linux"))]
            xrender: None,
            skipped_pass: false,
            frame: GpuFrameId::new(0),
            inside_frame: false,
            capture_pending: false,
            capture_this_frame: false,
            window_unchanged: false,
            submitted: 0,
            completed: 0,
            last_callback_submission: Arc::new(AtomicU64::new(0)),
            in_flight: VecDeque::new(),
            failure: OnceCell::new(),
            out_of_memory: Cell::new(false),
            warming_up: false,
            owner,
        };
        let encoder = Self::commands(&result.owner, &mut result.encoder)?;
        result
            .owner
            .upload_texture(
                encoder,
                &result.fallback.raw,
                0,
                bounds(&result.fallback),
                &[255; 4],
                None,
                0,
                None,
            )
            .map_err(|e| e.to_string())?;
        Ok(result)
    }
    pub fn failure(&self) -> Option<&str> {
        if !self.inside_frame {
            if let Some(error) = self.owner.failure() {
                if error.kind == wgt::error::ErrorType::OutOfMemory {
                    self.out_of_memory.set(true);
                }
                let _ = self.failure.set(error.to_string());
            }
        }
        self.failure.get().map(String::as_str)
    }
    pub fn operation<T>(&mut self, op: impl FnOnce(&mut Self) -> Result<T>) -> Option<T> {
        let result = op(self);
        self.record_result(result)
    }
    fn record_result<T>(&mut self, result: Result<T>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                let _ = self.failure.set(error);
                self.pass = None;
                self.instance_pool = InstancePool::default();
                self.instances = InstanceArena::default();
                self.output_instances = InstanceArena::default();
                self.texture_uploads = TextureUploads::default();
                self.bindings = BindingCache::default();
                self.projections = ProjectionCache::default();
                self.pending_mipmaps.clear();
                self.copy_scratch = None;
                self.tiles = TileCache::default();
                self.replay = Replay::default();
                self.primitives = PrimitivePipelines::default();
                self.ordered_commands.clear();
                #[cfg(target_os = "linux")]
                if let Some(native) = &self.external_images {
                    native.abort();
                    native.end_frame();
                }
                self.inside_frame = false;
                self.encoder = None;
                self.capture_pending = false;
                self.capture_this_frame = false;
                self.skipped_pass = false;
                self.textures.set_output(None);
                if let Some(surface) = &mut self.surface {
                    let _ = surface.discard();
                }
                None
            }
        }
    }
    pub(super) fn prepare_default_target(&mut self, target: DrawTarget) -> Result<bool> {
        if let DrawTarget::Default { .. } = target {
            if let Some(surface) = &mut self.surface {
                let (size, _) = TextureStore::default_target_viewport(target)?;
                let output = surface.acquire([size.width as u32, size.height as u32])?;
                let ready = output.is_some();
                self.textures.set_output(output);
                return Ok(ready);
            }
        }
        Ok(true)
    }
    fn drain(&mut self) -> Result<()> {
        if self.inside_frame {
            return Err("Vulkan surface lifecycle changes require a frame boundary".into());
        }
        if let Some(error) = self.failure().map(str::to_owned) {
            let _ = self.poll();
            return Err(error);
        }
        let index = self.submit()?;
        self.owner.wait_for(index).map_err(|e| e.to_string())?;
        self.completed = self.completed.max(index);
        self.poll()
    }
    fn commands<'a>(
        owner: &Device,
        encoder: &'a mut Option<Arc<core::command::CommandEncoder>>,
    ) -> Result<&'a Arc<core::command::CommandEncoder>> {
        if encoder.is_none() {
            *encoder = Some(
                owner
                    .create_command_encoder("WR commands")
                    .map_err(|e| e.to_string())?,
            );
        }
        Ok(encoder.as_ref().unwrap())
    }
    fn finish_encoder(&mut self) -> Option<Arc<core::command::CommandBuffer>> {
        self.finish_encoder_for_submit(false)
    }
    fn finish_encoder_for_submit(&mut self, present: bool) -> Option<Arc<core::command::CommandBuffer>> {
        let encoder = self.encoder.take()?;
        let surface = if present {
            self.surface.as_ref().and_then(|s| s.acquired_texture())
        } else {
            None
        };
        self.instances.seal(&mut self.instance_pool);
        self.output_instances.seal(&mut self.instance_pool);
        self.texture_uploads.arena.seal(&mut self.texture_uploads.pool);
        // These private commands use only unmapped, completed-before-reuse WR upload pages.
        // Bundles retain only WR-owned buffers and bindings, never transient imports.
        #[cfg(target_os = "linux")]
        if let Some(native) = &self.external_images {
            if let Some(commands) = native.finish_inline(&encoder, surface) {
                return Some(commands);
            }
        }
        Some(unsafe { encoder.finish_with_flushed_host_writes(&Default::default(), surface, None) })
    }

    fn collect_native_commands(&mut self) -> Result<()> {
        #[cfg(target_os = "linux")]
        if self.external_images.as_ref().is_some_and(|native| native.unordered()) {
            self.flush_pass(StoreOp::Store)?;
            let native = self.external_images.as_ref().unwrap();
            if native.can_inline() {
                let encoder = Self::commands(&self.owner, &mut self.encoder)?;
                native.order_at(encoder.wr_command_position());
            } else if let Some(barriers) = native.take_commands()? {
                if let Some(commands) = self.finish_encoder() {
                    self.ordered_commands.push(commands);
                }
                self.ordered_commands.push(barriers);
            }
        }
        Ok(())
    }
    pub(super) fn poll(&mut self) -> Result<()> {
        #[cfg(target_os = "linux")]
        match &self.external_images {
            Some(native) => native.poll()?,
            None => {
                self.owner.poll().map_err(|e| e.to_string())?;
            }
        }
        #[cfg(not(target_os = "linux"))]
        self.owner.poll().map_err(|e| e.to_string())?;
        #[cfg(all(target_os = "linux", feature = "shared-webgpu"))]
        if let Some(native) = &self.external_images {
            let bindings = &mut self.bindings;
            native.drain_retired_shared_views(|view| bindings.forget_view_key(view));
        }
        let observed = self.last_callback_submission.load(Ordering::Acquire);
        while self
            .in_flight
            .front()
            .is_some_and(|entry| entry.submission <= observed || entry.tail <= self.completed)
        {
            self.completed = self.completed.max(self.in_flight.pop_front().unwrap().tail);
        }
        Ok(())
    }
    pub(super) fn completed_submission(&self) -> core::SubmissionIndex {
        let observed = self.last_callback_submission.load(Ordering::Acquire);
        self.in_flight
            .iter()
            .rev()
            .find(|entry| entry.submission <= observed)
            .map_or(self.completed, |entry| self.completed.max(entry.tail))
    }
    pub(super) fn submit(&mut self) -> Result<core::SubmissionIndex> {
        self.submit_inner(false)
    }
    fn submit_inner(&mut self, present: bool) -> Result<core::SubmissionIndex> {
        if let Some(error) = self.failure.get() {
            return Err(error.clone());
        }
        self.flush_pass(StoreOp::Store)?;
        if self.in_flight.len() >= 2 {
            self.poll()?;
        }
        #[cfg(target_os = "linux")]
        let retiring = self
            .external_images
            .as_ref()
            .is_some_and(|native| !native.is_attached());
        #[cfg(not(target_os = "linux"))]
        let retiring = false;
        // Warmup submits one small offscreen pass per job. Poll for
        // completed work, but never wait for a frame slot during warmup.
        if !self.warming_up && !retiring && self.in_flight.len() >= 2 {
            let index = self.in_flight.pop_front().unwrap().tail;
            self.owner.wait_for(index).map_err(|e| e.to_string())?;
            self.completed = self.completed.max(index);
        }
        self.collect_native_commands()?;
        let mut commands = std::mem::take(&mut self.ordered_commands);
        #[cfg(all(feature = "gecko", target_os = "linux"))]
        // Offscreen warmup draws never access pictures held by XRender.
        if let (false, Some(xr)) = (self.warming_up, &mut self.xrender) {
            xr.acquire(&self.owner, &mut commands)?;
            if present && xr.queued {
                xr.prepare_release(Self::commands(&self.owner, &mut self.encoder)?);
            }
        }
        if let Some(buffer) = self.finish_encoder_for_submit(present && commands.is_empty()) {
            commands.push(buffer);
        }
        #[cfg(all(feature = "gecko", target_os = "linux"))]
        if let Some(xr) = self.xrender.as_mut().filter(|xr| present && xr.queued) {
            xr.release(&self.owner, &mut commands)?;
        }
        #[cfg(target_os = "linux")]
        let index = if let Some(native) = self.external_images.as_ref().filter(|n| n.recording_work()) {
            // Native image batches carry their own wait, signal and return protocol.
            native.submit(&commands)?
        } else {
            #[cfg(feature = "gecko")]
            let publish = self.xrender.as_mut().filter(|xr| present && xr.queued)
                .and_then(|xr| xr.submit_pictures(&commands));
            #[cfg(not(feature = "gecko"))]
            let publish: Option<Result<core::SubmissionIndex>> = None;
            match publish {
                Some(index) => index?,
                None => self.owner.submit(&commands).map_err(|e| e.to_string())?,
            }
        };
        #[cfg(not(target_os = "linux"))]
        let index = self.owner.submit(&commands).map_err(|e| e.to_string())?;
        commands.clear();
        self.ordered_commands = commands;
        self.instance_pool.submitted();
        self.texture_uploads.pool.submitted();
        if present {
            if let Some(surface) = &mut self.surface {
                if surface.has_output() {
                    self.textures.set_output(None);
                    surface.present()?;
                }
            }
        }
        let index = self.track_submission(index)?;
        Ok(index)
    }
    fn track_submission(
        &mut self,
        submission: core::SubmissionIndex,
    ) -> Result<core::SubmissionIndex> {
        let observed = self.last_callback_submission.clone();
        let queue_access = self.owner.queue_access();
        // The callback can run before registration returns the tail. It reports the
        // earlier submission index, which identifies the tail stored in `in_flight`.
        let tail = self
            .owner
            .queue
            .on_submitted_work_done(Box::new(move || {
                observed.fetch_max(submission, Ordering::Release);
            }))
            .unwrap_or(submission);
        drop(queue_access);
        self.owner.check().map_err(|e| e.to_string())?;
        self.submitted = tail;
        self.in_flight
            .push_back(InFlightSubmission { submission, tail });
        #[cfg(all(
            target_os = "linux",
            any(
                feature = "descriptor-heap-diagnostics",
                wr_descriptor_heap_diagnostics
            )
        ))]
        if let Some(stats) = self.owner.raw_device().wr_descriptor_heap_stats() {
            eprintln!("WR_HEAP_DIAGNOSTIC frame={} heap_draws={} legacy_draws={} heap_binds={} legacy_binds={} pages={} live_slots={}",
                self.frame.0, stats.heap_draws, stats.legacy_draws, stats.heap_binds, stats.legacy_binds, stats.pages, stats.live_slots);
        }
        Ok(tail)
    }
    pub fn begin_frame(&mut self) -> Result<GpuFrameId> {
        if self.inside_frame {
            return Err("A Vulkan frame is already active".into());
        }
        #[cfg(all(feature = "gecko", target_os = "linux"))]
        if let Some(xr) = &self.xrender {
            xr.begin()?;
        }
        self.poll()?;
        self.frame = GpuFrameId::new(
            self.frame
                .0
                .checked_add(1)
                .ok_or("Vulkan frame identifiers exhausted")?,
        );
        self.inside_frame = true;
        self.capture_this_frame = std::mem::take(&mut self.capture_pending);
        self.window_unchanged = false;
        #[cfg(target_os = "linux")]
        if let Some(native) = &self.external_images {
            native.begin_frame();
        }
        if let Some(surface) = &mut self.surface {
            surface.begin_frame();
        }
        self.programs.unbind();
        self.vertex_arrays.unbind();
        self.bindings.retire(self.frame.0);
        self.replay.retire(self.frame.0);
        self.textures.begin_frame(self.frame);
        Ok(self.frame)
    }
    fn has_recorded_work(&self) -> bool {
        #[cfg(target_os = "linux")]
        let native_work = self
            .external_images
            .as_ref()
            .is_some_and(|native| native.recording_work());
        #[cfg(not(target_os = "linux"))]
        let native_work = false;
        self.encoder.is_some() || !self.ordered_commands.is_empty() || native_work
    }
    pub fn end_frame(&mut self) -> Result<core::SubmissionIndex> {
        if !self.inside_frame || self.pass.is_some() || self.skipped_pass {
            return Err("Vulkan frame has unfinished passes".into());
        }
        let capture = std::mem::take(&mut self.capture_this_frame);
        let had_output = self.surface.as_ref().is_some_and(|s| s.has_output());
        let snapshot = if capture && self.surface.as_ref().is_some_and(|s| s.snapshot_enabled()) {
            let encoder = Self::commands(&self.owner, &mut self.encoder)?;
            Some(self.surface.as_ref().unwrap().snapshot(encoder)?)
        } else {
            None
        };
        // A skipped window needs no new queue serial. Offscreen commands
        // and native ownership transfers still require a real submission.
        let skip = self.window_unchanged && !had_output && !capture && !self.has_recorded_work();
        let index = if skip {
            self.submitted
        } else {
            self.submit_inner(true)?
        };
        #[cfg(all(feature = "gecko", target_os = "linux"))]
        if let Some(xr) = self.xrender.as_mut().filter(|xr| xr.queued) {
            xr.present(&self.owner, (!skip).then_some(index))?;
            self.surface.as_mut().unwrap().outcome = Some(PresentResult::Presented);
        }
        if had_output || (capture && self.surface.is_some()) {
            let presented = self
                .surface
                .as_ref()
                .is_some_and(|s| s.outcome == Some(PresentResult::Presented));
            self.textures
                .set_output(if presented { snapshot } else { None });
        }
        self.inside_frame = false;
        #[cfg(target_os = "linux")]
        if let Some(native) = &self.external_images {
            native.end_frame();
        }
        Ok(index)
    }
    pub fn finish_resource_work(&mut self) -> Result<core::SubmissionIndex> {
        if !self.inside_frame || self.skipped_pass {
            return Err("Invalid Vulkan resource-only frame finish".into());
        }
        self.collect_native_commands()?;
        let index = if self.has_recorded_work() {
            self.submit_inner(false)?
        } else {
            self.poll()?;
            self.submitted
        };
        self.textures.set_output(None);
        if let Some(surface) = &mut self.surface {
            surface.discard()?;
        }
        self.inside_frame = false;
        #[cfg(target_os = "linux")]
        if let Some(native) = &self.external_images {
            native.end_frame();
        }
        Ok(index)
    }
    pub fn begin_render_pass(&mut self, descriptor: &RenderPassDescriptor) -> Result<()> {
        if !self.inside_frame || self.pass.is_some() || self.skipped_pass {
            return Err("Invalid Vulkan render-pass nesting".into());
        }
        if !self.prepare_default_target(descriptor.target)? {
            self.skipped_pass = true;
            return Ok(());
        }
        let (color, depth, viewport) = self.textures.draw_target(descriptor.target)?;
        if matches!(descriptor.depth_load, LoadOp::Clear(_)) && depth.is_none() {
            return Err("Depth clear requires an attachment".into());
        }
        let viewport = viewport.unwrap_or_else(|| bounds(&color));
        self.textures.clear_color_bindings();
        let target_bounds = bounds(&color);
        let deferred = (self.surface.is_some() && depth.is_none() && viewport == target_bounds
            && matches!(descriptor.target, DrawTarget::Default { .. }))
            .then(|| self.replay.take_scratch());
        self.pass = Some(Pass {
            deferred,
            color,
            depth,
            viewport,
            level: 0,
            bounds: target_bounds,
            descriptor: *descriptor,
            scissor: None,
            started: false,
            native: None,
            state: InlineDrawState::default(),
            #[cfg(test)]
            pending: Vec::new(),
        });
        Ok(())
    }
    pub fn end_render_pass(&mut self, depth_store: StoreOp) -> Result<()> {
        if std::mem::take(&mut self.skipped_pass) {
            return Ok(());
        }
        if self.pass.is_none() {
            return Err("No Vulkan render pass is active".into());
        }
        self.flush_pass(depth_store)?;
        self.pass = None;
        Ok(())
    }
    fn flush_pass(&mut self, depth_store: StoreOp) -> Result<()> {
        self.flush_mipmaps()?;
        let Some(pass) = &self.pass else { return Ok(()); };
        // Partial depth clears use LOAD. Discarding between them makes core
        // initialize the entire attachment before the next partial clear.
        let discard_depth = depth_store == StoreOp::Discard
            && pass.depth.is_some()
            && !matches!((pass.descriptor.depth_load, pass.descriptor.render_area),
                (LoadOp::Clear(_), Some(area)) if area != pass.bounds);
        if pass.started && pass.native.is_none() && !discard_depth {
            return Ok(());
        }
        self.ensure_render_pass()?;
        if self.pass.as_ref().unwrap().deferred.is_some() {
            self.flush_deferred(true);
        }
        let pass = self.pass.as_mut().unwrap();
        let mut native = pass.native.take().unwrap();
        if discard_depth {
            native.set_depth_store_op(wgt::StoreOp::Discard);
        }
        native.end();
        pass.state = InlineDrawState::default();
        #[cfg(test)]
        pass.pending.clear();
        Ok(())
    }

    fn ensure_render_pass(&mut self) -> Result<()> {
        if self.pass.as_ref().is_some_and(|p| p.native.is_some()) {
            return Ok(());
        }
        self.flush_mipmaps()?;
        let mut pass = self.pass.take().ok_or("No Vulkan render pass is active")?;
        let full = pass.bounds;
        let area = pass
            .descriptor
            .render_area
            .unwrap_or(full)
            .intersection(&full)
            .unwrap_or_else(DeviceIntRect::zero);
        let whole = area == full && pass.viewport == full;
        let color_load = if pass.started {
            LoadOp::Load
        } else {
            pass.descriptor.color_load
        };
        let depth_load = if pass.started {
            LoadOp::Load
        } else {
            pass.descriptor.depth_load
        };
        let initial_clear = if !whole && !pass.started {
            let color = match color_load { LoadOp::Clear(c) => Some(c), _ => None };
            let depth = match depth_load { LoadOp::Clear(d) => Some(d), _ => None };
            Self::clear_command(&pass, area, color, depth)?
        } else {
            None
        };
        let encoder = Self::commands(&self.owner, &mut self.encoder)?;
        let attachments = [Some(core::command::RenderPassColorAttachment {
            view: pass.color.levels[pass.level as usize].clone(),
            depth_slice: None,
            resolve_target: None,
            load_op: match color_load {
                LoadOp::Clear(c) if whole => wgt::LoadOp::Clear(wgt::Color {
                    r: c[0] as f64, g: c[1] as f64, b: c[2] as f64, a: c[3] as f64,
                }),
                LoadOp::DontCare if whole => wgt::LoadOp::Clear(wgt::Color::TRANSPARENT),
                _ => wgt::LoadOp::Load,
            },
            store_op: wgt::StoreOp::Store,
        })];
        let native = encoder.begin_render_pass(core::command::ResolvedRenderPassDescriptor {
            label: Some("WR render pass".into()),
            color_attachments: Cow::Borrowed(&attachments),
            depth_stencil_attachment: pass.depth.as_ref().map(|depth| {
                core::command::RenderPassDepthStencilAttachment {
                    view: depth.levels[0].clone(),
                    depth: core::command::PassChannel {
                        load_op: Some(match depth_load {
                            LoadOp::Clear(d) if whole => wgt::LoadOp::Clear(Some(d)),
                            LoadOp::DontCare => wgt::LoadOp::Clear(Some(1.0)),
                            _ => wgt::LoadOp::Load,
                        }),
                        store_op: Some(wgt::StoreOp::Store),
                        read_only: false,
                    },
                    stencil: core::command::PassChannel {
                        load_op: None,
                        store_op: None,
                        read_only: true,
                    },
                }
            }),
            ..Default::default()
        });
        pass.native = Some(native);
        // Core/HAL initialize these to the attachment extent for every native pass.
        pass.state.viewport_set = pass.viewport == full;
        pass.state.scissor = Some(full);
        pass.started = true;
        if let Some(clear) = initial_clear {
            Self::record_clear(&mut pass, clear);
        }
        self.pass = Some(pass);
        Ok(())
    }

    fn record_clear(pass: &mut Pass, clear: Clear) {
        let Clear { rect, color, depth } = clear;
        pass.native.as_mut().unwrap().clear_attachments(
            color.map(|c| wgt::Color {
                r: c[0] as f64, g: c[1] as f64, b: c[2] as f64, a: c[3] as f64,
            }),
            depth,
            core::command::Rect {
                x: rect.min.x as u32, y: rect.min.y as u32,
                w: rect.width() as u32, h: rect.height() as u32,
            },
        );
        #[cfg(test)]
        pass.pending.push(PassCommand::Clear { rect, color, depth });
    }

    fn record_draw(&mut self, draw: Draw) -> Result<()> {
        self.ensure_render_pass()?;
        if self.pass.as_ref().unwrap().deferred.is_some() {
            self.flush_deferred(false);
        }
        self.record_inline(draw);
        Ok(())
    }

    fn record_inline(&mut self, draw: Draw) {
        let pass = self.pass.as_mut().unwrap();
        #[cfg(test)]
        pass.pending.push(PassCommand::Draw(draw.clone()));
        let native = pass.native.as_mut().unwrap();
        let state = &mut pass.state;
            let pipeline = Arc::as_ptr(&draw.pipeline.raw);
            let pipeline_changed = state.pipeline.replace(pipeline) != Some(pipeline);
            if pipeline_changed {
                native.set_pipeline(draw.pipeline.raw.clone());
            }
            let binding = Arc::as_ptr(&draw.bindings);
            if state.binding != Some(binding) {
                native.set_bind_group(
                    0,
                    Some(draw.bindings),
                    if draw.pipeline.prepared.layouts.projection_dynamic { &[0] } else { &[] },
                );
                state.binding = Some(binding);
            }
            if let Some(group) = draw.tile_textures {
                let binding = Arc::as_ptr(&group);
                if state.tile_textures != Some(binding) {
                    native.set_bind_group(1, Some(group), &[]);
                    state.tile_textures = Some(binding);
                }
            }
            if !state.viewport_set {
                native.set_viewport(
                    pass.viewport.min.x as f32, pass.viewport.min.y as f32,
                    pass.viewport.width() as f32, pass.viewport.height() as f32,
                    0.0, 1.0,
                );
                state.viewport_set = true;
            }
            if state.scissor.replace(draw.scissor) != Some(draw.scissor) {
                native.set_scissor_rect(
                    draw.scissor.min.x as u32,
                    draw.scissor.min.y as u32,
                    draw.scissor.width() as u32,
                    draw.scissor.height() as u32,
                );
            }
            let indexed = match draw.geometry {
                DrawGeometry::Quad => {
                    if !state.quad_bound {
                        native.set_vertex_buffer(0, Some(self.quad.clone()), 0, None);
                        native.set_index_buffer(
                            self.quad_indices.clone(), wgt::IndexFormat::Uint16, 0, None,
                        );
                    }
                    state.quad_bound = true;
                    true
                }
                DrawGeometry::Custom { vertices, indices } => {
                    native.set_vertex_buffer(0, Some(vertices), 0, None);
                    state.quad_bound = false;
                    if let Some((indices, format)) = indices {
                        native.set_index_buffer(indices, format, 0, None);
                        true
                    } else {
                        false
                    }
                }
            };
            if let Some(instances) = draw.instances {
                native.set_vertex_buffer(
                    1,
                    Some(instances.buffer),
                    instances.offset,
                    Some(instances.size),
                );
            }
            if indexed {
                native.draw_indexed(draw.count, draw.instance_count, draw.first, 0, 0);
            } else {
                native.draw(draw.count, draw.instance_count, draw.first, 0);
            }
    }
    fn clear_command(
        pass: &Pass,
        rect: DeviceIntRect,
        color: Option<[f32; 4]>,
        mut depth: Option<f32>,
    ) -> Result<Option<Clear>> {
        if depth.is_some_and(|d| !(0.0..=1.0).contains(&d))
            || (depth.is_some() && pass.depth.is_none())
        {
            return Err("Invalid Vulkan depth clear".into());
        }
        let Some(rect) = rect.intersection(&pass.bounds) else { return Ok(None); };
        if !pass.started
            && matches!(pass.descriptor.depth_load, LoadOp::DontCare)
            && depth == Some(1.0)
        {
            depth = None;
        }
        Ok((color.is_some() || depth.is_some())
            .then_some(Clear { rect, color, depth }))
    }
    pub fn clear_target(
        &mut self,
        color: Option<[f32; 4]>,
        depth: Option<f32>,
        rect: Option<FramebufferIntRect>,
    ) -> Result<()> {
        if self.skipped_pass {
            return Ok(());
        }
        let pass = self.pass.as_ref().ok_or("No Vulkan render pass is active")?;
        let rect = rect.map(|r| r.cast_unit()).unwrap_or(pass.bounds);
        if let Some(clear) = Self::clear_command(pass, rect, color, depth)? {
            self.ensure_render_pass()?;
            self.flush_deferred(false);
            Self::record_clear(self.pass.as_mut().unwrap(), clear);
        }
        Ok(())
    }
    pub fn draw(
        &mut self,
        first: i32,
        count: i32,
        instances: i32,
        base: u32,
        index_format: Option<wgt::IndexFormat>,
        topology: wgt::PrimitiveTopology,
        instance_data: Option<(&Buffer, &[u8])>,
    ) -> Result<()> {
        if self.skipped_pass {
            return Ok(());
        }
        let pass = self
            .pass
            .as_ref()
            .ok_or("No Vulkan render pass is active")?;
        if first < 0 || count < 0 || instances < 0 {
            return Err("Negative Vulkan draw range".into());
        }
        if count == 0 || instances == 0 {
            return Ok(());
        }
        let Some(scissor) = pass
            .scissor
            .unwrap_or(pass.bounds)
            .intersection(&pass.bounds)
        else {
            return Ok(());
        };
        let pipeline = self
            .programs
            .pipeline(
                &self.owner,
                pass.color.format(),
                pass.depth.is_some(),
                topology,
            )
            .map_err(|e| e.to_string())?;
        let program = self.programs.current()?;
        let mut textures = smallvec::SmallVec::<[_; 8]>::new();
        let mut transient = false;
        for (binding, slot) in program.shader.textures.iter().zip(&program.slots) {
            let resource = self
                .textures
                .binding(*slot)
                .ok_or("Invalid Vulkan texture slot")?;
            let (image, filter, external) = match resource {
                Some(resource) => resource,
                None if matches!(
                    binding.name,
                    "sColor0" | "sColor1" | "sColor2" | "sClipMask"
                ) =>
                {
                    (self.fallback.as_ref(), TextureFilter::Nearest, false)
                }
                None => return Err(format!("Missing Vulkan texture {}", binding.name)),
            };
            if Arc::ptr_eq(&image.raw, &pass.color.raw)
                || pass
                    .depth
                    .as_ref()
                    .is_some_and(|d| Arc::ptr_eq(&image.raw, &d.raw))
            {
                return Err("Vulkan draw attachment feedback is unsupported".into());
            }
            transient |= external;
            textures.push((Cow::Borrowed(&image.sampled), filter));
        }
        let snapshot = if program.shader.projection_stages != 0 {
            let mut snapshot = program.projection.borrow_mut();
            if snapshot.is_none() {
                *snapshot = Some(self.projections.get(&self.owner, &program.transform.get())?);
            }
            Some(snapshot)
        } else {
            None
        };
        let uniform = snapshot.as_deref().and_then(Option::as_ref);
        let bindings = self.bindings.get(&pipeline, uniform, &textures, &self.samplers, self.frame.0, transient)?;
        drop(textures);
        drop(snapshot);
        let vertex_arrays = &self.vertex_arrays;
        let array = vertex_arrays
            .bound
            .and_then(|id| vertex_arrays.arrays.get(&id))
            .ok_or("No Vulkan vertex array is bound")?;
        array.validate_layout(pipeline.shader)?;
        let (geometry, instance_buffer, first) = if pipeline.instance_stride != 0 {
            if array.divisor != 1
                || count != 6
                || index_format != Some(wgt::IndexFormat::Uint16)
                || first != 0
            {
                return Err("Vulkan instanced draws require canonical indexed quads".into());
            }
            let data = array
                .instances
                .and_then(|id| vertex_arrays.buffers.get(&id))
                .ok_or("Missing Vulkan instance buffer")?;
            let start = u64::from(base)
                .checked_mul(pipeline.instance_stride)
                .ok_or("Vulkan instance offset overflow")?;
            let end = u64::from(instances as u32)
                .checked_mul(pipeline.instance_stride)
                .and_then(|n| n.checked_add(start))
                .ok_or("Vulkan instance range overflow")?;
            let source = if let Some((buffer, bytes)) = instance_data {
                self.vertex_arrays.buffer_data(buffer)?;
                if array.instances != Some(buffer.id) {
                    return Err("Vulkan streaming buffer does not match the vertex array".into());
                }
                bytes
            } else {
                &data.bytes
            };
            let bytes = source
                .get(
                    usize::try_from(start).map_err(|e| e.to_string())?
                        ..usize::try_from(end).map_err(|e| e.to_string())?,
                )
                .ok_or("Vulkan draw exceeds instance data")?;
            let instance_buffer = self
                .instances
                .for_draw(&mut self.output_instances, pass, self.surface.is_some())
                .append(&self.owner, &mut self.instance_pool, bytes)?;
            (DrawGeometry::Quad, Some(instance_buffer), 0)
        } else {
            if instance_data.is_some() {
                return Err("Vulkan streaming draws require an instanced shader".into());
            }
            let bytes = &self
                .vertex_arrays
                .buffers
                .get(&array.vertices)
                .ok_or("Missing Vulkan vertices")?
                .bytes;
            let vertex = self
                .owner
                .create_buffer_with_data(
                    "WR debug vertex snapshot",
                    bytes,
                    wgt::BufferUsages::VERTEX,
                )
                .map_err(|e| e.to_string())?;
            let indices = if let Some(format) = index_format {
                let bytes = &array
                    .indices
                    .and_then(|id| vertex_arrays.buffers.get(&id))
                    .ok_or("Missing Vulkan indices")?
                    .bytes;
                Some((
                    self.owner
                        .create_buffer_with_data(
                            "WR debug index snapshot",
                            bytes,
                            wgt::BufferUsages::INDEX,
                        )
                        .map_err(|e| e.to_string())?,
                    format,
                ))
            } else {
                None
            };
            (DrawGeometry::Custom { vertices: vertex, indices }, None, first as u32)
        };
        let draw = Draw {
            pipeline,
            bindings,
            tile_textures: None,
            geometry,
            instances: instance_buffer,
            first,
            count: count as u32,
            instance_count: instances as u32,
            scissor,
        };
        if transient {
            self.record_draw(draw)
        } else {
            self.record_composite(draw)
        }
    }
    pub fn upload_texture_region(
        &mut self,
        texture: &Texture,
        rect: DeviceIntRect,
        stride: Option<i32>,
        format: Option<ImageFormat>,
        data: &[u8],
    ) -> Result<()> {
        if self.pass.as_ref().is_some_and(|p| !p.started || p.native.is_some()) {
            self.flush_pass(StoreOp::Store)?;
        }
        let image = self.textures.image(texture)?;
        let encoder = Self::commands(&self.owner, &mut self.encoder)?;
        self.owner
            .upload_texture_pooled(encoder, &image.raw, 0, rect, data, stride, 0, format, Some(&mut self.texture_uploads))
            .map_err(|e| e.to_string())?;
        self.schedule_mipmaps(image);
        Ok(())
    }
    pub fn upload_texture_immediate(&mut self, texture: &Texture, data: &[u8]) -> Result<()> {
        self.upload_texture_region(
            texture,
            DeviceIntRect::from_size(texture.size),
            None,
            None,
            data,
        )
    }
    pub fn flush_upload_buffer(
        &mut self,
        buffer: &TransferBuffer,
        mapping: &UploadBufferMapping,
        used: usize,
        chunks: &[UploadChunk<'_>],
    ) -> Result<()> {
        if !chunks.is_empty() && self.pass.as_ref().is_some_and(|p| !p.started || p.native.is_some()) {
            self.flush_pass(StoreOp::Store)?;
        }
        let encoder = Self::commands(&self.owner, &mut self.encoder)?;
        let bytes = self.uploads.flush(buffer, mapping, used)?;
        let mut images = Vec::new();
        for chunk in chunks {
            let image = self.textures.image(chunk.texture)?;
            self.owner
                .upload_texture_pooled(
                    encoder,
                    &image.raw,
                    0,
                    chunk.rect,
                    bytes,
                    chunk.stride,
                    i32::try_from(chunk.offset).map_err(|e| e.to_string())?,
                    chunk.format_override,
                    Some(&mut self.texture_uploads),
                )
                .map_err(|e| e.to_string())?;
            if !images.iter().any(|i| Arc::ptr_eq(i, &image)) {
                images.push(image);
            }
        }
        for image in images {
            self.schedule_mipmaps(image);
        }
        Ok(())
    }
    #[cfg(all(feature = "capture", target_os = "linux"))]
    pub(super) fn capture_external(
        &mut self,
        handle: api::ExternalTextureHandle,
        descriptor: &api::ImageDescriptor,
    ) -> Result<Vec<u8>> {
        let id = u32::try_from(handle.0).map_err(|_| "Invalid native texture handle")?;
        let native = self
            .external_images
            .as_ref()
            .ok_or("Native images unavailable")?;
        let image = native.image(id)?;
        let opaque = native.is_opaque(id)?;
        if image.raw.descriptor().size.width != descriptor.size.width as u32
            || image.raw.descriptor().size.height != descriptor.size.height as u32
        {
            return Err("Native capture descriptor does not match allocation".into());
        }
        let length = usize::try_from(descriptor.size.width)
            .ok()
            .and_then(|w| {
                usize::try_from(descriptor.size.height)
                    .ok()
                    .and_then(|h| w.checked_mul(h))
            })
            .and_then(|area| area.checked_mul(4))
            .ok_or("Native capture length overflow")?;
        let rect = DeviceIntRect::from_size(descriptor.size);
        let restore_sampling = image
            .raw
            .descriptor()
            .usage
            .contains(wgt::TextureUsages::COPY_SRC);
        let image = if restore_sampling {
            image
        } else {
            self.flush_pass(StoreOp::Store)?;
            self.collect_native_commands()?;
            let scratch = Image::new(
                &self.owner,
                descriptor.size.width as u32,
                descriptor.size.height as u32,
                wgt::TextureFormat::Rgba8Unorm,
                TextureFilter::Nearest,
                true,
            )?;
            self.blit_level(
                image,
                0,
                scratch.clone(),
                0,
                rect,
                rect,
                TextureFilter::Nearest,
            )?;
            scratch
        };
        let mut pixels = vec![0; length];
        self.capture_image(
            image,
            rect,
            descriptor.format,
            &mut pixels,
            restore_sampling,
        )?;
        if opaque {
            for pixel in pixels.chunks_exact_mut(4) {
                pixel[3] = 255;
            }
        }
        Ok(pixels)
    }
    pub(super) fn capture_into(
        &mut self,
        image: Arc<Image>,
        rect: DeviceIntRect,
        format: ImageFormat,
        output: &mut [u8],
    ) -> Result<()> {
        self.capture_image(image, rect, format, output, false)
    }
    fn capture_image(
        &mut self,
        image: Arc<Image>,
        rect: DeviceIntRect,
        format: ImageFormat,
        output: &mut [u8],
        restore_sampling: bool,
    ) -> Result<()> {
        self.flush_pass(StoreOp::Store)?;
        self.collect_native_commands()?;
        let encoder = Self::commands(&self.owner, &mut self.encoder)?;
        let readback = self
            .owner
            .encode_readback(encoder, &image.raw, 0, rect, Some(format))
            .map_err(|e| e.to_string())?;
        if restore_sampling {
            encoder.transition_resources(
                std::iter::empty(),
                std::iter::once(wgt::TextureTransition {
                    texture: image.raw.clone(),
                    selector: None,
                    state: wgt::TextureUses::RESOURCE,
                }),
            );
        }
        let index = self.submit()?;
        readback
            .map(&self.owner, index)
            .map_err(|e| e.to_string())?
            .wait_into(&self.owner, output)
            .map_err(|e| e.to_string())
    }
}

#[path = "texture_blit.rs"]
mod texture_blit;

#[cfg(test)]
#[path = "instance_tests.rs"]
mod instance_tests;

#[path = "gpu_backend.rs"]
mod backend;

#[cfg(test)]
#[path = "render_device_tests.rs"]
mod tests;
