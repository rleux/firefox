/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use super::{image_parameters, wgt, Device};
use crate::device::wgpu::hal;
use ash::vk;
use std::fs::File;
use std::os::fd::{AsRawFd, BorrowedFd, IntoRawFd};
use std::sync::Arc;

#[derive(Clone, Copy, Debug)]
pub struct DmaBufImageDescriptor {
    pub size: [u32; 2],
    pub format: wgt::TextureFormat,
    pub usage: wgt::TextureUses,
    pub modifier: u64,
    pub offset: u64,
    pub row_pitch: u64,
    pub device_uuid: [u8; 16],
    pub driver_uuid: [u8; 16],
}

impl DmaBufImageDescriptor {
    pub(in crate::device::wgpu) fn validate_plane(&self, bytes: u64) -> Result<(), String> {
        if self.size.contains(&0)
            || self.size.iter().any(|&size| size > i32::MAX as u32)
            || self.row_pitch == 0
            || self.offset >= bytes
        {
            return Err("Invalid DMA-BUF dimensions, pitch or offset".into());
        }
        if self.modifier == 0 {
            let row = u64::from(self.size[0]) * 4;
            if self.row_pitch < row || self.row_pitch % 4 != 0 || self.offset % 4 != 0 {
                return Err("Invalid linear RGB DMA-BUF layout".into());
            }
            let end = self
                .row_pitch
                .checked_mul(u64::from(self.size[1] - 1))
                .and_then(|value| value.checked_add(row))
                .and_then(|value| value.checked_add(self.offset))
                .ok_or("Linear DMA-BUF layout overflow")?;
            if end > bytes {
                return Err("Linear DMA-BUF pixels exceed the allocation".into());
            }
        }
        Ok(())
    }
}

pub struct DmaBufImage {
    pub(in crate::device::wgpu) owner: Arc<Device>,
    pub(in crate::device::wgpu) image: vk::Image,
    memory: vk::DeviceMemory,
    descriptor: DmaBufImageDescriptor,
}

impl DmaBufImage {
    pub(in crate::device::wgpu) fn hal_texture(self: &Arc<Self>) -> Box<dyn hal::DynTexture> {
        let descriptor = &self.descriptor;
        let allocation = self.clone();
        Box::new(unsafe {
            self.owner.raw_device().texture_from_raw(
                self.image,
                &hal::TextureDescriptor {
                    label: Some("WR imported DMA-BUF texture"),
                    size: wgt::Extent3d {
                        width: descriptor.size[0],
                        height: descriptor.size[1],
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgt::TextureDimension::D2,
                    format: descriptor.format,
                    usage: descriptor.usage,
                    memory_flags: hal::MemoryFlags::empty(),
                    texture_binding_view_dimension: None,
                    view_formats: Vec::new(),
                },
                Some(Box::new(move || drop(allocation))),
                hal::vulkan::TextureMemory::External,
            )
        })
    }

    pub fn descriptor(&self) -> &DmaBufImageDescriptor {
        &self.descriptor
    }
}

impl Drop for DmaBufImage {
    fn drop(&mut self) {
        unsafe {
            let hal = self.owner.raw_device();
            let raw = hal.raw_device();
            raw.destroy_image(self.image, None);
            raw.free_memory(self.memory, None);
        }
    }
}

pub(super) fn identity(owner: &Device) -> ([u8; 16], [u8; 16]) {
    let (device, driver, _) = crate::device::wgpu::vulkan::timeline::properties(owner);
    (device, driver)
}

fn memory_type(bits: u32, properties: &vk::PhysicalDeviceMemoryProperties) -> Result<u32, String> {
    (0..properties.memory_type_count)
        .find(|&index| {
            bits & (1 << index) != 0
                && !properties.memory_types[index as usize]
                    .property_flags
                    .contains(vk::MemoryPropertyFlags::PROTECTED)
        })
        .ok_or_else(|| "No compatible unprotected DMA-BUF memory type".into())
}

impl Device {
    /// Bind a single-plane Vulkan DMA-BUF allocation without acquiring it for GPU use.
    /// # Safety
    /// The FD must be a real, unprotected DMA-BUF matching the descriptor and
    /// producer identities, exported from a compatible Vulkan image with zero
    /// creation flags, one mip/layer/sample, and memory bound at offset zero.
    /// Later GPU use must acquire external ownership and synchronize with the producer.
    pub unsafe fn import_dma_buf(
        self: &Arc<Self>,
        fd: BorrowedFd<'_>,
        descriptor: DmaBufImageDescriptor,
    ) -> Result<Arc<DmaBufImage>, String> {
        self.import_dma_buf_impl(fd, descriptor, true)
    }

