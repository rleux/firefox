/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use super::images::Image;
use super::native_access::{NativeAccess, NativeReturn, Prepare, ReturnKind, ReturnStatus};
use super::native_submit::{NativeSignal, NativeWait};
use super::{core, hal, wgt, Device, DmaBufImage, SharedTimeline, SyncFileWait};
use api::ExternalTextureHandle;
use ash::vk;
use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::{HashMap, VecDeque},
    convert::TryFrom,
    os::fd::{AsRawFd, BorrowedFd, OwnedFd},
    rc::{Rc, Weak},
    sync::Arc,
};

// X11-readable WebGPU exports use FOREIGN ownership like WebGL, but
// preserve the Vulkan producer's timeline and submitted-return protocol.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Producer {
    Vulkan,
    WebGL,
    XRenderCanvas,
}

pub struct NativeImage {
    allocation: Arc<DmaBufImage>,
    producer: Producer,
    access: RefCell<NativeAccess>,
    raw: OnceCell<Arc<core::resource::Texture>>,
    normal: OnceCell<Arc<Image>>,
    opaque: OnceCell<Arc<Image>>,
    released: Rc<SharedTimeline>,
    last_return: Cell<u64>,
    receipt: RefCell<Option<PendingExternalRelease>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalReleaseStatus {
    Pending,
    Submitted(u64),
    Complete,
    Abandoned,
}

struct ReturnRecord {
    owner: Arc<Device>,
    timeline: Rc<SharedTimeline>,
    state: RefCell<NativeReturn>,
    core_done: OnceCell<Arc<std::sync::atomic::AtomicBool>>,
    value: u64,
}

#[derive(Clone)]
pub struct PendingExternalRelease(Rc<ReturnRecord>);
impl PendingExternalRelease {
    pub fn value(&self) -> u64 {
        self.0.value
    }
    /// Read the completion proof already published by the registry. Never
    /// poll the device or query a timeline while preparing another frame.
    pub fn is_complete(&self) -> bool {
        self.0.state.borrow().complete()
    }
    pub fn status(&self) -> ExternalReleaseStatus {
        if self.is_complete() {
            return ExternalReleaseStatus::Complete;
        }
        let healthy = self.0.owner.poll().is_ok();
        let value = self
            .0
            .timeline
            .current_value()
            .map(|value| {
                if self
                    .0
                    .core_done
                    .get()
                    .is_some_and(|done| done.load(std::sync::atomic::Ordering::Acquire))
                {
                    value
                } else {
                    0
                }
            })
            .map_err(|_| ());
        match self.0.state.borrow_mut().status(healthy, value) {
            ReturnStatus::Pending => ExternalReleaseStatus::Pending,
            ReturnStatus::Submitted(value) => ExternalReleaseStatus::Submitted(value),
            ReturnStatus::Complete => ExternalReleaseStatus::Complete,
            ReturnStatus::Abandoned => ExternalReleaseStatus::Abandoned,
        }
    }
}

impl NativeImage {
    #[cfg(test)]
    pub(crate) fn test_native_identities(&self) -> (usize, Option<usize>) {
        (
            Arc::as_ptr(&self.allocation) as usize,
            self.raw.get().map(|raw| Arc::as_ptr(raw) as usize),
        )
    }
    #[cfg(test)]
    pub(crate) fn test_is_wrapped(&self) -> bool {
        self.raw.get().is_some()
    }

    pub fn has_access(&self) -> bool {
        self.access.borrow().has_access()
    }
    pub fn descriptor(&self) -> &super::DmaBufImageDescriptor {
        self.allocation.descriptor()
    }
    pub fn return_timeline(&self) -> &Rc<SharedTimeline> {
        &self.released
    }
    pub fn last_release(&self) -> Option<PendingExternalRelease> {
        self.receipt.borrow().clone()
    }

