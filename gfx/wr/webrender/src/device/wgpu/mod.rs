/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use std::fmt;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use wgpu_core as core;
use wgpu_hal as hal;
use wgpu_types as wgt;
use wgt::error::{ErrorType, WebGpuError};

mod surface;
#[cfg(all(test, target_os = "linux", feature = "debugger"))]
pub(crate) use surface::tests::x11::{X11Display, X11Window};
#[cfg(test)]
pub(crate) use surface::testing as surface_testing;
pub use surface::{SurfaceOptions, SurfaceWindow};
use raw_window_handle::HasDisplayHandle;
use std::rc::Rc;
mod bindings;
mod pipeline;
mod samplers;
mod shader;
mod images;
pub(super) mod render_device;
mod renderer_properties;
mod program_store;
mod texture_store;
mod upload_buffers;
mod vertex_array;
pub use crate::device::TextureFilter;
mod vertex_layout;
mod transfer;

pub use crate::shader_source::vulkan as shaders;
#[cfg(target_os = "linux")]
mod native_access;
#[cfg(target_os = "linux")]
mod external_images;
#[cfg(all(target_os = "linux", feature = "shared-webgpu"))]
mod shared_images;
#[cfg(all(target_os = "linux", feature = "shared-webgpu"))]
pub use shared_images::SharedImage;
#[cfg(feature = "shared-webgpu")]
pub use wgpu_shared::canvas::CanvasPublication;
#[cfg(target_os = "linux")]
mod native_submit;
#[cfg(target_os = "linux")]
pub use external_images::{
    ExternalTextureRegistry, NativeImage, PendingExternalRelease, ExternalReleaseStatus,
    native_retirement_pending, poll_retired_native_images, shutdown_native_images,
    take_native_image_progress,
};
#[cfg(all(test, target_os = "linux"))]
pub(crate) mod native_test;
mod vulkan;
#[cfg(target_os = "linux")]
pub use vulkan::{
    DmaBufCapabilities, DmaBufFormat, DmaBufImage, DmaBufImageDescriptor, SharedTimeline,
    TimelineHandle, ForeignRgbLayout, SyncFileWait,
};
pub use self::transfer::{PendingReadback, Readback};

#[derive(Clone, Default)]
pub struct Options {
    pub adapter_name: Option<String>,
    pub validation: bool,
    pub shared_webgpu: bool,
    pub descriptor_heap: bool,
    #[cfg(all(feature = "gecko", target_os = "linux"))]
    pub xrender: bool,
    #[cfg(test)]
    pub primary_mapping: Option<bool>,
    /// The native window remains owned until detached or the renderer is destroyed.
    pub window: Option<Rc<dyn SurfaceWindow>>,
    /// Allows detached startup and releasing old windows while retaining their display.
    pub display_owner: Option<Rc<dyn HasDisplayHandle>>,
    pub surface_options: SurfaceOptions,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub kind: ErrorType,
    pub message: String,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}

impl std::error::Error for Failure {}

impl Failure {
    fn validation(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorType::Validation,
            message: message.into(),
        }
    }

    fn from_error(error: impl WebGpuError + fmt::Display) -> Self {
        Self {
            kind: error.webgpu_error_type(),
            message: error.to_string(),
        }
    }
}

#[derive(Default)]
struct Errors {
    failure: Mutex<Option<Failure>>,
    recorded: AtomicBool,
}

impl Errors {
    fn record(&self, kind: ErrorType, message: String) {
        let mut failure = self.failure.lock().unwrap();
        if failure.is_none() || kind == ErrorType::DeviceLost {
            *failure = Some(Failure { kind, message });
        }
        self.recorded.store(true, Ordering::Release);
    }

    fn get(&self) -> Option<Failure> {
        #[cfg(test)]
        assert!(!tests::PASS_WITHOUT_ERROR_READS.get(), "error read during pass");
        if self.recorded.load(Ordering::Acquire) {
            self.failure.lock().unwrap().clone()
        } else {
            None
        }
    }
}