    pub(in crate::device::wgpu) unsafe fn import_dma_buf_impl(
        self: &Arc<Self>,
        fd: BorrowedFd<'_>,
        descriptor: DmaBufImageDescriptor,
        check_vulkan_identity: bool,
    ) -> Result<Arc<DmaBufImage>, String> {
        if self.is_lost() {
            return Err("Vulkan device requires recreation".into());
        }
        let supported = self
            .cached_dma_buf_formats(descriptor.format, descriptor.usage)?
            .iter()
            .find(|entry| entry.modifier() == descriptor.modifier)
            .cloned()
            .ok_or("Unsupported DMA-BUF format, modifier or usage")?;
        if !supported.supports_extent(descriptor.size) {
            return Err("DMA-BUF dimensions exceed device limits".into());
        }
        if check_vulkan_identity
            && identity(self) != (descriptor.device_uuid, descriptor.driver_uuid)
        {
            return Err("DMA-BUF device or driver identity mismatch".into());
        }
        let file = File::from(
            fd.try_clone_to_owned()
                .map_err(|error| format!("Duplicating DMA-BUF: {error}"))?,
        );
        let bytes = file
            .metadata()
            .map_err(|error| format!("Querying DMA-BUF size: {error}"))?
            .len();
        descriptor.validate_plane(bytes)?;
        let (format, usage, _) = image_parameters(descriptor.format, descriptor.usage)?;
        let plane = [vk::SubresourceLayout::default()
            .offset(descriptor.offset)
            .row_pitch(descriptor.row_pitch)];
        let mut modifier = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(descriptor.modifier)
            .plane_layouts(&plane);
        let mut external = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width: descriptor.size[0],
                height: descriptor.size[1],
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut external)
            .push_next(&mut modifier);
        let hal = self.raw_device();
        let raw = hal.raw_device();
        let image = unsafe { raw.create_image(&info, None) }
            .map_err(|error| self.native_error("Creating imported DMA-BUF image", error))?;
        let mut imported = DmaBufImage {
            owner: self.clone(),
            image,
            memory: vk::DeviceMemory::null(),
            descriptor,
        };
        let requirements = unsafe { raw.get_image_memory_requirements(image) };
        if requirements.size > bytes || requirements.size > supported.max_resource_size() {
            return Err("DMA-BUF image requirements exceed allocation or format limits".into());
        }
        let extension = ash::khr::external_memory_fd::Device::new(
            self.raw_device().shared_instance().raw_instance(),
            raw,
        );
        let mut fd_properties = vk::MemoryFdPropertiesKHR::default();
        unsafe {
            extension.get_memory_fd_properties(
                vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                file.as_raw_fd(),
                &mut fd_properties,
            )
        }
        .map_err(|error| self.native_error("Querying DMA-BUF memory types", error))?;
        let properties = unsafe {
            self.raw_device()
                .shared_instance()
                .raw_instance()
                .get_physical_device_memory_properties(self.raw_device().raw_physical_device())
        };
        let index = memory_type(
            requirements.memory_type_bits & fd_properties.memory_type_bits,
            &properties,
        )?;
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let mut import = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
            .fd(file.as_raw_fd());
        imported.memory = unsafe {
            raw.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(requirements.size)
                    .memory_type_index(index)
                    .push_next(&mut dedicated)
                    .push_next(&mut import),
                None,
            )
        }
        .map_err(|error| self.native_error("Importing DMA-BUF memory", error))?;
        let _ = file.into_raw_fd();
        unsafe { raw.bind_image_memory(image, imported.memory, 0) }
            .map_err(|error| self.native_error("Binding DMA-BUF image memory", error))?;
        Ok(Arc::new(imported))
    }
}

#[cfg(test)]
mod plane_tests {
    use super::*;