    fn wrap(&self) -> Result<(), String> {
        let owner = &self.allocation.owner;
        let d = self.descriptor();
        let mut usage = wgt::TextureUsages::TEXTURE_BINDING;
        if d.usage.contains(wgt::TextureUses::COPY_SRC) {
            usage |= wgt::TextureUsages::COPY_SRC;
        }
        let desc = core::resource::TextureDescriptor {
            label: Some("WR initialized native image".into()),
            size: wgt::Extent3d {
                width: d.size[0],
                height: d.size[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgt::TextureDimension::D2,
            format: d.format,
            usage,
            texture_binding_view_dimension: None,
            view_formats: Vec::new(),
        };
        let (raw, error) = unsafe {
            owner.device.create_texture_from_hal(
                self.allocation.hal_texture(),
                &desc,
                wgt::TextureUses::RESOURCE,
                true,
            )
        };
        if let Some(error) = error {
            return Err(error.to_string());
        }
        self.access.borrow_mut().wrapped().map_err(str::to_owned)?;
        self.raw
            .set(raw)
            .map_err(|_| "Native image wrapped twice")?;
        Ok(())
    }
    fn image(&self, opaque: bool) -> Result<Arc<Image>, String> {
        let cache = if opaque { &self.opaque } else { &self.normal };
        if let Some(image) = cache.get() {
            return Ok(image.clone());
        }
        let owner = &self.allocation.owner;
        if opaque
            && !owner
                .features()
                .contains(wgt::Features::TEXTURE_COMPONENT_SWIZZLE)
        {
            return Err("Opaque native sampling needs component swizzle support".into());
        }
        let raw = self
            .raw
            .get()
            .ok_or("Native image initialization is pending")?
            .clone();
        let sampled = raw.create_view(&core::resource::TextureViewDescriptor {
            swizzle: if opaque {
                wgt::TextureComponentSwizzle {
                    a: wgt::ComponentSwizzle::One,
                    ..Default::default()
                }
            } else {
                Default::default()
            },
            ..Default::default()
        });
        let image = Arc::new(Image {
            raw,
            sampled: sampled.clone(),
            levels: smallvec::smallvec![sampled],
            filter: super::TextureFilter::Linear,
        });
        let _ = cache.set(image.clone());
        Ok(image)
    }
}

struct Operation {
    image: Rc<NativeImage>,
    initial: bool,
    release: Option<Weak<ReturnRecord>>,
}
impl Drop for Operation {
    fn drop(&mut self) {
        if let Some(receipt) = self.release.as_ref().and_then(Weak::upgrade) {
            receipt.state.borrow_mut().cancel_recording();
        }
    }
}
struct InFlight {
    point: u64,
    submission: core::SubmissionIndex,
    core_done: Arc<std::sync::atomic::AtomicBool>,
    operations: Vec<Operation>,
    _waits: Vec<(Rc<SharedTimeline>, u64)>,
    _binary_waits: Vec<Arc<SyncFileWait>>,
    _signals: Vec<(Rc<SharedTimeline>, u64)>,
    _retirement: Rc<SharedTimeline>,
}
struct View {
    image: Rc<NativeImage>,
    opaque: bool,
}

struct ForeignImport {
    fd: OwnedFd,
    image: Rc<NativeImage>,
    bytes: u64,
    frame: u64,
}

fn same_file(fd: BorrowedFd<'_>, retained: &OwnedFd) -> bool {
    // Linux F_DUPFD_QUERY compares open file descriptions. Unsupported means a miss.
    const F_DUPFD_QUERY: libc::c_int = 1027;
    unsafe { libc::fcntl(fd.as_raw_fd(), F_DUPFD_QUERY, retained.as_raw_fd()) == 1 }
}

#[test]
fn foreign_file_identity_rejects_independent_opens() {
    use std::os::fd::AsFd;
    let a = std::fs::File::open("/dev/null").unwrap();
    let b = std::fs::File::open("/dev/null").unwrap();
    let retained = a.as_fd().try_clone_to_owned().unwrap();
    assert!(!same_file(b.as_fd(), &retained));
    if same_file(a.as_fd(), &retained) {
        let duplicate = a.try_clone().unwrap();
        drop(a);
        assert!(same_file(duplicate.as_fd(), &retained));
    }
}

pub struct ExternalTextureRegistry {
    foreign_imports: RefCell<VecDeque<ForeignImport>>,
    import_frame: Cell<u64>,
    owner: Arc<Device>,
    views: RefCell<HashMap<u32, View>>,
    next_id: Cell<u32>,
    #[cfg(feature = "shared-webgpu")]
    shared_views: RefCell<HashMap<u32, (Rc<super::SharedImage>, bool)>>,
    #[cfg(feature = "shared-webgpu")]
    retired_shared_views: RefCell<Vec<std::sync::Weak<core::resource::TextureView>>>,
    batch: Cell<u64>,
    operations: RefCell<Vec<Operation>>,
    ordered: Cell<usize>,
    inline: RefCell<smallvec::SmallVec<[(usize, std::ops::Range<usize>); 2]>>,
    waits: RefCell<Vec<(Rc<SharedTimeline>, u64)>>,
    binary_waits: RefCell<Vec<Arc<SyncFileWait>>>,
    signals: RefCell<Vec<(Rc<SharedTimeline>, u64)>>,
    retirement: Rc<SharedTimeline>,
    next_point: Cell<u64>,
    in_flight: RefCell<VecDeque<InFlight>>,
    attached: Cell<bool>,
    frame_active: Cell<bool>,
    checkpoint: Cell<bool>,
}

thread_local! {static RETIRED:RefCell<Vec<Rc<ExternalTextureRegistry>>>=const{RefCell::new(Vec::new())};}
thread_local! {static ACTIVE:RefCell<Vec<Weak<ExternalTextureRegistry>>>=const{RefCell::new(Vec::new())};}
thread_local! {static NATIVE_WORK:Cell<u64>=const{Cell::new(0)};}
thread_local! {static NATIVE_PROGRESS:Cell<bool>=const{Cell::new(false)};}
// Only the render thread can enqueue operations or register shared views.
// Consume the hint before polling so reentrant callbacks can set it again.
thread_local! {static MAY_HAVE_NATIVE_WORK: Cell<bool> = const { Cell::new(false) };}

pub fn native_retirement_pending(work_id: &mut u64) -> bool {
    *work_id = NATIVE_WORK.with(Cell::get);
    let pending = |context: &ExternalTextureRegistry| {
        !context.operations.borrow().is_empty() || !context.in_flight.borrow().is_empty()
    };
    ACTIVE.with(|active| {
        active
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .any(|context| pending(&context))
    }) || RETIRED.with(|retired| retired.borrow().iter().any(|context| pending(context)))
}

pub fn take_native_image_progress() -> bool {
    NATIVE_PROGRESS.with(|progress| progress.replace(false))
}

pub fn poll_retired_native_images() -> bool {
    if !MAY_HAVE_NATIVE_WORK.with(|work| work.replace(false)) {
        return false;
    }
    let live = ACTIVE.with(|active| {
        let live = active
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|context| context.attached.get())
            .collect::<Vec<_>>();
        active.borrow_mut().retain(|weak| weak.strong_count() != 0);
        live
    });
    for context in live.iter().filter(|context| context.pending_work()) {
        let _ = context.flush_idle();
        let _ = context.poll();
    }
    let pending = live.iter().any(|context| context.pending_work());
    let pending = pending
        | RETIRED.with(|retired| {
            let contexts = retired.borrow().clone();
            for context in &contexts {
                let _ = context.flush_idle();
                let _ = context.poll();
            }
            retired
                .borrow_mut()
                .retain(|context| !context.in_flight.borrow().is_empty());
            contexts.iter().any(|context| context.pending_work())
        });
    if pending {
        MAY_HAVE_NATIVE_WORK.with(|work| work.set(true));
    }
    pending
}

/// Called after hosts are cleared, before render-thread callback infrastructure is torn down.
pub fn shutdown_native_images() {
    let mut contexts = ACTIVE.with(|active| {
        active
            .borrow_mut()
            .drain(..)
            .filter_map(|weak| weak.upgrade())
            .collect::<Vec<_>>()
    });
    RETIRED.with(|retired| contexts.extend(retired.borrow_mut().drain(..)));
    contexts.sort_unstable_by_key(Rc::as_ptr);
    contexts.dedup_by(|a, b| Rc::ptr_eq(a, b));
    for context in contexts {
        context.attached.set(false);
        context.frame_active.set(false);
        context.abort();
        let _ = context.finalize_native();
    }
}

impl Drop for ExternalTextureRegistry {
    fn drop(&mut self) {
        if self.in_flight.get_mut().is_empty() {
            return;
        }
        if self.owner.native_idle().is_ok() {
            self.in_flight.get_mut().clear();
        } else {
            log::error!("Native Vulkan retirement could not prove idle; quarantining {} native batches until process exit", self.in_flight.get_mut().len());
            // Only an indeterminate native wait failure reaches this last-resort
            // process-lifetime quarantine; batches contain no host or callback.
            for batch in self.in_flight.get_mut().drain(..) {
                std::mem::forget(batch);
            }
        }
    }
}

impl ExternalTextureRegistry {
    pub(super) fn new(owner: &Arc<Device>) -> Result<Rc<Self>, String> {
        let context = Rc::new(Self {
            owner: owner.clone(),
            views: RefCell::new(HashMap::new()),
            foreign_imports: RefCell::new(VecDeque::new()),
            import_frame: Cell::new(0),
            next_id: Cell::new(0),
            #[cfg(feature = "shared-webgpu")]
            shared_views: RefCell::new(HashMap::new()),
            #[cfg(feature = "shared-webgpu")]
            retired_shared_views: RefCell::new(Vec::new()),
            batch: Cell::new(1),
            operations: RefCell::new(Vec::new()),
            ordered: Cell::new(0),
            inline: RefCell::new(smallvec::SmallVec::new()),
            waits: RefCell::new(Vec::new()),
            binary_waits: RefCell::new(Vec::new()),
            signals: RefCell::new(Vec::new()),
            retirement: SharedTimeline::local(owner)?,
            next_point: Cell::new(0),
            in_flight: RefCell::new(VecDeque::new()),
            attached: Cell::new(true),
            frame_active: Cell::new(false),
            checkpoint: Cell::new(false),
        });
        ACTIVE.with(|active| {
            let mut active = active.borrow_mut();
            active.retain(|weak| weak.strong_count() != 0);
            active.push(Rc::downgrade(&context));
        });
        Ok(context)
    }
    #[cfg(test)]
    pub(crate) fn test_defer_core_completion(&self) -> Arc<std::sync::atomic::AtomicBool> {
        let deferred = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.in_flight.borrow_mut().front_mut().unwrap().core_done = deferred.clone();
        deferred
    }
    #[cfg(test)]
    pub(crate) fn test_native_signals_complete(&self) -> bool {
        self.in_flight.borrow().iter().all(|batch| {
            batch._retirement.current_value().is_ok_and(|current| current >= batch.point)
                && batch._signals.iter().all(|(timeline, value)| {
                    timeline.current_value().is_ok_and(|current| current >= *value)
                })
        })
    }
    pub fn device(&self) -> &Arc<Device> {
        &self.owner
    }
    pub fn is_attached(&self) -> bool {
        self.attached.get()
    }
    pub fn matches(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
    pub fn pending_work(&self) -> bool {
        #[cfg(feature = "shared-webgpu")]
        if self
            .shared_views
            .borrow()
            .values()
            .any(|(image, _)| image.pending())
        {
            return true;
        }
        !self.operations.borrow().is_empty() || !self.in_flight.borrow().is_empty()
    }
    pub(super) fn recording_work(&self) -> bool {
        !self.operations.borrow().is_empty() || self.checkpoint.get()
    }
    pub(super) fn begin_frame(&self) {
        self.frame_active.set(true);
        let frame = self.import_frame.get().wrapping_add(1);
        self.import_frame.set(frame);
        let mut cache = self.foreign_imports.borrow_mut();
        while cache.front().is_some_and(|entry| frame.wrapping_sub(entry.frame) > 60) {
            cache.pop_front();
        }
    }
    pub(super) fn end_frame(&self) {
        self.frame_active.set(false);
    }
    pub fn import(&self, allocation: Arc<DmaBufImage>) -> Result<Rc<NativeImage>, String> {
        self.import_from(allocation, Producer::Vulkan)
    }
    pub fn import_canvas(&self, allocation: Arc<DmaBufImage>) -> Result<Rc<NativeImage>, String> {
        if !self.owner.raw_device().enabled_device_extensions()
            .contains(&ash::ext::queue_family_foreign::NAME) {
            return Err("Missing foreign ownership support for canvas".into());
        }
        self.import_from(allocation, Producer::XRenderCanvas)
    }
    pub fn import_foreign(&self, allocation: Arc<DmaBufImage>) -> Result<Rc<NativeImage>, String> {
        self.import_from(allocation, Producer::WebGL)
    }
    /// The caller holds the producer's publication lock for the current generation.
    /// The same initialization and synchronization requirements as import_foreign_rgb apply.
    pub unsafe fn import_foreign_publication(
        &self,
        fd: BorrowedFd<'_>,
        node: BorrowedFd<'_>,
        layout: super::ForeignRgbLayout,
    ) -> Result<Rc<NativeImage>, String> {
        // Several animated canvases can rotate through six or more buffers
        // each. Bound small imports separately from their backing storage.
        const MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
        // Count DMA-BUF sizes including driver padding. Three six-buffer
        // streams with 4 MiB backing allocations need 72 MiB to avoid churn.
        const MAX_CACHE_BYTES: u64 = 72 * 1024 * 1024;
        const MAX_IMPORTS: usize = 24;
        self.owner.check_foreign_node(node)?;
        let d = layout.descriptor;
        let frame = self.import_frame.get();
        let mut cache = self.foreign_imports.borrow_mut();
        let found = cache.iter().position(|entry| {
            let old = entry.image.descriptor();
            old.size == d.size && old.format == d.format && old.modifier == d.modifier
                && old.offset == d.offset && old.row_pitch == d.row_pitch
                && Rc::strong_count(&entry.image) == 1
                && entry.image.access.borrow().released_wrapped()
                && entry.image.receipt.borrow().as_ref()
                    .is_some_and(|r| r.0.state.borrow().complete())
                && same_file(fd, &entry.fd)
        });
        if let Some(i) = found {
            let mut entry = cache.remove(i).unwrap();
            entry.frame = frame;
            // Keep the monotonic release timeline, but never return an old publication's receipt.
            entry.image.receipt.take();
            let image = entry.image.clone();
            cache.push_back(entry);
            return Ok(image);
        }
        let allocation = unsafe { self.owner.import_dma_buf_impl(fd, d, false) }?;
        let image = self.import_foreign(allocation)?;
        if let Ok(owned) = fd.try_clone_to_owned() {
            let file = std::fs::File::from(owned);
            if let Ok(meta) = file.metadata() {
                let bytes = meta.len();
                if bytes != 0 && bytes <= MAX_IMAGE_BYTES {
                    let mut size = cache.iter().map(|e| e.bytes).sum::<u64>();
                    while cache.len() >= MAX_IMPORTS || size + bytes > MAX_CACHE_BYTES {
                        size -= cache.pop_front().unwrap().bytes;
                    }
                    cache.push_back(ForeignImport {
                        fd: file.into(), image: image.clone(), bytes, frame,
                    });
                }
            }
        }
        Ok(image)
    }

    fn import_from(
        &self,
        allocation: Arc<DmaBufImage>,
        producer: Producer,
    ) -> Result<Rc<NativeImage>, String> {
        if !Arc::ptr_eq(&self.owner, &allocation.owner) {
            return Err("Native allocation belongs to another device".into());
        }
        Ok(Rc::new(NativeImage {
            allocation,
            producer,
            access: RefCell::new(unsafe { NativeAccess::initialized_publication() }),
            raw: OnceCell::new(),
            normal: OnceCell::new(),
            opaque: OnceCell::new(),
            released: SharedTimeline::new(&self.owner)?,
            last_return: Cell::new(0),
            receipt: RefCell::new(None),
        }))
    }
    #[cfg(feature = "shared-webgpu")]
    pub fn supports_shared(
        &self,
        publication: &Arc<super::CanvasPublication>,
        owner: u64,
        id: u64,
    ) -> bool {
        self.attached.get()
            && self
                .owner
                .shared
                .as_ref()
                .is_some_and(|context| publication.matches(context, owner, id))
    }
    #[cfg(feature = "shared-webgpu")]
    pub fn import_shared(
        &self,
        publication: Arc<super::CanvasPublication>,
        owner: u64,
        id: u64,
    ) -> Result<Rc<super::SharedImage>, String> {
        if !self.attached.get() {
            return Err("Shared renderer is retired".into());
        }
        super::SharedImage::new(&self.owner, publication, owner, id)
    }
    #[cfg(feature = "shared-webgpu")]
    pub fn register_shared(
        &self,
        image: &Rc<super::SharedImage>,
        opaque: bool,
    ) -> Result<ExternalTextureHandle, String> {
        if !self.attached.get() || !image.belongs_to(&self.owner) {
            return Err("Shared renderer mismatch".into());
        }
        if opaque
            && !self
                .owner
                .features()
                .contains(wgt::Features::TEXTURE_COMPONENT_SWIZZLE)
        {
            return Err("Opaque shared sampling unavailable".into());
        }
        let id = self
            .next_id
            .get()
            .checked_add(1)
            .ok_or("Shared texture names exhausted")?;
        self.next_id.set(id);
        self.shared_views
            .borrow_mut()
            .insert(id, (image.clone(), opaque));
        MAY_HAVE_NATIVE_WORK.with(|work| work.set(true));
        NATIVE_WORK.with(|work| work.set(work.get().wrapping_add(1)));
        Ok(ExternalTextureHandle(u64::from(id)))
    }
    #[cfg(feature = "shared-webgpu")]
    pub fn readback_shared(
        &self,
        image: &Rc<super::SharedImage>,
        output: &mut [u8],
    ) -> Result<(), String> {
        if self.frame_active.get() || !self.attached.get() || !image.belongs_to(&self.owner) {
            return Err("Shared snapshot requires acquired idle access".into());
        }
        let source = image.image(false)?;
        let desc = source.raw.descriptor();
        let length = (desc.size.width as usize)
            .checked_mul(desc.size.height as usize)
            .and_then(|n| n.checked_mul(4));
        if length != Some(output.len()) {
            return Err("Shared snapshot size mismatch".into());
        }
        let rect = api::units::DeviceIntRect::from_size(api::units::DeviceIntSize::new(
            desc.size.width as i32,
            desc.size.height as i32,
        ));
        let format = if desc.format == wgt::TextureFormat::Bgra8Unorm {
            api::ImageFormat::BGRA8
        } else {
            api::ImageFormat::RGBA8
        };
        let scratch = Image::new(
            &self.owner,
            desc.size.width,
            desc.size.height,
            desc.format,
            super::TextureFilter::Nearest,
            true,
        )?;
        let mut snapshot = super::render_device::RenderDevice::new(self.owner.clone())?;
        snapshot.blit_level(
            source,
            0,
            scratch.clone(),
            0,
            rect,
            rect,
            super::TextureFilter::Nearest,
        )?;
        snapshot.capture_into(scratch, rect, format, output)
    }
    pub fn register(
        &self,
        image: &Rc<NativeImage>,
        opaque: bool,
    ) -> Result<ExternalTextureHandle, String> {
        if !Arc::ptr_eq(&self.owner, &image.allocation.owner) {
            return Err("Native image device mismatch".into());
        }
        if opaque
            && !self
                .owner
                .features()
                .contains(wgt::Features::TEXTURE_COMPONENT_SWIZZLE)
        {
            return Err("Opaque native sampling unavailable".into());
        }
        let id = self
            .next_id
            .get()
            .checked_add(1)
            .ok_or("Native texture names exhausted")?;
        self.next_id.set(id);
        self.views.borrow_mut().insert(
            id,
            View {
                image: image.clone(),
                opaque,
            },
        );
        Ok(ExternalTextureHandle(u64::from(id)))
    }
    pub fn unregister(&self, handle: ExternalTextureHandle) -> Result<(), String> {
        #[cfg(feature = "shared-webgpu")]
        if let Some((image, opaque)) = self
            .shared_views
            .borrow_mut()
            .remove(&u32::try_from(handle.0).map_err(|_| "Invalid shared texture name")?)
        {
            if let Some(view) = image.cached_view(opaque) {
                // Keep the address unique without retaining the canvas allocation.
                self.retired_shared_views.borrow_mut().push(Arc::downgrade(view));
            }
            return Ok(());
        }
        self.views
            .borrow_mut()
            .remove(&u32::try_from(handle.0).map_err(|_| "Invalid native texture name")?)
            .ok_or("Unknown native texture")?;
        Ok(())
    }
    #[cfg(feature = "capture")]
    pub(super) fn is_opaque(&self, id: u32) -> Result<bool, String> {
        #[cfg(feature = "shared-webgpu")]
        if let Some((_, opaque)) = self.shared_views.borrow().get(&id) {
            return Ok(*opaque);
        }
        self.views
            .borrow()
            .get(&id)
            .map(|view| view.opaque)
            .ok_or_else(|| "Unknown native texture".into())
    }
    pub(super) fn image(&self, id: u32) -> Result<Arc<Image>, String> {
        #[cfg(feature = "shared-webgpu")]
        if let Some((image, opaque)) = self.shared_views.borrow().get(&id) {
            return image.image(*opaque);
        }
        let views = self.views.borrow();
        let view = views.get(&id).ok_or("Unknown native texture")?;
        if !view.image.access.borrow().may_sample(self.batch.get()) {
            return Err("Native image is outside acquired access".into());
        }
        view.image.image(view.opaque)
    }
    /// Ready covers fully initialized producer pixels and GENERAL release
    /// to the queue family selected when importing the publication.
    /// The producer and all aliases wait for the returned timeline before reuse.
    pub unsafe fn acquire(
        &self,
        image: &Rc<NativeImage>,
        ready: &Rc<SharedTimeline>,
        value: u64,
    ) -> Result<bool, String> {
        if !self.attached.get() {
            return Err("Native renderer is retired".into());
        }
        self.poll()?;
        if image.producer == Producer::WebGL {
            return Err("Expected a Vulkan timeline publication".into());
        }
        if !Arc::ptr_eq(&self.owner, &ready.owner) {
            return Err("Native ready timeline must belong to this device".into());
        }
        ready.validate_wait(value)?;
        // Do not stall the window's queue on an unknown producer; the actual GPU wait
        // is still staged below once the ready value is observed.
        if ready.current_value()? < value {
            return Ok(false);
        }
        let action = self.prepare_image(image)?;
        match action {
            Prepare::RecordFirstAcquire | Prepare::RecordAcquire => {
                let initial = action == Prepare::RecordFirstAcquire;
                self.waits.borrow_mut().push((ready.clone(), value));
                MAY_HAVE_NATIVE_WORK.with(|work| work.set(true));
                self.operations.borrow_mut().push(Operation {
                    image: image.clone(),
                    initial,
                    release: None,
                });
                Ok(!initial)
            }
            Prepare::Pending => Ok(false),
            Prepare::Ready => Ok(true),
            Prepare::WrapInitialized => unreachable!(),
        }
    }
    fn prepare_image(&self, image: &Rc<NativeImage>) -> Result<Prepare, String> {
        if !Arc::ptr_eq(&self.owner, &image.allocation.owner) {
            return Err("Native image belongs to another device".into());
        }
        let mut action = image
            .access
            .borrow_mut()
            .prepare(self.batch.get())
            .map_err(str::to_owned)?;
        if action == Prepare::WrapInitialized {
            image.wrap()?;
            action = image
                .access
                .borrow_mut()
                .prepare(self.batch.get())
                .map_err(str::to_owned)?;
        }
        Ok(action)
    }
    /// Ready must be a genuine fence covering fully initialized immutable producer pixels.
    pub unsafe fn acquire_foreign(
        &self,
        image: &Rc<NativeImage>,
        ready: std::os::fd::BorrowedFd<'_>,
    ) -> Result<bool, String> {
        if !self.attached.get() {
            return Err("Native renderer is retired".into());
        }
        if image.access.borrow().awaiting_first_acquire() {
            self.poll()?;
        }
        if image.producer != Producer::WebGL {
            return Err("Expected GL FOREIGN image".into());
        }
        if !SyncFileWait::ready(ready)? {
            return Ok(false);
        }
        let action = self.prepare_image(image)?;
        match action {
            Prepare::RecordFirstAcquire | Prepare::RecordAcquire => {
                let result = (|| {
                    let wait = unsafe { SyncFileWait::import_ready(&self.owner, ready) }?;
                    self.binary_waits.borrow_mut().push(wait);
                    MAY_HAVE_NATIVE_WORK.with(|work| work.set(true));
                    self.operations.borrow_mut().push(Operation {
                        image: image.clone(),
                        initial: action == Prepare::RecordFirstAcquire,
                        release: None,
                    });
                    Ok(action != Prepare::RecordFirstAcquire)
                })();
                if result.is_err() {
                    image.access.borrow_mut().abandon();
                }
                result
            }
            Prepare::Pending => Ok(false),
            Prepare::Ready => Ok(true),
            Prepare::WrapInitialized => unreachable!(),
        }
    }
    pub fn release(&self, image: &Rc<NativeImage>) -> Result<PendingExternalRelease, String> {
        image
            .access
            .borrow_mut()
            .release(self.batch.get())
            .map_err(str::to_owned)?;
        let value = image
            .last_return
            .get()
            .checked_add(1)
            .ok_or("Native return points exhausted")?;
        image.released.validate_signal(&self.owner, value)?;
        let receipt = PendingExternalRelease(Rc::new(ReturnRecord {
            owner: self.owner.clone(),
            timeline: image.released.clone(),
            state: RefCell::new(
                NativeReturn::recording(
                    if image.producer == Producer::WebGL {
                        ReturnKind::Foreign
                    } else {
                        ReturnKind::Vulkan
                    },
                    value,
                )
                .map_err(str::to_owned)?,
            ),
            value,
            core_done: OnceCell::new(),
        }));
        self.signals
            .borrow_mut()
            .push((image.released.clone(), value));
        MAY_HAVE_NATIVE_WORK.with(|work| work.set(true));
        self.operations.borrow_mut().push(Operation {
            image: image.clone(),
            initial: false,
            release: Some(Rc::downgrade(&receipt.0)),
        });
        image.last_return.set(value);
        *image.receipt.borrow_mut() = Some(receipt.clone());
        Ok(receipt)
    }
    fn barrier(
        hal: &hal::vulkan::Device,
        command: vk::CommandBuffer,
        operation: &Operation,
    ) {
        let image = &operation.image;
        let acquire = operation.release.is_none();
        let raw = hal.raw_device();
        let family = hal.queue_family_index();
        let source = image.allocation.image;
        let range = vk::ImageSubresourceRange::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .level_count(1)
            .layer_count(1);
        let general = vk::ImageLayout::GENERAL;
        let sampled = vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL;
        let ignored = vk::QUEUE_FAMILY_IGNORED;
        let external = match image.producer {
            Producer::Vulkan => vk::QUEUE_FAMILY_EXTERNAL,
            Producer::WebGL | Producer::XRenderCanvas => vk::QUEUE_FAMILY_FOREIGN_EXT,
        };
        let read = vk::AccessFlags::SHADER_READ;
        let empty = vk::AccessFlags::empty();
        let barriers = if acquire {
            [
                (general, general, external, family, empty, read),
                (general, sampled, ignored, ignored, empty, read),
            ]
        } else {
            [
                (sampled, general, ignored, ignored, read, empty),
                (general, general, family, external, read, empty),
            ]
        };
        unsafe {
            for (old, new, src, dst, src_access, dst_access) in barriers {
                raw.cmd_pipeline_barrier(
                    command,
                    vk::PipelineStageFlags::ALL_COMMANDS,
                    vk::PipelineStageFlags::ALL_COMMANDS,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[vk::ImageMemoryBarrier::default()
                        .image(source)
                        .subresource_range(range)
                        .old_layout(old)
                        .new_layout(new)
                        .src_queue_family_index(src)
                        .dst_queue_family_index(dst)
                        .src_access_mask(src_access)
                        .dst_access_mask(dst_access)],
                );
            }
        }
    }

    pub(super) fn unordered(&self) -> bool {
        self.ordered.get() < self.operations.borrow().len()
    }

    pub(super) fn can_inline(&self) -> bool {
        self.frame_active.get()
            && self.operations.borrow()[self.ordered.get()..].iter().all(|op| {
                op.image.producer == Producer::WebGL
                    && op.image.descriptor().usage == wgt::TextureUses::RESOURCE
            })
    }

    pub(super) fn order_at(&self, index: usize) {
        let end = self.operations.borrow().len();
        let start = self.ordered.replace(end);
        self.inline.borrow_mut().push((index, start..end));
    }

    pub(super) fn finish_inline(
        &self,
        encoder: &Arc<core::command::CommandEncoder>,
        surface: Option<&Arc<core::resource::Texture>>,
    ) -> Option<Arc<core::command::CommandBuffer>> {
        if self.inline.borrow().is_empty() {
            return None;
        }
        let markers = self.inline.take();
        let mut groups = markers.iter().peekable();
        let first = markers[0].0;
        let device = self.owner.raw_device();
        let operations = self.operations.borrow();
        let mut write = |raw: &mut dyn hal::DynCommandEncoder| {
            let hal = raw.as_any_mut().downcast_mut::<hal::vulkan::CommandEncoder>().unwrap();
            let command = unsafe { hal.raw_handle() };
            let index = groups.peek().unwrap().0;
            while groups.peek().is_some_and(|group| group.0 == index) {
                let (_, range) = groups.next().unwrap();
                for op in &operations[range.clone()] {
                    Self::barrier(&device, command, op);
                }
            }
            groups.peek().map_or(usize::MAX, |group| group.0)
        };
        // The registry holds these initialized foreign images and their waits
        // through retirement. Core only sees them in the sampled layout.
        Some(unsafe {
            encoder.finish_with_flushed_host_writes(
                &Default::default(), surface, Some((first, &mut write)),
            )
        })
    }

    pub(super) fn take_commands(&self) -> Result<Option<Arc<core::command::CommandBuffer>>, String> {
        if !self.unordered() {
            return Ok(None);
        }
        let encoder = self.owner.create_command_encoder("WR native ownership")
            .map_err(|e| e.to_string())?;
        let device = self.owner.raw_device();
        let ops = self.operations.borrow();
        unsafe {
            encoder.as_hal_mut::<hal::api::Vulkan, _, _>(|hal| {
                let command = hal.expect("Vulkan native encoder").raw_handle();
                for op in &ops[self.ordered.get()..] {
                    Self::barrier(&device, command, op);
                }
            });
        }
        self.ordered.set(ops.len());
        Ok(Some(encoder.finish(&Default::default())))
    }
    pub(super) fn submit(
        &self,
        commands: &[Arc<core::command::CommandBuffer>],
    ) -> Result<core::SubmissionIndex, String> {
        let checkpoint = self.checkpoint.replace(false);
        if self.operations.borrow().is_empty() && !checkpoint {
            return self
                .owner
                .submit(commands)
                .map_err(|error| error.to_string());
        }
        let batch = self.batch.get();
        let next_batch = batch
            .checked_add(1)
            .ok_or("Native recording identifiers exhausted")?;
        let point = self
            .next_point
            .get()
            .checked_add(1)
            .ok_or("Native retirement points exhausted")?;
        let validation = (|| {
            for (timeline, value) in self.waits.borrow().iter() {
                timeline.validate_wait(*value)?;
            }
            for (timeline, value) in self.signals.borrow().iter() {
                timeline.validate_signal(&self.owner, *value)?;
            }
            self.retirement.validate_signal(&self.owner, point)
        })();
        if let Err(error) = validation {
            self.abort();
            return Err(error);
        }
        debug_assert!(self.inline.borrow().is_empty());
        debug_assert!(!self.unordered());
        self.ordered.set(0);
        let operations = std::mem::take(&mut *self.operations.borrow_mut());
        let waits = std::mem::take(&mut *self.waits.borrow_mut());
        let binary_waits = std::mem::take(&mut *self.binary_waits.borrow_mut());
        let signals = std::mem::take(&mut *self.signals.borrow_mut());
        let outcome = unsafe {
            self.owner.submit_native(
                commands,
                &waits
                    .iter()
                    .map(|(timeline, value)| NativeWait {
                        semaphore: timeline.semaphore,
                        value: Some(*value),
                    })
                    .chain(binary_waits.iter().map(|wait| NativeWait {
                        semaphore: wait.semaphore,
                        value: None,
                    }))
                    .collect::<Vec<_>>(),
                &signals
                    .iter()
                    .map(|(timeline, value)| NativeSignal {
                        semaphore: timeline.semaphore,
                        value: *value,
                    })
                    .collect::<Vec<_>>(),
                NativeSignal {
                    semaphore: self.retirement.semaphore,
                    value: point,
                },
            )
        };
        self.batch.set(next_batch);
        self.next_point.set(point);
        let core_done = outcome.core_done.clone();
        let submitted_index = outcome.result.as_ref().ok().copied();
        let mut result = outcome.result.map_err(|error| error.to_string());
        let mut unique = HashMap::new();
        for operation in &operations {
            unique.insert(Rc::as_ptr(&operation.image), operation.image.clone());
        }
        if let Some(index) = submitted_index {
            for (timeline, value) in &signals {
                timeline.signal_submitted(*value);
            }
            self.retirement.signal_submitted(point);
            let commit = (|| {
                for image in unique.values() {
                    image
                        .access
                        .borrow_mut()
                        .submitted(batch, index)
                        .map_err(str::to_owned)?;
                }
                for operation in &operations {
                    if let Some(receipt) = operation.release.as_ref().and_then(Weak::upgrade) {
                        receipt
                            .state
                            .borrow_mut()
                            .submitted()
                            .map_err(str::to_owned)?;
                        let _ = receipt.core_done.set(core_done.clone());
                    }
                }
                Ok(())
            })();
            if let Err(error) = commit {
                result = Err(error);
            }
        }
        if result.is_err() {
            for image in unique.values() {
                image.access.borrow_mut().abandon();
            }
            for operation in &operations {
                if let Some(receipt) = operation.release.as_ref().and_then(Weak::upgrade) {
                    receipt.state.borrow_mut().abandon();
                }
            }
        }
        // No fallible operation after the native submit can bypass native retention.
        if outcome.may_be_in_flight {
            MAY_HAVE_NATIVE_WORK.with(|work| work.set(true));
            self.in_flight.borrow_mut().push_back(InFlight {
                point,
                submission: submitted_index.unwrap_or(0),
                core_done: outcome.core_done,
                operations,
                _waits: waits,
                _binary_waits: binary_waits,
                _signals: signals,
                _retirement: self.retirement.clone(),
            });
        }
        result
    }
    #[cfg(feature = "shared-webgpu")]
    pub(super) fn drain_retired_shared_views(&self, mut forget: impl FnMut(usize)) {
        for view in self.retired_shared_views.borrow_mut().drain(..) {
            forget(view.as_ptr() as usize);
        }
    }
    pub fn poll(&self) -> Result<(), String> {
        let polled = self.owner.poll().map_err(|e| e.to_string());
        #[cfg(feature = "shared-webgpu")]
        for (image, _) in self.shared_views.borrow().values() {
            if image.poll() {
                NATIVE_PROGRESS.with(|progress| progress.set(true));
            }
        }
        if polled.is_err() {
            for batch in self.in_flight.borrow().iter() {
                for operation in &batch.operations {
                    operation.image.access.borrow_mut().abandon();
                    if let Some(receipt) = operation.release.as_ref().and_then(Weak::upgrade) {
                        receipt.state.borrow_mut().abandon();
                    }
                }
            }
        }
        if self.in_flight.borrow().is_empty() {
            return polled.map(|_| ());
        }
        let value = match self.retirement.current_value() {
            Ok(value) => value,
            Err(error) => {
                if self.owner.native_device_lost() {
                    self.finalize_native()?;
                }
                return Err(error);
            }
        };
        if self
            .in_flight
            .borrow()
            .iter()
            .any(|batch| batch.submission == 0)
        {
            self.finalize_native()?;
            return polled.map(|_| ());
        }
        let mut in_flight = self.in_flight.borrow_mut();
        loop {
            let Some(batch) = in_flight.front() else {
                break;
            };
            if batch.point > value || !batch.core_done.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            let mut signals_complete = true;
            for (timeline, point) in &batch._signals {
                signals_complete &= timeline.current_value()? >= *point;
            }
            if !signals_complete {
                break;
            }
            let batch = in_flight.pop_front().unwrap();
            if polled.is_ok() {
                for operation in batch.operations {
                    if let Some(record) = operation.release.as_ref().and_then(Weak::upgrade) {
                        record.state.borrow_mut().retire_foreign();
                    }
                    if operation.initial
                        && batch.submission != 0
                        && operation
                            .image
                            .access
                            .borrow_mut()
                            .observe_initial_completion(batch.submission)
                    {
                        NATIVE_PROGRESS.with(|progress| progress.set(true));
                    }
                }
            }
        }
        polled.map(|_| ())
    }
    fn finalize_native(&self) -> Result<(), String> {
        if self.in_flight.borrow().is_empty() {
            return Ok(());
        }
        // A logical core destroy is not completion. Vulkan idle SUCCESS/DEVICE_LOST
        // establishes destruction safety, never a producer ownership return.
        self.owner.native_idle()?;
        self.in_flight.borrow_mut().clear();
        let _ = self.owner.poll();
        Ok(())
    }
    /// Explicit canvas snapshots only; restore sampling before ownership release.
    pub fn readback(&self, image: &Rc<NativeImage>, output: &mut [u8]) -> Result<(), String> {
        if self.frame_active.get() || !image.access.borrow().may_sample(self.batch.get()) {
            return Err("Native snapshot is outside acquired idle access".into());
        }
        let source = image.image(false)?;
        let desc = source.raw.descriptor();
        let length = (desc.size.width as usize)
            .checked_mul(desc.size.height as usize)
            .and_then(|n| n.checked_mul(4));
        if length != Some(output.len()) {
            return Err("Native snapshot output size mismatch".into());
        }
        let encoder = self
            .owner
            .create_command_encoder("Native canvas snapshot")
            .map_err(|e| e.to_string())?;
        let rect = api::units::DeviceIntRect::from_size(api::units::DeviceIntSize::new(
            desc.size.width as i32,
            desc.size.height as i32,
        ));
        let readback = self
            .owner
            .encode_readback(&encoder, &source.raw, 0, rect, None)
            .map_err(|e| e.to_string())?;
        encoder.transition_resources(
            std::iter::empty(),
            std::iter::once(wgt::TextureTransition {
                texture: source.raw.clone(),
                selector: None,
                state: wgt::TextureUses::RESOURCE,
            }),
        );
        let ownership = self.take_commands()?;
        let copy = encoder.finish(&Default::default());
        let index = match ownership {
            Some(barriers) => self.submit(&[barriers, copy])?,
            None => self.submit(&[copy])?,
        };
        readback
            .map(&self.owner, index)
            .map_err(|e| e.to_string())?
            .wait_into(&self.owner, output)
            .map_err(|e| e.to_string())
    }
    pub fn flush_idle(&self) -> Result<(), String> {
        if !self.frame_active.get() && !self.operations.borrow().is_empty() {
            let commands = self.take_commands()?;
            self.submit(commands.as_slice())?;
        }
        Ok(())
    }
    pub(super) fn abort(&self) {
        self.foreign_imports.borrow_mut().clear();
        for view in self.views.borrow().values() {
            view.image.access.borrow_mut().abandon();
        }
        for operation in self.operations.borrow().iter() {
            operation.image.access.borrow_mut().abandon();
        }
        self.operations.borrow_mut().clear();
        self.ordered.set(0);
        self.inline.borrow_mut().clear();
        self.waits.borrow_mut().clear();
        self.binary_waits.borrow_mut().clear();
        self.signals.borrow_mut().clear();
    }
    pub(super) fn close(&self) {
        self.foreign_imports.borrow_mut().clear();
        self.attached.set(false);
        if self.views.borrow().is_empty() && !self.pending_work() {
            return;
        }
        MAY_HAVE_NATIVE_WORK.with(|work| work.set(true));
        self.checkpoint.set(true);
        let mut images = HashMap::new();
        for view in self.views.borrow().values() {
            images.insert(Rc::as_ptr(&view.image), view.image.clone());
        }
        for image in images.values() {
            let _ = self.release(image);
        }
    }
    pub(super) fn retire(self: &Rc<Self>) {
        self.frame_active.set(false);
        self.attached.set(false);
        let _ = self.flush_idle();
        let _ = self.poll();
        if !self.in_flight.borrow().is_empty() {
            MAY_HAVE_NATIVE_WORK.with(|work| work.set(true));
            RETIRED.with(|retired| retired.borrow_mut().push(self.clone()));
        }
    }
}

#[cfg(all(test, feature = "shared-webgpu"))]
mod shared_wait_tests {
    use super::*;