/// Core owns ordinary resources, command validation and submitted resource lifetimes.
pub struct Device {
    pub(super) adapter: Arc<core::instance::Adapter>,
    pub(super) device: Arc<core::device::Device>,
    pub(super) queue: Arc<core::device::queue::Queue>,
    errors: Arc<Errors>,
    #[cfg(feature = "shared-webgpu")]
    shared: Option<Arc<wgpu_shared::NativeContext>>,
    queue_serial: Mutex<()>,
    #[cfg(target_os = "linux")]
    native_cache: vulkan::NativeCache,
    instance: Arc<core::instance::Instance>,
    shaders: Mutex<std::collections::HashMap<usize, std::sync::Weak<shader::PreparedShader>>>,
}

impl Device {
    pub(super) fn queue_access(&self) -> std::sync::MutexGuard<'_, ()> {
        self.queue_serial.lock().unwrap()
    }

    pub fn new(options: &Options) -> Result<Self, String> {
        Self::new_with_surface(options).map(|(device, _)| device)
    }

    fn new_with_surface(
        options: &Options,
    ) -> Result<(Self, Option<surface::InitialSurface>), String> {
        if options
            .adapter_name
            .as_ref()
            .is_some_and(|name| name.trim().is_empty())
        {
            return Err("Adapter name must not be empty".into());
        }
        let display_owner = options.display_owner.clone().or_else(|| {
            options
                .window
                .clone()
                .map(|window| window as Rc<dyn HasDisplayHandle>)
        });
        surface::validate_display(options, display_owner.as_ref())?;
        let opened = vulkan::open(options).or_else(|error| {
            if !options.shared_webgpu {
                return Err(error);
            }
            log::warn!(
                "Shared Vulkan initialization failed: {}; using independent WR device",
                error
            );
            vulkan::open(&Options {
                shared_webgpu: false,
                ..options.clone()
            })
        })?;
        let vulkan::Opened {
            instance,
            surface: initial_surface,
            adapter,
            device,
            queue,
            #[cfg(feature = "shared-webgpu")]
            shared,
        } = opened;
        let errors = Arc::new(Errors::default());
        let uncaptured = errors.clone();
        device.on_uncaptured_error(Arc::new(move |error: wgt::error::Error| {
            uncaptured.record(error.webgpu_error_type(), error.to_string());
        }));
        let lost = errors.clone();
        #[cfg(feature = "shared-webgpu")]
        let shared_loss = shared.clone();
        device.set_device_lost_closure(Box::new(move |reason, message| {
            #[cfg(feature = "shared-webgpu")]
            if reason == wgt::DeviceLostReason::Unknown {
                if let Some(context) = shared_loss {
                    context.mark_failed();
                }
            }
            lost.record(ErrorType::DeviceLost, format!("{reason:?}: {message}"));
        }));
        let result = Self {
            adapter,
            device,
            queue,
            errors,
            #[cfg(feature = "shared-webgpu")]
            shared,
            queue_serial: Mutex::new(()),
            #[cfg(target_os = "linux")]
            native_cache: Default::default(),
            instance,
            shaders: Mutex::default(),
        };
        result.check().map_err(|error| error.to_string())?;
        let surface = display_owner.map(|display_owner| surface::InitialSurface {
            window: initial_surface,
            display_owner,
            options: options.surface_options,
        });
        Ok((result, surface))
    }

    pub fn info(&self) -> wgt::AdapterInfo {
        self.adapter.get_info()
    }

    pub(super) fn descriptor_heap_enabled(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.raw_device().wr_descriptor_heap_enabled()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }
    pub fn features(&self) -> wgt::Features {
        *self.device.features()
    }

    pub fn limits(&self) -> &wgt::Limits {
        self.device.limits()
    }

    pub fn failure(&self) -> Option<Failure> {
        self.check().err()
    }

    /// Check at shared GPU boundaries; CPU frame preparation need not check for loss.
    pub(super) fn check(&self) -> Result<(), Failure> {
        #[cfg(test)]
        assert!(!tests::PASS_WITHOUT_ERROR_READS.get(), "device check during pass");
        // Core can become invalid before its deferred loss callback is fired by polling.
        #[cfg(feature = "shared-webgpu")]
        let shared_failed = self
            .shared
            .as_ref()
            .is_some_and(|context| !context.is_valid());
        #[cfg(not(feature = "shared-webgpu"))]
        let shared_failed = false;
        if !self.device.is_valid() || shared_failed {
            let mut failure = self.errors.failure.lock().unwrap();
            if failure.as_ref().is_none_or(|error| error.kind != ErrorType::DeviceLost) {
                *failure = Some(Failure {
                    kind: ErrorType::DeviceLost,
                    message: "Vulkan device is lost".into(),
                });
            }
            self.errors.recorded.store(true, Ordering::Release);
        }
        self.check_errors()
    }

    // Core's infallible constructors report errors through the installed callback.
    pub(super) fn check_errors(&self) -> Result<(), Failure> {
        self.errors.get().map_or(Ok(()), Err)
    }

    // Core reports creation failures through its callback; submission observes them.
    pub fn create_buffer(
        &self,
        desc: &core::resource::BufferDescriptor,
    ) -> Result<Arc<core::resource::Buffer>, Failure> {
        Ok(self.device.create_buffer(desc))
    }

    pub fn create_texture(
        &self,
        desc: &core::resource::TextureDescriptor,
    ) -> Result<Arc<core::resource::Texture>, Failure> {
        let texture = self.device.create_texture(desc);
        Ok(texture)
    }

    pub fn create_command_encoder(
        &self,
        label: &str,
    ) -> Result<Arc<core::command::CommandEncoder>, Failure> {
        let encoder = self
            .device
            .create_command_encoder(&wgt::CommandEncoderDescriptor {
                label: Some(label.into()),
            });
        Ok(encoder)
    }

    pub fn submit(
        &self,
        commands: &[Arc<core::command::CommandBuffer>],
    ) -> Result<core::SubmissionIndex, Failure> {
        self.check()?;
        let _queue_access = self.queue_access();
        let index = self.queue.submit(commands);
        // A returned index can also accompany a failed core submission.
        self.check()?;
        index.ok_or_else(|| Failure {
            kind: ErrorType::DeviceLost,
            message: "Vulkan submission returned no index".into(),
        })
    }

    /// Poll even after failure so core can deliver mapping and device-loss callbacks.
    pub fn poll(&self) -> Result<wgt::PollStatus, Failure> {
        self.poll_with(wgt::PollType::Poll)
    }

    pub fn wait_for(&self, submission_index: core::SubmissionIndex) -> Result<(), Failure> {
        self.poll_with(wgt::PollType::Wait {
            submission_index: Some(submission_index),
            timeout: None,
        })?;
        Ok(())
    }

    fn poll_with(
        &self,
        poll_type: wgt::PollType<core::SubmissionIndex>,
    ) -> Result<wgt::PollStatus, Failure> {
        let _queue_access = self.queue_access();
        let status = self.device.poll(poll_type);
        if let Err(error) = &status {
            let kind = match error {
                core::device::WaitIdleError::Device(error) => error.webgpu_error_type(),
                _ => ErrorType::Internal,
            };
            self.errors.record(kind, error.to_string());
        }
        self.check()?;
        Ok(status.expect("Polling errors are recorded at the GPU boundary"))
    }
}