    #[test]
    fn linear_plane_bounds_reject_invalid_layouts_without_native_import() {
        let valid = DmaBufImageDescriptor {
            size: [3, 2],
            format: wgt::TextureFormat::Rgba8Unorm,
            usage: wgt::TextureUses::RESOURCE,
            modifier: 0,
            offset: 4,
            row_pitch: 16,
            device_uuid: [0; 16],
            driver_uuid: [0; 16],
        };
        assert!(valid.validate_plane(32).is_ok());
        assert!(valid.validate_plane(31).is_err());
        for invalid in [
            DmaBufImageDescriptor {
                size: [0, 2],
                ..valid
            },
            DmaBufImageDescriptor {
                size: [3, 0],
                ..valid
            },
            DmaBufImageDescriptor {
                size: [u32::MAX, 2],
                ..valid
            },
            DmaBufImageDescriptor {
                row_pitch: 0,
                ..valid
            },
            DmaBufImageDescriptor {
                row_pitch: 8,
                ..valid
            },
            DmaBufImageDescriptor {
                row_pitch: 15,
                ..valid
            },
            DmaBufImageDescriptor { offset: 1, ..valid },
            DmaBufImageDescriptor {
                offset: 32,
                ..valid
            },
        ] {
            assert!(invalid.validate_plane(32).is_err(), "{:?}", invalid);
        }
        let overflow = DmaBufImageDescriptor {
            size: [3, 3],
            row_pitch: u64::MAX - 3,
            ..valid
        };
        assert!(overflow.validate_plane(u64::MAX).is_err());
    }
}

#[cfg(feature = "gecko")]
impl DmaBufImage {
    pub(in crate::device::wgpu) fn export_picture(
        owner: &Arc<Device>,
        size: [u32; 2],
        usage: wgt::TextureUses,
    ) -> Result<(Arc<Self>, File, u32), String> {
        use std::os::fd::FromRawFd;
        let format = wgt::TextureFormat::Bgra8Unorm;
        let (vk_format, flags, _) = image_parameters(format, usage)?;
        let hal = owner.raw_device();
        let raw = hal.raw_device();
        let modifiers = [0];
        let mut modifier = vk::ImageDrmFormatModifierListCreateInfoEXT::default()
            .drm_format_modifiers(&modifiers);
        let kind = vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;
        let mut external = vk::ExternalMemoryImageCreateInfo::default().handle_types(kind);
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk_format)
            .extent(vk::Extent3D { width: size[0], height: size[1], depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(flags)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .push_next(&mut external)
            .push_next(&mut modifier);
        let image = unsafe { raw.create_image(&info, None) }
            .map_err(|e| owner.native_error("Creating XRender picture", e))?;
        let mut picture = DmaBufImage {
            owner: owner.clone(),
            image,
            memory: vk::DeviceMemory::null(),
            descriptor: DmaBufImageDescriptor {
                size, format, usage, modifier: 0, offset: 0, row_pitch: 0,
                device_uuid: [0;16], driver_uuid: [0;16],
            },
        };
        let req = unsafe { raw.get_image_memory_requirements(image) };
        let props = unsafe {
            hal.shared_instance().raw_instance()
                .get_physical_device_memory_properties(hal.raw_physical_device())
        };
        let index = memory_type(req.memory_type_bits, &props)?;
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(kind);
        picture.memory = unsafe {
            raw.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(index)
                    .push_next(&mut dedicated)
                    .push_next(&mut export),
                None,
            )
        }.map_err(|e| owner.native_error("Allocating XRender picture", e))?;
        unsafe { raw.bind_image_memory(image, picture.memory, 0) }
            .map_err(|e| owner.native_error("Binding XRender picture", e))?;
        let layout = unsafe {
            raw.get_image_subresource_layout(image,
                vk::ImageSubresource::default().aspect_mask(vk::ImageAspectFlags::MEMORY_PLANE_0_EXT))
        };
        if layout.offset != 0 || layout.row_pitch > u16::MAX as u64 || req.size > u32::MAX as u64 {
            return Err("Picture exceeds DRI3 linear layout limits".into());
        }
        picture.descriptor.row_pitch = layout.row_pitch;
        picture.descriptor.validate_plane(req.size)?;
        let ext = ash::khr::external_memory_fd::Device::new(hal.shared_instance().raw_instance(), raw);
        let fd = unsafe {
            ext.get_memory_fd(&vk::MemoryGetFdInfoKHR::default().memory(picture.memory).handle_type(kind))
        }.map_err(|e| owner.native_error("Exporting XRender picture", e))?;
        Ok((Arc::new(picture), unsafe { File::from_raw_fd(fd) }, req.size as u32))
    }
}