    #[test]
    #[ignore = "Requires remote Vulkan and Khronos synchronization validation; run serially"]
    fn shared_wait_distinguishes_retirement_and_reports_ready_progress() {
        super::super::tests::validation_logging();
        let owner = Arc::new(
            Device::new(&super::super::Options {
                validation: true,
                shared_webgpu: true,
                ..Default::default()
            })
            .unwrap(),
        );
        eprintln!("Core Vulkan adapter: {:?}", owner.info());
        let context = owner.shared.as_ref().unwrap();
        let (producer, queue) = context
            .open(
                &owner.adapter,
                &core::device::DeviceDescriptor {
                    required_limits: owner.adapter.limits(),
                    ..Default::default()
                },
            )
            .unwrap();
        let texture = producer
            .create_texture_with_internal_sampling(&core::resource::TextureDescriptor {
                label: Some("Registry shared wait".into()),
                size: wgt::Extent3d {
                    width: 2,
                    height: 2,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgt::TextureDimension::D2,
                format: wgt::TextureFormat::Rgba8Unorm,
                usage: wgt::TextureUsages::RENDER_ATTACHMENT,
                texture_binding_view_dimension: None,
                view_formats: vec![],
            })
            .unwrap();
        let publication =
            unsafe { super::super::CanvasPublication::seal(context, &texture, &queue, 19, 23) }
                .unwrap();
        let registry = ExternalTextureRegistry::new(&owner).unwrap();
        let callback = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done = callback.clone();
        owner.queue.on_submitted_work_done(Box::new(move || {
            done.store(true, std::sync::atomic::Ordering::Release);
        }));
        assert!(!poll_retired_native_images());
        assert!(!callback.load(std::sync::atomic::Ordering::Acquire));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !callback.load(std::sync::atomic::Ordering::Acquire) {
            owner.poll().unwrap();
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        let _ = take_native_image_progress();
        let mut previous = 0;
        assert!(!native_retirement_pending(&mut previous));
        let image = registry.import_shared(publication.clone(), 19, 23).unwrap();
        let handle = registry.register_shared(&image, false).unwrap();
        let mut registered = 0;
        assert!(!native_retirement_pending(&mut registered));
        assert_ne!(registered, previous);
        assert!(registry.pending_work());
        assert!(poll_retired_native_images());
        let mut unchanged = 0;
        assert!(!native_retirement_pending(&mut unchanged));
        assert_eq!(registered, unchanged);
        assert!(!take_native_image_progress());

        registry.checkpoint.set(true);
        let submitted = registry.submit(&[]).unwrap();
        assert!(native_retirement_pending(&mut unchanged));
        owner.wait_for(submitted).unwrap();
        assert!(poll_retired_native_images());
        assert!(!native_retirement_pending(&mut unchanged));
        assert!(registry.pending_work());
        assert!(!take_native_image_progress());

        producer
            .poll(wgt::PollType::Wait {
                submission_index: None,
                timeout: Some(std::time::Duration::from_secs(10)),
            })
            .unwrap();
        assert!(!unsafe { publication.poll_producer_on_owner_thread() });
        assert!(!poll_retired_native_images());
        assert!(take_native_image_progress());
        assert!(!registry.pending_work());
        assert!(!native_retirement_pending(&mut unchanged));
        assert!(registry.image(handle.0 as u32).is_ok());
        assert!(!poll_retired_native_images());
        assert!(!take_native_image_progress());
        assert_eq!(registered, unchanged);
        let sampled = image.cached_view(false).unwrap();
        let view_key = Arc::as_ptr(sampled) as usize;
        let weak = Arc::downgrade(sampled);
        let mut retired = Vec::new();
        registry.drain_retired_shared_views(|key| retired.push(key));
        assert!(retired.is_empty());
        registry.unregister(handle).unwrap();
        drop(image);
        assert!(weak.upgrade().is_none(), "retirement must not retain the texture view");
        registry.drain_retired_shared_views(|key| retired.push(key));
        assert_eq!(retired, [view_key]);
        registry.drain_retired_shared_views(|_| panic!("retirement must be drained once"));
    }
}