fn select_adapter(
    adapters: &[(String, wgt::DeviceType)],
    requested: Option<&str>,
) -> Result<usize, String> {
    let requested = requested.map(str::to_lowercase);
    if let Some(index) = requested.as_ref().and_then(|name| {
        adapters
            .iter()
            .position(|adapter| adapter.0.to_lowercase().contains(name))
    }) {
        return Ok(index);
    }
    adapters
        .iter()
        .enumerate()
        .min_by_key(|(_, (_, kind))| match kind {
            wgt::DeviceType::DiscreteGpu => 0,
            wgt::DeviceType::IntegratedGpu => 1,
            wgt::DeviceType::VirtualGpu => 2,
            wgt::DeviceType::Cpu => 3,
            _ => 4,
        })
        .map(|(index, _)| index)
        .ok_or_else(|| "No Vulkan 1.1 adapters available".into())
}

#[cfg(test)]
pub(crate) mod tests;

#[cfg(target_os = "linux")]
pub use wgpu_types::{TextureFormat, TextureUses};

#[cfg(all(test, feature = "shared-webgpu"))]
mod shared_device_tests;

#[test]
fn recorded_errors_are_published_and_loss_has_priority() {
    let errors = Errors::default();
    assert!(errors.get().is_none());
    errors.record(ErrorType::Validation, "first".into());
    errors.record(ErrorType::OutOfMemory, "second".into());
    assert_eq!(errors.get().unwrap().message, "first");
    errors.record(ErrorType::DeviceLost, "lost".into());
    assert_eq!(errors.get().unwrap().kind, ErrorType::DeviceLost);
}
