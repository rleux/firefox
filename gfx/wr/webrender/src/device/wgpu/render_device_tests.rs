/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use super::super::tests::{device, VALIDATION_ERRORS};
use super::*;
use crate::device as wr;
use crate::internal_types::{RenderTargetInfo, Swizzle};
use crate::renderer::desc;
use api::ImageBufferKind;
use std::convert::TryInto;

fn backend() -> wr::Device {
    wr::Device {
        backend: Box::new(RenderDevice::new(Arc::new(device())).unwrap()),
        pending_state: RenderState::default(),
        #[cfg(debug_assertions)]
        pipeline_bound: false,
    }
}
fn pass(size: DeviceIntSize) -> RenderPassDescriptor {
    RenderPassDescriptor {
        target: DrawTarget::new_default(size, true),
        render_area: None,
        color_load: LoadOp::Clear([0., 0., 1., 1.]),
        depth_load: LoadOp::Load,
    }
}
fn pixels(device: &mut wr::Device, size: DeviceIntSize) -> Vec<u8> {
    let mut bytes = vec![0; size.width as usize * size.height as usize * 4];
    device.read_pixels_into(
        ReadTarget::Default,
        DeviceIntRect::from_size(size).cast_unit(),
        ImageFormat::RGBA8,
        &mut bytes,
    );
    assert!(device.failure().is_none(), "{:?}", device.failure());
    bytes
}

#[test]
#[ignore = "Requires Vulkan and the Khronos validation layer"]
fn native_backend_snapshots_uniforms_instances_and_orders_scissored_clears() {
    let mut device = backend();
    let before = VALIDATION_ERRORS.load(Ordering::Relaxed);
    let size = DeviceIntSize::new(4, 2);
    device.begin_frame();
    let program = device
        .create_program_linked("ps_clear", &[], &desc::CLEAR, &[])
        .unwrap();
    let vertices = device.create_buffer(BufferKind::Vertex);
    let mut instances = device.create_buffer(BufferKind::Vertex);
    let array = device.create_vertex_array(&desc::CLEAR, &vertices, Some(&instances), None, 1);
    device.bind_vertex_array(&array);
    device.begin_render_pass(&pass(size));
    device.bind_program(&program);
    device.set_uniforms(&program, &Transform3D::ortho(0., 4., 0., 2., -1., 1.));
    device.write_buffer(
        &mut instances,
        &[0f32, 0., 2., 2., 1., 0., 0., 1.],
        VertexUsageHint::Stream,
    );
    device.draw_indexed_triangles_instanced_u16(6, 1);
    device.set_uniforms(&program, &Transform3D::ortho(-2., 2., 0., 2., -1., 1.));
    device.write_buffer_unsynchronized(&instances, 17, &crate::device::as_bytes(&[0f32, 1.])[1..]);
    device.draw_indexed_triangles_instanced_u16(6, 1);
    device.set_scissor(Some(DeviceIntRect::zero().cast_unit()));
    device.clear_rect(
        DeviceIntRect::from_origin_and_size(DeviceIntPoint::new(1, 0), DeviceIntSize::new(2, 1))
            .cast_unit(),
        Some([1.; 4]),
        None,
    );
    device.end_render_pass(StoreOp::Store);
    device.end_frame();
    let actual = pixels(&mut device, size);
    assert_eq!(
        actual,
        [
            vec![255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 255, 0, 255],
            vec![255, 0, 0, 255, 255, 0, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255]
        ]
        .concat()
    );
    device.delete_program(program);
    device.delete_vertex_array(array);
    device.delete_buffer(vertices);
    device.delete_buffer(instances);
    device.deinit();
    assert_eq!(VALIDATION_ERRORS.load(Ordering::Relaxed), before);
}

fn check_streamed_instances(primary_mapping: Option<bool>) {
    let selected = device();
    let owner = Arc::new(if let Some(enabled) = primary_mapping {
        Device::new(&super::super::Options {
            adapter_name: Some(selected.info().name),
            validation: true,
            primary_mapping: Some(enabled),
            ..Default::default()
        })
        .unwrap()
    } else {
        selected
    });
    let mapping = if owner
        .features()
        .contains(wgt::Features::MAPPABLE_PRIMARY_BUFFERS)
    {
        wgt::BufferUsages::MAP_WRITE
    } else {
        wgt::BufferUsages::empty()
    };
    if let Some(enabled) = primary_mapping {
        assert_eq!(!mapping.is_empty(), enabled);
    }
    eprintln!(
        "Streaming adapter {:?}, primary mapping {}",
        owner.info(),
        !mapping.is_empty()
    );
    let before = VALIDATION_ERRORS.load(Ordering::Relaxed);
    let mut native = RenderDevice::new(owner).unwrap();
    native.begin_frame().unwrap();
    let size = DeviceIntSize::new(6, 2);
    let mut program = GpuBackend::create_program(&mut native, "ps_clear", &[]).unwrap();
    GpuBackend::link_program(&mut native, &mut program, &desc::CLEAR, &[]).unwrap();
    let vertices = GpuBackend::create_buffer(&mut native, BufferKind::Vertex);
    let mut instances = GpuBackend::create_buffer(&mut native, BufferKind::Vertex);
    GpuBackend::write_buffer(
        &mut native,
        &mut instances,
        &[13; 64],
        VertexUsageHint::Stream,
    );
    let array = GpuBackend::create_vertex_array(
        &mut native,
        &desc::CLEAR,
        &vertices,
        Some(&instances),
        None,
        1,
    );
    GpuBackend::bind_vertex_array(&mut native, &array);
    native.begin_render_pass(&pass(size)).unwrap();
    assert!(GpuBackend::bind_pipeline(
        &mut native,
        &program,
        &RenderState::default()
    ));
    let first_transform = Transform3D::ortho(0., 6., 0., 2., -1., 1.);
    GpuBackend::set_uniforms(&native, &program, &first_transform);
    let mut data = vec![0f32, 0., 2., 2., 1., 0., 0., 1.];
    let other = GpuBackend::create_buffer(&mut native, BufferKind::Vertex);
    for (buffer, bytes) in [
        (&other, crate::device::as_bytes(&data)),
        (&instances, &crate::device::as_bytes(&data)[..31]),
    ] {
        assert!(native
            .draw(
                0,
                6,
                1,
                0,
                Some(wgt::IndexFormat::Uint16),
                wgt::PrimitiveTopology::TriangleList,
                Some((buffer, bytes)),
            )
            .is_err());
    }
    assert!(native.pass.as_ref().unwrap().pending.is_empty());
    GpuBackend::delete_buffer(&mut native, other);
    GpuBackend::draw_instanced_batch(
        &mut native,
        &mut instances,
        crate::device::as_bytes(&data),
        1,
        VertexUsageHint::Stream,
    );
    let first_projection = native
        .programs
        .state(&program)
        .unwrap()
        .projection
        .borrow()
        .clone()
        .unwrap();
    assert_eq!(
        first_projection.usage(),
        wgt::BufferUsages::UNIFORM | mapping
    );
    assert!(first_projection.get_mapped_range(0, Some(64)).is_err());
    data.copy_from_slice(&[2., 0., 4., 2., 0., 1., 0., 1.]);
    GpuBackend::set_uniforms(&native, &program, &first_transform);
    let mut based = [vec![f32::NAN; 8], data.clone()].concat();
    native
        .draw(
            0,
            6,
            1,
            1,
            Some(wgt::IndexFormat::Uint16),
            wgt::PrimitiveTopology::TriangleList,
            Some((&instances, crate::device::as_bytes(&based))),
        )
        .unwrap();
    based.fill(f32::NAN);
    let repeated_projection = native
        .programs
        .state(&program)
        .unwrap()
        .projection
        .borrow()
        .clone()
        .unwrap();
    assert!(Arc::ptr_eq(&first_projection, &repeated_projection));
    GpuBackend::set_uniforms(
        &native,
        &program,
        &Transform3D::ortho(-4., 2., 0., 2., -1., 1.),
    );
    assert!(native
        .programs
        .state(&program)
        .unwrap()
        .projection
        .borrow()
        .is_none());
    data.copy_from_slice(&[0., 0., 2., 2., 1., 1., 1., 1.]);
    GpuBackend::draw_instanced_batch(
        &mut native,
        &mut instances,
        crate::device::as_bytes(&data),
        1,
        VertexUsageHint::Stream,
    );
    let changed_projection = native
        .programs
        .state(&program)
        .unwrap()
        .projection
        .borrow()
        .clone()
        .unwrap();
    assert!(!Arc::ptr_eq(&first_projection, &changed_projection));
    assert_eq!(
        changed_projection.usage(),
        wgt::BufferUsages::UNIFORM | mapping
    );
    assert!(changed_projection.get_mapped_range(0, Some(64)).is_err());
    data.fill(f32::NAN);
    drop(data);
    drop(first_projection);
    drop(repeated_projection);
    drop(changed_projection);
    assert_eq!(native.vertex_arrays.buffers[&instances.id].bytes, [13; 64]);
    assert_eq!(instances.size, 64);
    let draws: Vec<_> = native.pass.as_ref().unwrap().pending.iter().map(PassCommand::draw).collect();
    assert_eq!(draws.len(), 3);
    assert!(Arc::ptr_eq(&draws[0].bindings, &draws[1].bindings));
    assert!(!Arc::ptr_eq(&draws[1].bindings, &draws[2].bindings));
    for (index, draw) in draws.iter().enumerate() {
        let slice = draw.instances.as_ref().unwrap();
        assert_eq!(slice.size, 32);
        assert_eq!(slice.buffer.usage(), wgt::BufferUsages::VERTEX | mapping);
        assert_eq!(slice.offset, if mapping.is_empty() { if index == 2 { 32 } else { 0 } } else { index as u64 * 32 });
        assert!(slice
            .buffer
            .get_mapped_range(slice.offset, Some(32))
            .is_ok());
    }
    assert_eq!(Arc::ptr_eq(
        &draws[0].instances.as_ref().unwrap().buffer,
        &draws[1].instances.as_ref().unwrap().buffer
    ), !mapping.is_empty());
    assert!(Arc::ptr_eq(
        &draws[1].instances.as_ref().unwrap().buffer,
        &draws[2].instances.as_ref().unwrap().buffer
    ));
    let pages: Vec<_> = native.instances.pages.iter().map(|p| p.buffer.clone()).collect();
    assert_eq!(pages.iter().map(|page| page.size()).sum::<u64>(), if mapping.is_empty() { 96 } else { InstanceArena::PAGE_SIZE });
    assert_eq!(native.submitted, 0);
    GpuBackend::delete_program(&mut native, program);
    GpuBackend::delete_vertex_array(&mut native, array);
    GpuBackend::delete_buffer(&mut native, vertices);
    GpuBackend::delete_buffer(&mut native, instances);
    native.end_render_pass(StoreOp::Store).unwrap();
    for page in &pages {
        assert!(page.get_mapped_range(0, Some(page.size())).is_ok());
    }
    let commands = native.finish_encoder().unwrap();
    assert!(native.instances.pages.is_empty());
    for page in pages {
        assert!(page.get_mapped_range(0, Some(page.size())).is_err());
    }
    native.ordered_commands.push(commands);
    native.end_frame().unwrap();
    let mut device = wr::Device {
        backend: Box::new(native),
        pending_state: RenderState::default(),
        #[cfg(debug_assertions)]
        pipeline_bound: false,
    };
    assert_eq!(
        pixels(&mut device, size),
        [
            255u8, 0, 0, 255, 255, 0, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 255, 255, 255, 255,
            255, 255, 255, 255,
        ]
        .repeat(2)
    );
    device.deinit();
    assert_eq!(VALIDATION_ERRORS.load(Ordering::Relaxed), before);
}

#[test]
#[ignore = "Requires Vulkan and the Khronos validation layer"]
fn native_backend_streams_immutable_instances_and_reuses_projections() {
    check_streamed_instances(None);
}

#[test]
#[ignore = "Requires Vulkan and supported primary mapping with the Khronos validation layer"]
fn native_backend_streams_primary_mapped_instances() {
    check_streamed_instances(Some(true));
}

#[test]
#[ignore = "Requires Vulkan and the Khronos validation layer"]
fn native_backend_streams_instances_with_staging_fallback() {
    check_streamed_instances(Some(false));
}

#[test]
#[ignore = "Requires Vulkan descriptor indexing and the Khronos validation layer"]
fn indexed_tile_run_preserves_order_and_texture_updates() {
    check_indexed_tile_run(false);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "Requires descriptor heaps, descriptor indexing and Vulkan validation"]
fn descriptor_heap_preserves_indexed_tile_order_and_texture_updates() {
    check_indexed_tile_run(true);
}

fn check_indexed_tile_run(descriptor_heap: bool) {
    use crate::gpu_types::CompositeInstance;

    let owner = Arc::new(Device::new(&super::super::Options {
        validation: true, descriptor_heap, ..Default::default()
    }).unwrap());
    assert_eq!(owner.descriptor_heap_enabled(), descriptor_heap);
    let mut device = wr::Device {
        backend: Box::new(RenderDevice::new(owner.clone()).unwrap()),
        pending_state: RenderState::default(),
        #[cfg(debug_assertions)]
        pipeline_bound: false,
    };
    assert!(device.supports_indexed_tiles());
    let before = VALIDATION_ERRORS.load(Ordering::Relaxed);
    device.begin_frame();
    let mut solid_texture = |color: [u8; 4]| {
        let texture = device.create_texture(
            ImageBufferKind::Texture2D, ImageFormat::RGBA8, 1, 1, TextureFilter::Nearest, None,
        );
        device.upload_texture_immediate(&texture, &color);
        texture
    };
    let red = solid_texture([255, 0, 0, 255]);
    let translucent = solid_texture([0, 128, 0, 128]);
    let size = DeviceIntSize::new(4, 2);
    let rect = DeviceRect::from_size(size.to_f32());
    let first = CompositeInstance::new(rect, rect, api::PremultipliedColorF::WHITE, (false, false), None);
    let mut overlap = CompositeInstance::new(rect, DeviceRect::from_origin_and_size(
        DevicePoint::new(1., 0.), DeviceSize::new(2., 2.)),
        api::PremultipliedColorF::WHITE, (true, false), None);
    overlap.texture_index = 1.;
    let projection = Transform3D::ortho(0., 4., 0., 2., -1., 1.);
    device.begin_render_pass(&pass(size));
    device.set_blend_mode(BlendMode::PremultipliedAlpha);
    device.draw_tile_run(&[&red, &translucent], &[first.clone(), overlap], &projection);
    device.clear_rect(DeviceIntRect::from_size(DeviceIntSize::new(1, 2)).cast_unit(),
        Some([0., 0., 1., 1.]), None);
    device.upload_texture_immediate(&red, &[255, 255, 0, 255]);
    device.set_scissor(Some(DeviceIntRect::from_origin_and_size(
        DeviceIntPoint::new(3, 0), DeviceIntSize::new(1, 2)).cast_unit()));
    device.draw_tile_run(&[&red], &[first], &projection);
    device.delete_texture(red);
    device.delete_texture(translucent);
    device.end_render_pass(StoreOp::Store);
    device.end_frame();
    assert_eq!(pixels(&mut device, size),
        [0, 0, 255, 255, 127, 128, 0, 255, 127, 128, 0, 255, 255, 255, 0, 255].repeat(2));
    if descriptor_heap {
        let stats = owner.raw_device().wr_descriptor_heap_stats().unwrap();
        if stats.diagnostics_enabled {
            assert_eq!(stats.heap_draws, 2, "{stats:?}");
            assert_eq!(stats.legacy_draws, 0, "{stats:?}");
        }
    }
    device.deinit();
    assert_eq!(VALIDATION_ERRORS.load(Ordering::Relaxed), before);
}

#[test]
#[ignore = "Requires Vulkan and the Khronos validation layer"]
fn native_backend_orders_texture_uploads_between_draws() {
    let mut device = backend();
    let before = VALIDATION_ERRORS.load(Ordering::Relaxed);
    let size = DeviceIntSize::new(4, 2);
    device.begin_frame();
    let source = device.create_texture(
        ImageBufferKind::Texture2D,
        ImageFormat::RGBA8,
        2,
        2,
        TextureFilter::Nearest,
        None,
    );
    device.upload_texture_immediate(&source, &[255u8, 0, 0, 255].repeat(4));
    let program = device
        .create_program_linked(
            "cs_scale",
            &["TEXTURE_2D"],
            &desc::SCALE,
            &[("sColor0", TextureSlot(0))],
        )
        .unwrap();
    let vertices = device.create_buffer(BufferKind::Vertex);
    let mut instances = device.create_buffer(BufferKind::Vertex);
    let array = device.create_vertex_array(&desc::SCALE, &vertices, Some(&instances), None, 1);
    device.write_buffer(
        &mut instances,
        &[0f32, 0., 4., 2., 0., 0., 1., 1., 0.],
        VertexUsageHint::Stream,
    );
    device.bind_vertex_array(&array);
    device.begin_render_pass(&pass(size));
    device.bind_texture(TextureSlot(0), &source, Swizzle::default());
    device.bind_program(&program);
    device.set_uniforms(&program, &Transform3D::ortho(0., 4., 0., 2., -1., 1.));
    device.set_scissor(Some(
        DeviceIntRect::from_size(DeviceIntSize::new(2, 2)).cast_unit(),
    ));
    device.draw_indexed_triangles_instanced_u16(6, 1);
    device.upload_texture_immediate(&source, &[0u8, 255, 0, 255].repeat(4));
    device.set_scissor(Some(
        DeviceIntRect::from_origin_and_size(DeviceIntPoint::new(2, 0), DeviceIntSize::new(2, 2))
            .cast_unit(),
    ));
    device.draw_indexed_triangles_instanced_u16(6, 1);
    device.end_render_pass(StoreOp::Store);
    device.end_frame();
    assert_eq!(
        pixels(&mut device, size),
        [255u8, 0, 0, 255, 255, 0, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255].repeat(2)
    );
    device.delete_program(program);
    device.delete_vertex_array(array);
    device.delete_buffer(vertices);
    device.delete_buffer(instances);
    device.delete_texture(source);
    device.deinit();
    assert_eq!(VALIDATION_ERRORS.load(Ordering::Relaxed), before);
}

#[test]
#[ignore = "Requires Vulkan and the Khronos validation layer"]
fn native_backend_caches_only_identical_draw_bindings_across_frames() {
    let owner = Arc::new(device());
    let before = VALIDATION_ERRORS.load(Ordering::Relaxed);
    let mut native = RenderDevice::new(owner.clone()).unwrap();
    let size = DeviceIntSize::new(8, 1);
    let mut program = GpuBackend::create_program(&mut native, "cs_scale", &["TEXTURE_2D"]).unwrap();
    GpuBackend::link_program(
        &mut native,
        &mut program,
        &desc::SCALE,
        &[("sColor0", TextureSlot(0))],
    )
    .unwrap();
    let vertices = GpuBackend::create_buffer(&mut native, BufferKind::Vertex);
    let mut instances = GpuBackend::create_buffer(&mut native, BufferKind::Vertex);
    let array = GpuBackend::create_vertex_array(
        &mut native,
        &desc::SCALE,
        &vertices,
        Some(&instances),
        None,
        1,
    );
    let source = super::super::images::Image::new(
        &owner,
        2,
        1,
        wgt::TextureFormat::Rgba8Unorm,
        TextureFilter::Nearest,
        false,
    )
    .unwrap();
    let encoder = RenderDevice::commands(&native.owner, &mut native.encoder).unwrap();
    owner
        .upload_texture(
            encoder,
            &source.raw,
            0,
            bounds(&source),
            &[255, 0, 0, 255, 0, 255, 0, 255],
            None,
            0,
            None,
        )
        .unwrap();
    let transform = Transform3D::ortho(0., 8., 0., 1., -1., 1.);
    let mut readbacks = Vec::new();
    let mut previous = None;
    let mut initial = None;
    for frame in 0..3 {
        native.begin_frame().unwrap();
        GpuBackend::bind_vertex_array(&mut native, &array);
        native.begin_render_pass(&pass(size)).unwrap();
        assert!(GpuBackend::bind_pipeline(
            &mut native,
            &program,
            &RenderState {
                blend_mode: if frame % 2 == 0 {
                    BlendMode::None
                } else {
                    BlendMode::PremultipliedAlpha
                },
                ..RenderState::default()
            }
        ));
        GpuBackend::set_uniforms(&native, &program, &transform);
        for x in 0..8 {
            let replacement = if x == 3 {
                let image = super::super::images::Image::new(
                    &owner,
                    2,
                    1,
                    wgt::TextureFormat::Rgba8Unorm,
                    TextureFilter::Nearest,
                    false,
                )
                .unwrap();
                native.flush_pass(StoreOp::Store).unwrap();
                let encoder = RenderDevice::commands(&native.owner, &mut native.encoder).unwrap();
                owner
                    .upload_texture(
                        encoder,
                        &image.raw,
                        0,
                        bounds(&image),
                        &[0, 0, 255, 255].repeat(2),
                        None,
                        0,
                        None,
                    )
                    .unwrap();
                Some(image)
            } else {
                None
            };
            native
                .textures
                .bind_external_image(
                    TextureSlot(0),
                    replacement.unwrap_or_else(|| source.clone()),
                    if x == 2 {
                        api::ImageRendering::Auto
                    } else {
                        api::ImageRendering::Pixelated
                    },
                )
                .unwrap();
            if x == 5 {
                GpuBackend::set_uniforms(
                    &native,
                    &program,
                    &Transform3D::ortho(-1., 7., 0., 1., -1., 1.),
                );
            } else if x == 6 {
                GpuBackend::set_uniforms(&native, &program, &transform);
            } else if x == 7 {
                assert!(GpuBackend::bind_pipeline(
                    &mut native,
                    &program,
                    &RenderState {
                        blend_mode: if frame % 2 == 0 {
                            BlendMode::PremultipliedAlpha
                        } else {
                            BlendMode::None
                        },
                        ..RenderState::default()
                    }
                ));
            }
            let left = if x == 5 { 4. } else { x as f32 };
            GpuBackend::draw_instanced_batch(
                &mut native,
                &mut instances,
                crate::device::as_bytes(&[left, 0., left + 1., 1., 0.375f32, 0.5, 0.375, 0.5, 0.]),
                1,
                VertexUsageHint::Stream,
            );
            let current = native
                .pass
                .as_ref()
                .unwrap()
                .pending
                .last()
                .unwrap()
                .draw()
                .bindings
                .clone();
            if matches!(x, 0 | 4 | 6 | 7) {
                let first = initial.get_or_insert_with(|| current.clone());
                assert!(Arc::ptr_eq(first, &current), "frame {}, A/B/A draw {}", frame, x);
            }
            if let Some(old) = previous.replace(current.clone()) {
                assert_eq!(
                    Arc::ptr_eq(&old, &current),
                    x == 1 || x == 7 || (x == 0 && frame > 0),
                    "frame {frame}, draw {x}"
                );
            }
        }
        native.end_render_pass(StoreOp::Store).unwrap();
        let encoder = RenderDevice::commands(&native.owner, &mut native.encoder).unwrap();
        let readback = owner
            .encode_readback(
                encoder,
                &native.textures.output().unwrap().raw,
                0,
                DeviceIntRect::from_size(size),
                Some(ImageFormat::RGBA8),
            )
            .unwrap();
        let index = native.end_frame().unwrap();
        readbacks.push(readback.map(&owner, index).unwrap());
    }
    for mut readback in readbacks {
        let actual = readback.wait(&owner).unwrap();
        let expected = [
            255u8, 0, 0, 255, 255, 0, 0, 255, 191, 64, 0, 255, 0, 0, 255, 255, 255, 0, 0, 255, 255,
            0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255,
        ];
        for (actual, expected) in actual.iter().zip(expected) {
            assert!(
                (*actual as i16 - expected as i16).abs() <= 1,
                "{:?} versus {:?}",
                actual,
                expected
            );
        }
    }
    native.bindings.retire(native.frame.0 + 4);
    assert!(native.bindings.entries.is_empty(), "external bindings must expire");
    native.begin_frame().unwrap();
    GpuBackend::bind_vertex_array(&mut native, &array);
    native.begin_render_pass(&pass(size)).unwrap();
    assert!(GpuBackend::bind_pipeline(
        &mut native,
        &program,
        &RenderState::default()
    ));
    native
        .textures
        .bind_external_image(TextureSlot(0), source, api::ImageRendering::Pixelated)
        .unwrap();
    GpuBackend::draw_instanced_batch(
        &mut native,
        &mut instances,
        crate::device::as_bytes(&[0f32, 0., 8., 1., 0., 0., 1., 1., 0.]),
        1,
        VertexUsageHint::Stream,
    );
    let retained = Arc::downgrade(&native.pass.as_ref().unwrap().pending.last().unwrap().draw().bindings);
    let abandoned_page = Arc::downgrade(&native.instances.pages[0].buffer);
    drop(previous);
    drop(initial);
    assert!(native
        .record_result::<()>(Err("aborted frame".into()))
        .is_none());
    assert!(native.bindings.entries.is_empty());
    assert!(native.projections.entries.is_empty());
    assert!(native.pass.is_none());
    assert!(abandoned_page.upgrade().is_none());
    assert!(!native.inside_frame);
    owner.wait_for(native.submitted).unwrap();
    owner.poll().unwrap();
    assert!(retained.upgrade().is_none());
    GpuBackend::delete_program(&mut native, program);
    GpuBackend::delete_vertex_array(&mut native, array);
    GpuBackend::delete_buffer(&mut native, vertices);
    GpuBackend::delete_buffer(&mut native, instances);
    GpuBackend::deinit(&mut native);
    assert_eq!(VALIDATION_ERRORS.load(Ordering::Relaxed), before);
}

#[test]
#[ignore = "Requires Vulkan and the Khronos validation layer"]
fn native_backend_partial_clear_preserves_atlas_and_writes_requested_depth() {
    check_partial_clear(false);
}

#[test]
#[ignore = "Requires Vulkan and the Khronos validation layer"]
fn native_backend_scratch_depth_preserves_partial_color_and_clears_depth() {
    check_partial_clear(true);
}

fn check_partial_clear(scratch_depth: bool) {
    let owner = Arc::new(device());
    let mut native = RenderDevice::new(owner.clone()).unwrap();
    native.begin_frame().unwrap();
    let mut texture = native
        .textures
        .create(
            ImageBufferKind::Texture2D,
            ImageFormat::RGBA8,
            DeviceIntSize::new(4, 2),
            TextureFilter::Nearest,
            Some(RenderTargetInfo { has_depth: true }),
        )
        .unwrap();
    let (color, depth) = native
        .textures
        .render_target(texture.target_id, true)
        .unwrap();
    native
        .begin_render_pass(&RenderPassDescriptor {
            target: DrawTarget::from_texture(&texture, true),
            render_area: None,
            color_load: LoadOp::Clear([0., 0., 1., 1.]),
            depth_load: LoadOp::Clear(0.75),
        })
        .unwrap();
    native.end_render_pass(if scratch_depth { StoreOp::Discard } else { StoreOp::Store }).unwrap();
    let depth_load = if scratch_depth {
        wr::GpuBackend::scratch_depth_load_op(&native)
    } else {
        LoadOp::Clear(0.25)
    };
    native
        .begin_render_pass(&RenderPassDescriptor {
            target: DrawTarget::from_texture(&texture, true),
            render_area: Some(DeviceIntRect::from_origin_and_size(
                DeviceIntPoint::new(1, 0),
                DeviceIntSize::new(2, 1),
            )),
            color_load: LoadOp::Clear([1., 0., 0., 1.]),
            depth_load,
        })
        .unwrap();
    native.end_render_pass(StoreOp::Store).unwrap();
    let mut pixels = vec![0; 32];
    native
        .capture_into(
            color,
            DeviceIntRect::from_size(DeviceIntSize::new(4, 2)),
            ImageFormat::RGBA8,
            &mut pixels,
        )
        .unwrap();
    assert_eq!(
        pixels,
        [
            vec![0, 0, 255, 255, 255, 0, 0, 255, 255, 0, 0, 255, 0, 0, 255, 255],
            vec![0, 0, 255, 255].repeat(4)
        ]
        .concat()
    );
    let output = owner
        .create_buffer(&core::resource::BufferDescriptor {
            label: None,
            size: 512,
            usage: wgt::BufferUsages::COPY_DST | wgt::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        })
        .unwrap();
    let encoder = owner
        .create_command_encoder("depth clear readback")
        .unwrap();
    encoder.copy_texture_to_buffer(
        &wgt::TexelCopyTextureInfo {
            texture: depth.unwrap().raw.clone(),
            mip_level: 0,
            origin: wgt::Origin3d::ZERO,
            aspect: wgt::TextureAspect::DepthOnly,
        },
        &wgt::TexelCopyBufferInfo {
            buffer: output.clone(),
            layout: wgt::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(256),
                rows_per_image: None,
            },
        },
        &wgt::Extent3d {
            width: 4,
            height: 2,
            depth_or_array_layers: 1,
        },
    );
    owner
        .submit(&[super::super::tests::finish(&encoder)])
        .unwrap();
    let bytes = super::super::tests::read(&owner, &output, 512);
    let values: Vec<_> = [0usize, 4, 8, 12, 256, 260, 264, 268]
        .iter()
        .map(|&i| f32::from_ne_bytes(bytes[i..i + 4].try_into().unwrap()))
        .collect();
    assert_eq!(values, if scratch_depth { [1.0; 8] }
        else { [0.75, 0.25, 0.25, 0.75, 0.75, 0.75, 0.75, 0.75] });
    native.textures.delete(&mut texture).unwrap();
    native.end_frame().unwrap();
}

#[test]
#[ignore = "Requires Vulkan and the Khronos validation layer"]
fn native_backend_generates_mips_and_uses_scratch_for_attachment_feedback() {
    let owner = Arc::new(device());
    let before = VALIDATION_ERRORS.load(Ordering::Relaxed);
    let mut native = RenderDevice::new(owner.clone()).unwrap();
    native.begin_frame().unwrap();
    let mut texture = native
        .textures
        .create(
            ImageBufferKind::Texture2D,
            ImageFormat::RGBA8,
            DeviceIntSize::new(4, 4),
            TextureFilter::Trilinear,
            Some(RenderTargetInfo { has_depth: false }),
        )
        .unwrap();
    let colors = [
        [255u8, 0, 0, 255],
        [0, 255, 0, 255],
        [0, 0, 255, 255],
        [255, 255, 255, 255],
    ];
    let bytes: Vec<_> = (0..4)
        .flat_map(|y| (0..4).flat_map(move |x| colors[(y / 2) * 2 + x / 2]))
        .collect();
    for row in [0, 2] {
        native.upload_texture_region(
            &texture,
            DeviceIntRect::from_origin_and_size(DeviceIntPoint::new(0, row), DeviceIntSize::new(4, 2)),
            None, None, &bytes[row as usize * 16..(row as usize + 2) * 16],
        ).unwrap();
    }
    assert_eq!(native.pending_mipmaps.len(), 1);
    assert!(native.instances.pages.is_empty());
    let image = native.textures.image(&texture).unwrap();
    let read = |native: &mut RenderDevice, level, width| {
        native.flush_pass(StoreOp::Store).unwrap();
        let encoder = RenderDevice::commands(&native.owner, &mut native.encoder).unwrap();
        let readback = owner
            .encode_readback(
                encoder,
                &image.raw,
                level,
                DeviceIntRect::from_size(DeviceIntSize::new(width, width)),
                None,
            )
            .unwrap();
        let index = native.submit().unwrap();
        readback.map(&owner, index).unwrap().wait(&owner).unwrap()
    };
    assert_eq!(read(&mut native, 1, 2), colors.concat());
    let average = read(&mut native, 2, 1);
    for (&actual, expected) in average.iter().zip([128u8, 128, 128, 255]) {
        assert!(actual.abs_diff(expected) <= 1);
    }
    native
        .blit_render_target(
            ReadTarget::Texture {
                texture: texture.target_id,
            },
            DeviceIntRect::from_size(DeviceIntSize::new(2, 2)).cast_unit(),
            DrawTarget::from_texture(&texture, false),
            DeviceIntRect::from_origin_and_size(
                DeviceIntPoint::new(2, 2),
                DeviceIntSize::new(2, 2),
            )
            .cast_unit(),
            TextureFilter::Nearest,
        )
        .unwrap();
    let pixels = read(&mut native, 0, 4);
    for y in 0..4 {
        for x in 0..4 {
            assert_eq!(
                &pixels[(y * 4 + x) * 4..][..4],
                if x >= 2 && y >= 2 {
                    &colors[0]
                } else {
                    &colors[(y / 2) * 2 + x / 2]
                }
            );
        }
    }
    assert_eq!(read(&mut native, 2, 1), average);
    native.textures.delete(&mut texture).unwrap();
    native.end_frame().unwrap();
    assert_eq!(VALIDATION_ERRORS.load(Ordering::Relaxed), before);
}

#[test]
#[ignore = "Requires Vulkan and the Khronos validation layer"]
fn native_backend_uploads_bgra_directly_before_producer_bytes_are_released() {
    let mut device = backend();
    let before = VALIDATION_ERRORS.load(Ordering::Relaxed);
    assert!(matches!(device.upload_method(), UploadMethod::Immediate));
    assert!(!device.get_capabilities().supports_persistent_upload_buffers);
    let size = DeviceIntSize::new(3, 2);
    let texture = device.create_texture(
        ImageBufferKind::Texture2D,
        ImageFormat::BGRA8,
        size.width,
        size.height,
        TextureFilter::Nearest,
        None,
    );
    let mut pool = wr::UploadBufferPool::new(&mut device, 1024);
    for epoch in 0..3u8 {
        device.begin_frame();
        let mut uploader = wr::TextureUploader::new(&mut device, &mut pool);
        let mut source = vec![0xCC; 28];
        let mut expected = Vec::new();
        for y in 0..2 {
            for x in 0..3 {
                let pixel = [11 + x as u8, 29 + y as u8, 71 + epoch, 255];
                source[y * 16 + x * 4..y * 16 + x * 4 + 4].copy_from_slice(&pixel);
                expected.extend_from_slice(&pixel);
            }
        }
        assert_eq!(
            uploader.upload(
                &mut device,
                &texture,
                DeviceIntRect::from_size(size),
                Some(16),
                None,
                source.as_ptr(),
                source.len(),
            ),
            24
        );
        source.fill(0xDD);
        let mut patch = [47u8, 53, 97 + epoch, 255];
        let area = DeviceIntRect::from_origin_and_size(
            DeviceIntPoint::new(1, 1),
            DeviceIntSize::new(1, 1),
        );
        uploader.upload(
            &mut device,
            &texture,
            area,
            None,
            None,
            patch.as_ptr(),
            patch.len(),
        );
        expected[16..20].copy_from_slice(&patch);
        patch.fill(0xDD);
        uploader.flush(&mut device);
        pool.end_frame(&mut device);
        device.end_frame();
        let mut actual = vec![0; expected.len()];
        device.read_texture(&texture, ImageFormat::BGRA8, &mut actual);
        assert_eq!(actual, expected, "epoch {epoch}");
        assert!(device.failure().is_none(), "{:?}", device.failure());
        assert_eq!(pool.report_memory().texture_upload_pbos, 0);
    }
    pool.deinit(&mut device);
    device.delete_texture(texture);
    device.deinit();
    assert_eq!(VALIDATION_ERRORS.load(Ordering::Relaxed), before);
}

#[test]
#[ignore = "Requires Vulkan and the Khronos validation layer"]
fn native_backend_persistent_cpu_uploads_copy_at_flush_and_transfer_views_remain_valid() {
    use crate::device::GpuBackend;
    let owner = Arc::new(device());
    let before = VALIDATION_ERRORS.load(Ordering::Relaxed);
    let mut native = RenderDevice::new(owner).unwrap();
    native.begin_frame().unwrap();
    let mut first = native
        .textures
        .create(
            ImageBufferKind::Texture2D,
            ImageFormat::RGBA8,
            DeviceIntSize::new(2, 1),
            TextureFilter::Nearest,
            Some(RenderTargetInfo { has_depth: false }),
        )
        .unwrap();
    let mut second = native
        .textures
        .create(
            ImageBufferKind::Texture2D,
            ImageFormat::RGBA8,
            DeviceIntSize::new(2, 1),
            TextureFilter::Nearest,
            Some(RenderTargetInfo { has_depth: false }),
        )
        .unwrap();
    let mut buffer = GpuBackend::create_transfer_buffer(&mut native);
    let mapping = GpuBackend::allocate_upload_buffer(
        &mut native,
        &mut buffer,
        64,
        VertexUsageHint::Stream,
        true,
    )
    .unwrap();
    let UploadBufferMapping::Persistent(ptr) = mapping else {
        panic!("Expected persistent CPU upload storage")
    };
    let rect = DeviceIntRect::from_size(DeviceIntSize::new(2, 1));
    let red = [255u8, 0, 0, 255].repeat(2);
    let green = [0u8, 255, 0, 255].repeat(2);
    unsafe {
        std::ptr::copy_nonoverlapping(red.as_ptr(), ptr.as_ptr().cast(), 8);
    }
    GpuBackend::flush_upload_buffer(
        &mut native,
        &buffer,
        &mapping,
        8,
        &[UploadChunk {
            rect,
            stride: None,
            offset: 0,
            format_override: None,
            texture: &first,
        }],
    );
    unsafe {
        std::ptr::copy_nonoverlapping(green.as_ptr(), ptr.as_ptr().cast(), 8);
    }
    GpuBackend::flush_upload_buffer(
        &mut native,
        &buffer,
        &mapping,
        8,
        &[UploadChunk {
            rect,
            stride: None,
            offset: 0,
            format_override: None,
            texture: &second,
        }],
    );
    unsafe {
        std::ptr::write_bytes(ptr.as_ptr().cast::<u8>(), 0, 64);
    }
    native.end_frame().unwrap();
    for (texture, expected) in [(&first, red), (&second, green)] {
        let readback = GpuBackend::create_transfer_buffer_with_size(&mut native, 16);
        GpuBackend::read_pixels_into_transfer_buffer(
            &mut native,
            ReadTarget::Texture {
                texture: texture.target_id,
            },
            rect,
            ImageFormat::RGBA8,
            &readback,
        );
        {
            let mapped = GpuBackend::map_transfer_buffer(&mut native, &readback).unwrap();
            assert_eq!(&mapped.data[..8], expected);
            assert_eq!(&mapped.data[8..], &[0; 8]);
        }
        GpuBackend::delete_transfer_buffer(&mut native, readback);
    }
    GpuBackend::delete_transfer_buffer(&mut native, buffer);
    native.textures.delete(&mut first).unwrap();
    native.textures.delete(&mut second).unwrap();
    GpuBackend::deinit(&mut native);
    assert!(native.failure().is_none());
    assert_eq!(VALIDATION_ERRORS.load(Ordering::Relaxed), before);
}

#[test]
#[ignore = "Requires Vulkan and the Khronos validation layer"]
fn native_backend_failure_discards_deferred_passes_and_unsubmitted_work() {
    use crate::device::GpuBackend;
    let owner = Arc::new(device());
    let mut native = RenderDevice::new(owner.clone()).unwrap();
    native.begin_frame().unwrap();
    native
        .begin_render_pass(&pass(DeviceIntSize::new(4, 2)))
        .unwrap();
    native.clear_target(Some([1.; 4]), None, None).unwrap();
    owner.device.destroy();
    let texture = GpuBackend::create_texture(
        &mut native,
        ImageBufferKind::Texture2D,
        ImageFormat::RGBA8,
        2,
        1,
        TextureFilter::Nearest,
        None,
    );
    assert!(native.failure.get().is_none());
    assert!(native.pass.is_some());
    GpuBackend::end_render_pass(&mut native, StoreOp::Store);
    GpuBackend::end_frame(&mut native);
    assert!(native.failure().is_some());
    assert!(native.pass.is_none());
    assert!(native.encoder.is_none());
    assert_eq!(native.submitted, 0);
    GpuBackend::delete_texture(&mut native, texture);
    let mut wrapper = wr::Device {
        backend: Box::new(native),
        pending_state: RenderState::default(),
        #[cfg(debug_assertions)]
        pipeline_bound: false,
    };
    wrapper.set_color_write(false);
    wrapper.draw_indexed_triangles_instanced_u16(6, 1);
    assert!(wrapper.failure().is_some());
    wrapper.deinit();
}

#[test]
#[ignore = "Requires Vulkan and Khronos validation"]
fn native_backend_completion_publication_survives_concurrent_core_polling() {
    use std::sync::atomic::AtomicBool;
    let owner = Arc::new(device());
    let mut backend = RenderDevice::new(owner.clone()).unwrap();
    let stop = AtomicBool::new(false);
    let before = VALIDATION_ERRORS.load(Ordering::Relaxed);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !stop.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
                owner.device.poll(wgt::PollType::Poll).unwrap();
                std::thread::yield_now();
            }
        });
        let mut last = 0;
        for _ in 0..128 {
            backend.begin_frame().unwrap();
            last = backend.end_frame().unwrap();
        }
        owner.wait_for(last).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while backend.completed_submission() < last
            && std::time::Instant::now() < deadline
        {
            owner.poll().unwrap();
            std::thread::yield_now();
        }
        stop.store(true, Ordering::Release);
        assert!(backend.completed_submission() >= last);
    });
    backend.deinit();
    assert!(backend.failure().is_none());
    assert_eq!(VALIDATION_ERRORS.load(Ordering::Relaxed), before);
}

#[cfg(all(target_os = "linux", feature = "debugger"))]
#[test]
#[ignore = "Requires native X11, Vulkan presentation and Khronos validation"]
fn native_surface_capture_requests_are_consumed_without_output() {
    use super::super::{surface_testing, Options, X11Window};
    use crate::device::GpuBackend;

    super::super::tests::validation_logging();
    let window = Rc::new(unsafe { X11Window::new() });
    let mut native = RenderDevice::new_windowed(&Options {
        window: Some(window),
        validation: true,
        ..Default::default()
    })
    .unwrap();
    let before = VALIDATION_ERRORS.load(Ordering::Relaxed);
    let draw = |native: &mut RenderDevice| {
        native.begin_frame().unwrap();
        native
            .begin_render_pass(&pass(DeviceIntSize::new(64, 48)))
            .unwrap();
        native.end_render_pass(StoreOp::Store).unwrap();
        native.end_frame().unwrap();
    };

    assert!(GpuBackend::prepare_readback(&mut native).unwrap());
    draw(&mut native);
    let snapshot = native.textures.output().unwrap();
    native.begin_frame().unwrap();
    native.end_frame().unwrap();
    assert!(Arc::ptr_eq(&snapshot, &native.textures.output().unwrap()));
    let mut pixels = [0; 12];
    native
        .capture_into(
            snapshot,
            DeviceIntRect::from_origin_and_size(
                api::units::DeviceIntPoint::new(1, 1),
                DeviceIntSize::new(3, 1),
            ),
            ImageFormat::BGRA8,
            &mut pixels,
        )
        .unwrap();
    assert_eq!(pixels, [255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255]);

    assert!(GpuBackend::prepare_readback(&mut native).unwrap());
    assert!(GpuBackend::prepare_readback(&mut native).unwrap());
    native.begin_frame().unwrap();
    native.end_frame().unwrap();
    assert!(!GpuBackend::readback_ready(&native));
    draw(&mut native);
    assert!(!GpuBackend::readback_ready(&native));
    assert!(GpuBackend::prepare_readback(&mut native).unwrap());
    draw(&mut native);
    assert!(GpuBackend::readback_ready(&native));
    draw(&mut native);
    assert!(!GpuBackend::readback_ready(&native));

    assert!(GpuBackend::prepare_readback(&mut native).unwrap());
    surface_testing::ACQUIRE.with(|s| s.set(Some(wgt::SurfaceStatus::Timeout)));
    draw(&mut native);
    assert!(!GpuBackend::readback_ready(&native));
    draw(&mut native);
    assert!(!GpuBackend::readback_ready(&native));
    assert!(GpuBackend::prepare_readback(&mut native).unwrap());
    draw(&mut native);
    assert!(GpuBackend::readback_ready(&native));

    assert!(GpuBackend::prepare_readback(&mut native).unwrap());
    GpuBackend::set_surface_paused(&mut native, true).unwrap();
    GpuBackend::set_surface_paused(&mut native, false).unwrap();
    draw(&mut native);
    assert!(!GpuBackend::readback_ready(&native));
    GpuBackend::set_surface_paused(&mut native, true).unwrap();
    assert!(GpuBackend::prepare_readback(&mut native).unwrap());
    draw(&mut native);
    assert!(!GpuBackend::readback_ready(&native));
    GpuBackend::set_surface_paused(&mut native, false).unwrap();
    draw(&mut native);
    assert!(!GpuBackend::readback_ready(&native));
    assert!(GpuBackend::prepare_readback(&mut native).unwrap());
    draw(&mut native);
    assert!(GpuBackend::readback_ready(&native));
    assert!(GpuBackend::prepare_readback(&mut native).unwrap());
    native.begin_frame().unwrap();
    assert!(GpuBackend::prepare_readback(&mut native).unwrap());
    native.owner.device.destroy();
    assert!(native.operation(RenderDevice::end_frame).is_none());
    assert!(!native.capture_pending);
    assert!(!native.capture_this_frame);
    assert!(!GpuBackend::readback_ready(&native));
    GpuBackend::deinit(&mut native);
    assert_eq!(VALIDATION_ERRORS.load(Ordering::Relaxed), before);
}

#[test]
#[ignore = "Requires Vulkan and Khronos validation"]
fn native_backend_poll_drives_completion_and_mapping_with_or_without_registry() {
    let before = VALIDATION_ERRORS.load(Ordering::Relaxed);
    for registry in [true, false] {
        let owner = Arc::new(device());
        let mut backend = RenderDevice::new(owner.clone()).unwrap();
        #[cfg(target_os = "linux")]
        if registry {
            assert!(backend.external_images.is_some());
        } else {
            backend.external_images = None;
        }
        let buffer = owner
            .create_buffer(&core::resource::BufferDescriptor {
                label: None,
                size: 4,
                usage: wgt::BufferUsages::COPY_DST | wgt::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            })
            .unwrap();
        backend.begin_frame().unwrap();
        RenderDevice::commands(&backend.owner, &mut backend.encoder)
            .unwrap()
            .clear_buffer(buffer.clone(), 0, Some(4));
        let last = backend.end_frame().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        buffer.map_async(
            wgt::MapMode::Read,
            0,
            Some(4),
            Some(Box::new(move |r| {
                tx.send(r).unwrap();
            })),
        );
        for _ in 0..3 {
            let status = GpuBackend::gpu_submission_status(&mut backend, false).unwrap().unwrap();
            assert_eq!(status.submitted, last);
            assert!(matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)));
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            GpuBackend::gpu_submission_status(&mut backend, true).unwrap();
            if let Ok(result) = rx.try_recv() {
                result.unwrap();
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert!(backend.completed_submission() >= last);
        assert!(backend.in_flight.is_empty());
        assert_eq!(
            buffer.get_mapped_range(0, Some(4)).unwrap().read_slice(),
            &[0; 4]
        );
        buffer.unmap();
        backend.deinit();
        assert!(backend.failure().is_none());
    }
    assert_eq!(VALIDATION_ERRORS.load(Ordering::Relaxed), before);
}

#[test]
#[ignore = "Requires Vulkan and the Khronos validation layer"]
fn native_attachment_clears_do_not_allocate_draw_resources() {
    let owner = Arc::new(device());
    let mut native = RenderDevice::new(owner).unwrap();
    native.begin_frame().unwrap();
    let size = DeviceIntSize::new(4, 2);
    native.begin_render_pass(&pass(size)).unwrap();
    native.clear_target(Some([1., 0., 0., 1.]), None,
        Some(DeviceIntRect::from_size(DeviceIntSize::new(2, 2)).cast_unit())).unwrap();
    native.clear_target(Some([0., 1., 0., 1.]), None,
        Some(DeviceIntRect::from_origin_and_size(DeviceIntPoint::new(2, 0), DeviceIntSize::new(2, 2)).cast_unit())).unwrap();
    assert_eq!(native.pass.as_ref().unwrap().pending.len(), 2);
    assert!(native.pass.as_ref().unwrap().pending.iter()
        .all(|command| matches!(command, PassCommand::Clear { .. })));
    assert!(native.instances.pages.is_empty());
    assert!(native.bindings.entries.is_empty());
    native.end_render_pass(StoreOp::Store).unwrap();
    native.end_frame().unwrap();
    let mut wrapped = wr::Device {
        backend: Box::new(native),
        pending_state: RenderState::default(),
        #[cfg(debug_assertions)]
        pipeline_bound: false,
    };
    assert_eq!(pixels(&mut wrapped, size),
        [255u8, 0, 0, 255, 255, 0, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255].repeat(2));
    wrapped.deinit();
}


#[test]
#[ignore = "Requires Vulkan and the Khronos validation layer"]
fn passes_never_read_device_errors_and_failed_frames_do_not_submit() {
    use crate::device::GpuBackend;
    use super::super::tests::PASS_WITHOUT_ERROR_READS;

    struct PassGuard;
    impl PassGuard {
        fn new() -> Self {
            assert!(!PASS_WITHOUT_ERROR_READS.replace(true));
            Self
        }
    }
    impl Drop for PassGuard {
        fn drop(&mut self) {
            PASS_WITHOUT_ERROR_READS.set(false);
        }
    }

    for failure in 0..3 {
        let owner = Arc::new(device());
        let mut native = RenderDevice::new(owner.clone()).unwrap();
        native.begin_frame().unwrap();
        {
            let _guard = PassGuard::new();
            GpuBackend::begin_render_pass(&mut native, &pass(DeviceIntSize::new(4, 2)));
            GpuBackend::clear_rect(&mut native,
                DeviceIntRect::from_size(DeviceIntSize::new(4, 2)).cast_unit(),
                Some([1., 0., 0., 1.]), None);
            if failure == 1 {
                let _invalid = owner.create_buffer(&core::resource::BufferDescriptor {
                    label: None, size: 4, usage: wgt::BufferUsages::empty(),
                    mapped_at_creation: false,
                }).unwrap();
                // Do real work after the error, without reading the error store.
                GpuBackend::clear_rect(&mut native,
                    DeviceIntRect::from_size(DeviceIntSize::new(2, 1)).cast_unit(),
                    Some([0., 1., 0., 1.]), None);
            } else if failure == 2 {
                owner.device.destroy();
                let _invalid = owner.create_command_encoder("lost pass").unwrap();
            }
            GpuBackend::end_render_pass(&mut native, StoreOp::Store);
            assert!(native.failure().is_none());
        }
        GpuBackend::end_frame(&mut native);
        if failure == 0 {
            assert!(native.submitted > 0);
            assert!(native.failure().is_none());
        } else {
            assert_eq!(native.submitted, 0);
            assert!(native.failure().is_some());
            assert!(native.pass.is_none());
            assert!(native.encoder.is_none());
            assert!(!GpuBackend::readback_ready(&native));
        }
        GpuBackend::deinit(&mut native);
    }
}


#[test]
#[ignore = "Requires Vulkan and the Khronos validation layer"]
fn instance_ranges_remain_disjoint_across_render_passes() {
    let owner = Arc::new(device());
    let primary = owner.features().contains(wgt::Features::MAPPABLE_PRIMARY_BUFFERS);
    let mut native = RenderDevice::new(owner).unwrap();
    let size = DeviceIntSize::new(4, 2);
    native.begin_frame().unwrap();
    native.begin_render_pass(&pass(size)).unwrap();
    draw_clear_quad(&mut native, size, [0., 0., 2., 2., 1., 0., 0., 1.]);
    let first = native.instances.pages[0].buffer.clone();
    native.end_render_pass(StoreOp::Store).unwrap();
    native.begin_render_pass(&RenderPassDescriptor { color_load: LoadOp::Load, ..pass(size) }).unwrap();
    draw_clear_quad(&mut native, size, [2., 0., 4., 2., 0., 1., 0., 1.]);
    let second = native.pass.as_ref().unwrap().pending[0].draw().instances.as_ref().unwrap();
    if primary {
        assert!(Arc::ptr_eq(&first, &second.buffer));
        assert_eq!(second.offset, 32);
    }
    native.end_render_pass(StoreOp::Store).unwrap();
    native.end_frame().unwrap();
    let mut wrapped = wr::Device {
        backend: Box::new(native),
        pending_state: RenderState::default(),
        #[cfg(debug_assertions)]
        pipeline_bound: false,
    };
    assert_eq!(pixels(&mut wrapped, size),
        [255u8, 0, 0, 255, 255, 0, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255].repeat(2));
    wrapped.deinit();
}

#[test]
#[ignore = "Requires Vulkan and the Khronos validation layer"]
fn forward_passes_preserve_discard_initialization_and_bundle_order() {
    let owner = Arc::new(device());
    let before = VALIDATION_ERRORS.load(Ordering::Relaxed);
    let mut native = RenderDevice::new(owner.clone()).unwrap();
    let source = Image::new(&owner, 2, 2, wgt::TextureFormat::Rgba8Unorm,
        TextureFilter::Nearest, true).unwrap();
    let target = Image::new(&owner, 4, 4, wgt::TextureFormat::Rgba8Unorm,
        TextureFilter::Nearest, true).unwrap();
    let rect = DeviceIntRect::from_size(DeviceIntSize::new(2, 2));
    let target_rect = DeviceIntRect::from_size(DeviceIntSize::new(4, 4));
    let bundle = owner.device.create_render_bundle_encoder(
        &core::command::RenderBundleEncoderDescriptor {
            label: None,
            color_formats: Cow::Borrowed(&[Some(wgt::TextureFormat::Rgba8Unorm)]),
            depth_stencil: None,
            sample_count: 1,
            multiview: None,
        },
    ).finish(&Default::default());
    let mut readbacks = Vec::new();
    for (color, store, bundled) in [
        (wgt::Color::RED, wgt::StoreOp::Discard, false),
        (wgt::Color::BLUE, wgt::StoreOp::Store, true),
        (wgt::Color::GREEN, wgt::StoreOp::Store, false),
    ] {
        let encoder = RenderDevice::commands(&native.owner, &mut native.encoder).unwrap();
        let mut pass = encoder.begin_render_pass(core::command::ResolvedRenderPassDescriptor {
            color_attachments: Cow::Owned(vec![Some(core::command::RenderPassColorAttachment {
                view: source.levels[0].clone(),
                depth_slice: None,
                resolve_target: None,
                load_op: wgt::LoadOp::Clear(color),
                store_op: store,
            })]),
            ..Default::default()
        });
        if bundled {
            pass.execute_bundles(std::slice::from_ref(&bundle));
        }
        pass.end();
        native.blit_level(source.clone(), 0, target.clone(), 0,
            rect, target_rect, TextureFilter::Nearest).unwrap();
        let encoder = RenderDevice::commands(&native.owner, &mut native.encoder).unwrap();
        readbacks.push(owner.encode_readback(encoder, &target.raw, 0,
            target_rect, Some(ImageFormat::RGBA8)).unwrap());
    }
    let commands = native.finish_encoder().unwrap();
    let index = owner.submit(&[commands]).unwrap();
    for (readback, pixel) in readbacks.into_iter().zip([
        [0u8, 0, 0, 0], [0, 0, 255, 255], [0, 255, 0, 255],
    ]) {
        assert_eq!(readback.map(&owner, index).unwrap().wait(&owner).unwrap(), pixel.repeat(16));
    }
    GpuBackend::deinit(&mut native);
    assert_eq!(VALIDATION_ERRORS.load(Ordering::Relaxed), before);
}

fn draw_clear_quad(native: &mut RenderDevice, size: DeviceIntSize, data: [f32; 8]) {
    let mut program = GpuBackend::create_program(native, "ps_clear", &[]).unwrap();
    GpuBackend::link_program(native, &mut program, &desc::CLEAR, &[]).unwrap();
    let vertices = GpuBackend::create_buffer(native, BufferKind::Vertex);
    let mut instances = GpuBackend::create_buffer(native, BufferKind::Vertex);
    let array = GpuBackend::create_vertex_array(native, &desc::CLEAR,
        &vertices, Some(&instances), None, 1);
    GpuBackend::bind_vertex_array(native, &array);
    GpuBackend::bind_pipeline(native, &program, &RenderState::default());
    GpuBackend::set_uniforms(native, &program,
        &Transform3D::ortho(0., size.width as f32, 0., size.height as f32, -1., 1.));
    GpuBackend::draw_instanced_batch(native, &mut instances, as_bytes(&data),
        1, VertexUsageHint::Stream);
    GpuBackend::delete_vertex_array(native, array);
    GpuBackend::delete_buffer(native, vertices);
    GpuBackend::delete_buffer(native, instances);
    GpuBackend::delete_program(native, program);
}

#[test]
#[ignore = "Requires Vulkan and the Khronos validation layer"]
fn native_attachment_clears_validate_bounds_and_depth() {
    let before = VALIDATION_ERRORS.load(Ordering::Relaxed);
    for depth in [None, Some(0.5)] {
        let owner = Arc::new(device());
        let target = Image::new(&owner, 1, 1, wgt::TextureFormat::Rgba8Unorm,
            TextureFilter::Nearest, true).unwrap();
        let encoder = owner.create_command_encoder("invalid clear").unwrap();
        let mut pass = encoder.begin_render_pass(core::command::ResolvedRenderPassDescriptor {
            color_attachments: Cow::Owned(vec![Some(core::command::RenderPassColorAttachment {
                view: target.levels[0].clone(), depth_slice: None, resolve_target: None,
                load_op: wgt::LoadOp::Clear(wgt::Color::BLUE), store_op: wgt::StoreOp::Store,
            })]),
            ..Default::default()
        });
        pass.clear_attachments(
            depth.is_none().then_some(wgt::Color::RED), depth,
            core::command::Rect { x: 0, y: 0, w: if depth.is_none() { 2 } else { 1 }, h: 1 },
        );
        pass.end();
        let commands = encoder.finish(&Default::default());
        assert!(owner.submit(&[commands]).is_err());
    }
    assert_eq!(VALIDATION_ERRORS.load(Ordering::Relaxed), before);
}

#[test]
#[ignore = "Requires Vulkan and the Khronos validation layer"]
fn cropped_feedback_blits_match_distinct_source() {
    let owner = Arc::new(device());
    let before = VALIDATION_ERRORS.load(Ordering::Relaxed);
    let mut native = RenderDevice::new(owner.clone()).unwrap();
    native.begin_frame().unwrap();
    let size = DeviceIntSize::new(8, 6);
    let full = DeviceIntRect::from_size(size);
    let rect = |x0, y0, x1, y1| DeviceIntRect::new(
        DeviceIntPoint::new(x0, y0), DeviceIntPoint::new(x1, y1));
    let bytes: Vec<u8> = (0..6).flat_map(|y| (0..8)
        .flat_map(move |x| [x * 31, y * 41, (x + y) * 17, 255])).collect();
    for (index, (src, dst, filter)) in [
        (rect(1, 1, 6, 4), rect(2, 2, 7, 5), TextureFilter::Linear),
        (rect(-2, 1, 4, 5), rect(0, -1, 6, 3), TextureFilter::Nearest),
        (rect(0, 0, 3, 3), rect(2, 1, 7, 5), TextureFilter::Linear),
        (rect(6, 5, 1, 1), rect(-1, 0, 7, 5), TextureFilter::Linear),
    ].iter().copied().enumerate() {
        let images: Vec<_> = (0..3).map(|_| Image::new(&owner, 8, 6,
            wgt::TextureFormat::Rgba8Unorm, TextureFilter::Nearest, true).unwrap()).collect();
        let encoder = RenderDevice::commands(&native.owner, &mut native.encoder).unwrap();
        for image in &images {
            owner.upload_texture(encoder, &image.raw, 0, full, &bytes, None, 0, None).unwrap();
        }
        native.blit_level(images[0].clone(), 0, images[1].clone(), 0, src, dst, filter).unwrap();
        native.blit_level(images[2].clone(), 0, images[2].clone(), 0, src, dst, filter).unwrap();
        if index < 2 {
            assert!(native.instances.pages.is_empty(), "copy-only blit allocated draw instances");
        }
        let encoder = RenderDevice::commands(&native.owner, &mut native.encoder).unwrap();
        let readbacks: Vec<_> = images[1..].iter().map(|image|
            owner.encode_readback(encoder, &image.raw, 0, full, Some(ImageFormat::RGBA8)).unwrap()
        ).collect();
        let submitted = native.submit().unwrap();
        let pixels: Vec<_> = readbacks.into_iter().map(|readback|
            readback.map(&owner, submitted).unwrap().wait(&owner).unwrap()
        ).collect();
        assert!(pixels[0].iter().zip(&pixels[1]).all(|(a, b)| a.abs_diff(*b) <= 1),
            "feedback blit case {}", index);
    }
    native.end_frame().unwrap();
    GpuBackend::deinit(&mut native);
    assert_eq!(VALIDATION_ERRORS.load(Ordering::Relaxed), before);
}

#[test]
#[ignore = "Requires Vulkan and the Khronos validation layer"]
fn equal_size_blit_falls_back_when_target_has_no_copy_usage() {
    let owner = Arc::new(device());
    let before = VALIDATION_ERRORS.load(Ordering::Relaxed);
    let mut native = RenderDevice::new(owner.clone()).unwrap();
    native.begin_frame().unwrap();
    let source = Image::new(&owner, 2, 2, wgt::TextureFormat::Rgba8Unorm,
        TextureFilter::Nearest, false).unwrap();
    let target = Image::from_surface(owner.create_texture(&core::resource::TextureDescriptor {
        label: None,
        size: wgt::Extent3d { width: 2, height: 2, depth_or_array_layers: 1 },
        mip_level_count: 1, sample_count: 1, dimension: wgt::TextureDimension::D2,
        format: wgt::TextureFormat::Rgba8Unorm,
        usage: wgt::TextureUsages::RENDER_ATTACHMENT | wgt::TextureUsages::COPY_SRC,
        texture_binding_view_dimension: None,
        view_formats: vec![],
    }).unwrap());
    let rect = DeviceIntRect::from_size(DeviceIntSize::new(2, 2));
    let encoder = RenderDevice::commands(&native.owner, &mut native.encoder).unwrap();
    owner.upload_texture(encoder, &source.raw, 0, rect,
        &[255, 0, 0, 255].repeat(4), None, 0, None).unwrap();
    native.blit_level(source, 0, target.clone(), 0, rect, rect, TextureFilter::Nearest).unwrap();
    assert!(!native.instances.pages.is_empty());
    let encoder = RenderDevice::commands(&native.owner, &mut native.encoder).unwrap();
    let readback = owner.encode_readback(encoder, &target.raw, 0, rect, Some(ImageFormat::RGBA8)).unwrap();
    let submitted = native.end_frame().unwrap();
    assert_eq!(readback.map(&owner, submitted).unwrap().wait(&owner).unwrap(),
        [255u8, 0, 0, 255].repeat(4));
    GpuBackend::deinit(&mut native);
    assert_eq!(VALIDATION_ERRORS.load(Ordering::Relaxed), before);
}


#[test]
#[ignore = "Requires Vulkan and the Khronos validation layer"]
fn pooled_texture_uploads_preserve_copy_order_and_reuse() {
    let owner = Arc::new(device());
    let before = VALIDATION_ERRORS.load(Ordering::Relaxed);
    let mut native = RenderDevice::new(owner.clone()).unwrap();
    let source = Image::new(&owner, 2, 2, wgt::TextureFormat::Rgba8Unorm, TextureFilter::Nearest, true).unwrap();
    let target = Image::new(&owner, 2, 2, wgt::TextureFormat::Rgba8Unorm, TextureFilter::Nearest, true).unwrap();
    let rect = DeviceIntRect::from_size(DeviceIntSize::new(2, 2));
    let mut previous = None;
    let mut previous_ready = None;
    for _ in 0..3 {
        let encoder = RenderDevice::commands(&native.owner, &mut native.encoder).unwrap();
        owner.upload_texture_pooled(encoder, &source.raw, 0, rect,
            &[255, 0, 0, 255].repeat(4), None, 0, None, Some(&mut native.texture_uploads)).unwrap();
        native.blit_level(source.clone(), 0, target.clone(), 0, rect, rect, TextureFilter::Nearest).unwrap();
        let encoder = RenderDevice::commands(&native.owner, &mut native.encoder).unwrap();
        owner.upload_texture_pooled(encoder, &source.raw, 0, rect,
            &[0, 255, 0, 255].repeat(4), None, 0, None, Some(&mut native.texture_uploads)).unwrap();
        assert_eq!(native.texture_uploads.arena.pages.len(), 1);
        let page = native.texture_uploads.arena.pages[0].buffer.clone();
        if let Some(previous) = &previous { assert!(Arc::ptr_eq(previous, &page)); }
        previous = Some(page);
        let ready = native.texture_uploads.arena.pages[0].ready.as_ref().unwrap().clone();
        if let Some(previous) = &previous_ready { assert!(Arc::ptr_eq(previous, &ready)); }
        previous_ready = Some(ready);
        let old = owner.encode_readback(encoder, &target.raw, 0, rect, None).unwrap();
        let new = owner.encode_readback(encoder, &source.raw, 0, rect, None).unwrap();
        let index = native.submit().unwrap();
        assert_eq!(old.map(&owner, index).unwrap().wait(&owner).unwrap(), [255, 0, 0, 255].repeat(4));
        assert_eq!(new.map(&owner, index).unwrap().wait(&owner).unwrap(), [0, 255, 0, 255].repeat(4));
        assert_eq!(native.texture_uploads.pool.retained_bytes, 256 * 1024);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while native.texture_uploads.pool.reusable[0].ready.as_ref().unwrap().load(Ordering::Acquire) == 0 {
            owner.poll().unwrap();
            assert!(std::time::Instant::now() < deadline);
        }
    }
    GpuBackend::deinit(&mut native);
    assert_eq!(VALIDATION_ERRORS.load(Ordering::Relaxed), before);
}


#[test]
#[ignore = "Requires Vulkan and the Khronos validation layer"]
fn framebuffer_reuse_survives_attachment_replacement() {
    let owner = Arc::new(device());
    let before = VALIDATION_ERRORS.load(Ordering::Relaxed);
    let stable = Image::new(&owner, 4, 4, wgt::TextureFormat::Rgba8Unorm, TextureFilter::Nearest, true).unwrap();
    for i in 0..32 {
        let image = if i % 4 == 0 {
            Image::new(&owner, 2 + i % 3, 3, wgt::TextureFormat::Rgba8Unorm, TextureFilter::Nearest, true).unwrap()
        } else { stable.clone() };
        let encoder = owner.create_command_encoder("framebuffer reuse").unwrap();
        let color = if i % 2 == 0 { wgt::Color::RED } else { wgt::Color::GREEN };
        let attachments = [Some(core::command::RenderPassColorAttachment {
            view: image.levels[0].clone(), depth_slice: None, resolve_target: None,
            load_op: wgt::LoadOp::Clear(color), store_op: wgt::StoreOp::Store,
        })];
        encoder.begin_render_pass(core::command::ResolvedRenderPassDescriptor {
            color_attachments: Cow::Borrowed(&attachments), ..Default::default()
        }).end();
        let rect = bounds(&image);
        let readback = owner.encode_readback(&encoder, &image.raw, 0, rect, None).unwrap();
        let index = owner.submit(&[encoder.finish(&Default::default())]).unwrap();
        let expected = if i % 2 == 0 { [255, 0, 0, 255] } else { [0, 255, 0, 255] };
        assert_eq!(readback.map(&owner, index).unwrap().wait(&owner).unwrap(),
            expected.repeat((rect.width() * rect.height()) as usize));
    }
    assert_eq!(VALIDATION_ERRORS.load(Ordering::Relaxed), before);
}

#[test]
#[ignore = "Requires Vulkan and Khronos validation"]
fn native_backend_completion_tracks_writes_flushed_during_registration() {
    let owner = Arc::new(device());
    let mut backend = RenderDevice::new(owner.clone()).unwrap();
    let buffer = owner
        .create_buffer(&core::resource::BufferDescriptor {
            label: None,
            size: 4,
            usage: wgt::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
        .unwrap();
    let submission = owner.submit(&[]).unwrap();
    owner.queue.write_buffer(buffer, 0, &[1, 2, 3, 4]);
    let tail = backend.track_submission(submission).unwrap();
    assert!(tail > submission);
    assert_eq!(backend.submitted, tail);
    owner.wait_for(tail).unwrap();
    assert_eq!(backend.completed_submission(), tail);
    backend.poll().unwrap();
    assert!(backend.in_flight.is_empty());
    assert_eq!(backend.completed_submission(), tail);
    backend.deinit();
}

#[test]
#[ignore = "Requires Vulkan and the Khronos validation layer"]
fn copy_scratch_reuse_is_bounded_and_format_specific() {
    let owner = Arc::new(device());
    let mut native = RenderDevice::new(owner).unwrap();
    let size = wgt::Extent3d { width: 64, height: 64, depth_or_array_layers: 1 };
    let rgba = native.copy_scratch(size, wgt::TextureFormat::Rgba8Unorm).unwrap();
    let small = native.copy_scratch(wgt::Extent3d { width: 32, ..size }, wgt::TextureFormat::Rgba8Unorm).unwrap();
    assert!(Arc::ptr_eq(&rgba, &small));
    let bgra = native.copy_scratch(size, wgt::TextureFormat::Bgra8Unorm).unwrap();
    assert!(!Arc::ptr_eq(&rgba, &bgra));
    let large = native.copy_scratch(wgt::Extent3d { width: 4096, height: 2048, ..size },
        wgt::TextureFormat::Rgba8Unorm).unwrap();
    assert!(native.copy_scratch.is_none());
    drop(large);
    GpuBackend::deinit(&mut native);
}

#[test]
#[ignore = "Requires Vulkan and the Khronos validation layer"]
fn owned_bindings_survive_idle_frames_but_release_deleted_views() {
    let owner = Arc::new(device());
    let before = VALIDATION_ERRORS.load(Ordering::Relaxed);
    let mut native = RenderDevice::new(owner.clone()).unwrap();
    let pipeline = DrawPipeline::new(&owner,
        select_draw_shader("cs_scale", &["TEXTURE_2D"], false).unwrap(),
        wgt::TextureFormat::Rgba8Unorm, false, RenderState::default(),
        wgt::PrimitiveTopology::TriangleList).unwrap();
    let image = Image::new(&owner, 2, 2, wgt::TextureFormat::Rgba8Unorm,
        TextureFilter::Nearest, false).unwrap();
    let projection = native.projections.get(&owner, &Transform3D::identity()).unwrap();
    let textures = [(Cow::Borrowed(&image.sampled), TextureFilter::Nearest)];
    let first = native.bindings.get(&pipeline, Some(&projection), &textures,
        &native.samplers, 1, false).unwrap();
    native.bindings.retire(100);
    let second = native.bindings.get(&pipeline, Some(&projection), &textures,
        &native.samplers, 100, false).unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    let weak = Arc::downgrade(&first);
    drop((first, second));
    native.bindings.forget_view(&image.sampled);
    assert!(weak.upgrade().is_none());
    let transient = native.bindings.get(&pipeline, Some(&projection), &textures,
        &native.samplers, 101, true).unwrap();
    let weak = Arc::downgrade(&transient);
    native.bindings.forget_view_key(Arc::as_ptr(&image.sampled) as usize);
    assert!(native.bindings.entries.is_empty());
    assert!(weak.upgrade().is_some(), "recorded commands retain their own bindings");
    drop(transient);
    assert!(weak.upgrade().is_none());
    let transient = native.bindings.get(&pipeline, Some(&projection), &textures,
        &native.samplers, 101, true).unwrap();
    let weak = Arc::downgrade(&transient);
    drop(transient);
    native.bindings.retire(105);
    assert!(weak.upgrade().is_none());
    GpuBackend::deinit(&mut native);
    assert_eq!(VALIDATION_ERRORS.load(Ordering::Relaxed), before);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "Requires Vulkan and Khronos synchronization validation"]
fn native_backend_descriptor_heap_mixed_mode_pixels_off() {
    check_descriptor_heap_mixed_mode_pixels(false, false);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "Requires descriptor heaps, diagnostics, and Khronos synchronization validation"]
fn native_backend_descriptor_heap_mixed_mode_pixels_on() {
    check_descriptor_heap_mixed_mode_pixels(true, false);
}

#[cfg(all(target_os = "linux", feature = "shared-webgpu"))]
#[test]
#[ignore = "Requires descriptor heaps, shared WebGPU and Khronos synchronization validation"]
fn native_backend_descriptor_heap_mixed_mode_pixels_shared() {
    check_descriptor_heap_mixed_mode_pixels(true, true);
}

#[cfg(target_os = "linux")]
fn check_descriptor_heap_mixed_mode_pixels(descriptor_heap: bool, shared_webgpu: bool) {
    use super::super::shader::{PreparedShader, ShaderLayouts};
    super::super::tests::validation_logging();
    let before = VALIDATION_ERRORS.load(Ordering::Relaxed);
    let owner = Arc::new(
        Device::new(&super::super::Options {
            validation: true,
            descriptor_heap,
            shared_webgpu,
            ..Default::default()
        })
        .unwrap(),
    );
    assert_eq!(owner.descriptor_heap_enabled(), descriptor_heap);
    #[cfg(feature = "shared-webgpu")]
    assert_eq!(owner.shared.is_some(), shared_webgpu);
    #[cfg(feature = "shared-webgpu")]
    if shared_webgpu {
        // Submit and retire pending writes before drawing, so the encoder pool
        // can hand the renderer an encoder created during core queue startup.
        super::super::shared_device_tests::round_trip(&owner.device, &owner.queue, 23);
    }
    let mut native = RenderDevice::new(owner.clone()).unwrap();
    let size = DeviceIntSize::new(8, 1);
    let shader = select_draw_shader("cs_scale", &["TEXTURE_2D"], false).unwrap();
    let template = DrawPipeline::new(
        &owner,
        shader,
        wgt::TextureFormat::Rgba8Unorm,
        false,
        RenderState::default(),
        wgt::PrimitiveTopology::TriangleList,
    )
    .unwrap();
    let projection_dynamic = template.prepared.layouts.projection_dynamic;
    let stages = |bits| wgt::ShaderStagesWebGPU::from_bits_retain(bits).into();
    // The unused storage binding deliberately selects the ordinary descriptor path.
    let legacy_bindings =
        owner
            .device
            .create_bind_group_layout(&core::binding_model::BindGroupLayoutDescriptor {
                label: Some("WR heap test ordinary bindings".into()),
                entries: Cow::Owned(vec![
                    wgt::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: stages(shader.projection_stages),
                        ty: wgt::BindingType::Buffer {
                            ty: wgt::BufferBindingType::Uniform,
                            has_dynamic_offset: projection_dynamic,
                            min_binding_size: std::num::NonZeroU64::new(64),
                        },
                        count: None,
                    },
                    wgt::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: stages(shader.textures[0].stages),
                        ty: wgt::BindingType::Texture {
                            sample_type: wgt::TextureSampleType::Float { filterable: true },
                            view_dimension: wgt::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgt::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: stages(shader.textures[0].sampler_stages),
                        ty: wgt::BindingType::Sampler(wgt::SamplerBindingType::Filtering),
                        count: None,
                    },
                    wgt::BindGroupLayoutEntry {
                        binding: 3,
                        visibility: stages(shader.projection_stages),
                        ty: wgt::BindingType::Buffer {
                            ty: wgt::BufferBindingType::Storage { read_only: true },
                            has_dynamic_offset: false,
                            min_binding_size: std::num::NonZeroU64::new(16),
                        },
                        count: None,
                    },
                ]),
            });
    owner.check().unwrap();
    let legacy_layout =
        owner
            .device
            .create_pipeline_layout(&core::binding_model::PipelineLayoutDescriptor {
                label: Some("WR heap test ordinary layout".into()),
                bind_group_layouts: Cow::Owned(vec![Some(legacy_bindings.clone())]),
                immediate_size: 0,
            });
    let (vertex, instances, vertex_stride, instance_stride) =
        super::super::vertex_layout::vertex_layouts(&desc::SCALE, shader).unwrap();
    let stage = |module| core::pipeline::ProgrammableStageDescriptor {
        module,
        entry_point: Some("main".into()),
        constants: Default::default(),
        zero_initialize_workgroup_memory: true,
    };
    let legacy_raw = owner.device.create_render_pipeline(
        core::pipeline::RenderPipelineDescriptor {
            label: Some("WR heap test ordinary pipeline".into()),
            layout: Some(legacy_layout.clone()),
            vertex: core::pipeline::VertexState {
                stage: stage(template.prepared.vertex.clone()),
                buffers: Cow::Owned(vec![
                    Some(core::pipeline::VertexBufferLayout {
                        array_stride: vertex_stride.max(4),
                        step_mode: wgt::VertexStepMode::Vertex,
                        attributes: Cow::Owned(vertex),
                    }),
                    Some(core::pipeline::VertexBufferLayout {
                        array_stride: instance_stride,
                        step_mode: wgt::VertexStepMode::Instance,
                        attributes: Cow::Owned(instances),
                    }),
                ]),
            },
            fragment: Some(core::pipeline::FragmentState {
                stage: stage(template.prepared.fragment.clone()),
                targets: Cow::Owned(vec![Some(wgt::ColorTargetState {
                    format: wgt::TextureFormat::Rgba8Unorm,
                    blend: None,
                    write_mask: wgt::ColorWrites::ALL,
                })]),
            }),
            primitive: wgt::PrimitiveState {
                topology: wgt::PrimitiveTopology::TriangleList,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        }
        .into(),
    );
    owner.check().unwrap();
    let legacy = Arc::new(DrawPipeline {
        owner: owner.clone(),
        shader,
        prepared: Arc::new(PreparedShader {
            vertex: template.prepared.vertex.clone(),
            fragment: template.prepared.fragment.clone(),
            layouts: ShaderLayouts {
                layout: legacy_layout,
                bindings: legacy_bindings,
                projection_dynamic,
                tile_textures: None,
            },
        }),
        raw: legacy_raw,
        format: wgt::TextureFormat::Rgba8Unorm,
        has_depth: false,
        topology: wgt::PrimitiveTopology::TriangleList,
        instance_stride,
    });
    let dummy = owner
        .create_buffer_with_data(
            "WR heap test unused storage",
            &[0; 16],
            wgt::BufferUsages::STORAGE,
        )
        .unwrap();
    let source = Image::new(
        &owner,
        2,
        1,
        wgt::TextureFormat::Rgba8Unorm,
        TextureFilter::Nearest,
        false,
    )
    .unwrap();
    let blue = Image::new(
        &owner,
        2,
        1,
        wgt::TextureFormat::Rgba8Unorm,
        TextureFilter::Nearest,
        false,
    )
    .unwrap();
    let encoder = RenderDevice::commands(&native.owner, &mut native.encoder).unwrap();
    owner
        .upload_texture(
            encoder,
            &source.raw,
            0,
            bounds(&source),
            &[255, 0, 0, 255, 0, 255, 0, 255],
            None,
            0,
            None,
        )
        .unwrap();
    owner
        .upload_texture(
            encoder,
            &blue.raw,
            0,
            bounds(&blue),
            &[0, 0, 255, 255].repeat(2),
            None,
            0,
            None,
        )
        .unwrap();
    let transform = Transform3D::ortho(0., 8., 0., 1., -1., 1.);
    let matrix = projection(&transform);
    let held_projection = owner
        .create_buffer_with_data(
            "WR heap held projection",
            crate::device::as_bytes(&matrix),
            wgt::BufferUsages::UNIFORM,
        )
        .unwrap();
    // Keep both pages live and force actual page A -> B -> A use while rendering.
    let mut held = Vec::new();
    for index in 0..257 {
        held.push(
            template
                .create_bindings(
                    Some(held_projection.clone()),
                    &[(
                        source.sampled.clone(),
                        if index == 256 {
                            TextureFilter::Linear
                        } else {
                            TextureFilter::Nearest
                        },
                    )],
                    &[],
                    &native.samplers,
                )
                .unwrap(),
        );
    }
    let custom_vertices = owner.create_buffer_with_data(
        "WR custom geometry with leading degenerate vertices",
        &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
          0, 0, 0, 0, 255, 0, 0, 0, 0, 255, 0, 0, 255, 255, 0, 0],
        wgt::BufferUsages::VERTEX,
    ).unwrap();
    let custom_indices = owner.create_buffer_with_data(
        "WR custom geometry indices", as_bytes(&[4u16, 5, 6, 6, 5, 7]),
        wgt::BufferUsages::INDEX,
    ).unwrap();
    let mut readbacks = Vec::new();
    for frame in 0..3 {
        native.begin_frame().unwrap();
        native.begin_render_pass(&pass(size)).unwrap();
        for x in 0..8 {
            let image = if x == 3 { &blue } else { &source };
            let filter = if x == 2 {
                TextureFilter::Linear
            } else {
                TextureFilter::Nearest
            };
            let current_transform = if x == 5 {
                Transform3D::ortho(-1., 7., 0., 1., -1., 1.)
            } else {
                transform
            };
            let uniform = native.projections.get(&owner, &current_transform).unwrap();
            let left = if x == 5 { 4. } else { x as f32 };
            let instance = native.instances.append(
                &owner, &mut native.instance_pool,
                as_bytes(&[left, 0., left + 1., 1., 0.375f32, 0.5, 0.375, 0.5, 0.]),
            ).unwrap();
            let mut draw = Draw {
                pipeline: template.clone(),
                bindings: template.create_bindings(
                    Some(uniform.clone()), &[(image.sampled.clone(), filter)], &[], &native.samplers,
                ).unwrap(),
                tile_textures: None,
                geometry: DrawGeometry::Quad,
                instances: Some(instance),
                first: 0,
                count: 6,
                instance_count: 1,
                scissor: DeviceIntRect::from_size(size),
            };
            if x == 6 {
                draw.geometry = DrawGeometry::Custom {
                    vertices: custom_vertices.clone(),
                    indices: Some((custom_indices.clone(), wgt::IndexFormat::Uint16)),
                };
            }
            if x % 2 == 1 {
                use self::core::binding_model::{BindGroupEntry, BindingResource, BufferBinding};
                let group =
                    owner
                        .device
                        .create_bind_group(&core::binding_model::BindGroupDescriptor {
                            label: Some("WR heap test ordinary group".into()),
                            layout: legacy.prepared.layouts.bindings.clone(),
                            entries: Cow::Owned(vec![
                                BindGroupEntry {
                                    binding: 0,
                                    resource: BindingResource::Buffer(BufferBinding {
                                        buffer: uniform,
                                        offset: 0,
                                        size: Some(64),
                                    }),
                                },
                                BindGroupEntry {
                                    binding: 1,
                                    resource: BindingResource::TextureView(image.sampled.clone()),
                                },
                                BindGroupEntry {
                                    binding: 2,
                                    resource: BindingResource::Sampler(native.samplers.get(filter)),
                                },
                                BindGroupEntry {
                                    binding: 3,
                                    resource: BindingResource::Buffer(BufferBinding {
                                        buffer: dummy.clone(),
                                        offset: 0,
                                        size: Some(16),
                                    }),
                                },
                            ]),
                        });
                owner.check().unwrap();
                draw.pipeline = legacy.clone();
                draw.bindings = group;
            } else if let Some(index) = match x {
                0 => Some(0),
                2 => Some(256),
                4 => Some(1),
                _ => None,
            } {
                draw.bindings = held[index].clone();
            }
            native.record_draw(draw).unwrap();
        }
        native.end_render_pass(StoreOp::Store).unwrap();
        let output = native.textures.output().unwrap().raw.clone();
        let encoder = RenderDevice::commands(&native.owner, &mut native.encoder).unwrap();
        let readback = owner
            .encode_readback(
                encoder,
                &output,
                0,
                DeviceIntRect::from_size(size),
                Some(ImageFormat::RGBA8),
            )
            .unwrap();
        let index = native.end_frame().unwrap();
        readbacks.push((frame, readback.map(&owner, index).unwrap()));
    }
    for (frame, mut readback) in readbacks {
        let actual = readback.wait(&owner).unwrap();
        let expected = [
            255u8, 0, 0, 255, 255, 0, 0, 255, 191, 64, 0, 255, 0, 0, 255, 255, 255, 0, 0, 255, 255,
            0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255,
        ];
        for (actual, expected) in actual.iter().zip(expected) {
            assert!(
                (*actual as i16 - expected as i16).abs() <= 1,
                "frame{}: {} vs{}",
                frame,
                actual,
                expected
            );
        }
        eprintln!("WR_HEAP_PIXEL_FRAME {frame} {:?}", actual);
    }
    owner.poll().unwrap();
    let stats = owner.raw_device().wr_descriptor_heap_stats();
    if owner.descriptor_heap_enabled() {
        let stats = stats.unwrap();
        assert!(
            stats.diagnostics_enabled,
            "Build with descriptor-heap-diagnostics"
        );
        assert!(
            stats.heap_draws > 0
                && stats.legacy_draws > 0
                && stats.heap_binds > 0
                && stats.legacy_binds > 0,
            "{:?}",
            stats
        );
        assert_eq!(stats.pages, 2, "{stats:?}");
        let live = stats.live_slots;
        drop(held);
        owner.poll().unwrap();
        let after_drop = owner.raw_device().wr_descriptor_heap_stats().unwrap();
        assert!(
            after_drop.live_slots < live,
            "Retired heap groups must release their slots"
        );
        let replacement = template
            .create_bindings(
                Some(held_projection),
                &[(source.sampled.clone(), TextureFilter::Nearest)],
                &[],
                &native.samplers,
            )
            .unwrap();
        let after_reuse = owner.raw_device().wr_descriptor_heap_stats().unwrap();
        assert_eq!(after_reuse.pages, 2, "Freed slots must be reused");
        assert_eq!(after_reuse.live_slots, after_drop.live_slots + 1);
        drop(replacement);
        eprintln!("WR_HEAP_PIXEL_STATS {after_reuse:?}");
    } else {
        assert!(stats.is_none());
        eprintln!("WR_HEAP_PIXEL_STATS ordinary-only");
    }
    GpuBackend::deinit(&mut native);
    assert_eq!(VALIDATION_ERRORS.load(Ordering::Relaxed), before);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "Requires descriptor heaps, diagnostics, descriptor indexing and Vulkan validation"]
fn descriptor_heap_switch_rebinds_indexed_tile_groups_once() {
    use crate::gpu_types::CompositeInstance;

    super::super::tests::validation_logging();
    let errors = VALIDATION_ERRORS.load(Ordering::Relaxed);
    let owner = Arc::new(Device::new(&super::super::Options {
        validation: true, descriptor_heap: true, ..Default::default()
    }).unwrap());
    assert!(owner.descriptor_heap_enabled());
    let mut native = RenderDevice::new(owner.clone()).unwrap();
    native.tiles.pipelines.push((RenderState::default(), DrawPipeline::new(
        &owner, &super::super::shaders::TILE_SHADER, wgt::TextureFormat::Rgba8Unorm,
        false, RenderState::default(), wgt::PrimitiveTopology::TriangleList,
    ).unwrap()));
    let mut device = wr::Device {
        backend: Box::new(native),
        pending_state: RenderState::default(),
        #[cfg(debug_assertions)]
        pipeline_bound: false,
    };
    assert!(device.supports_indexed_tiles());
    let size = DeviceIntSize::new(4, 2);
    let projection = Transform3D::ortho(0., 4., 0., 2., -1., 1.);
    device.begin_frame();
    let red = device.create_texture(
        ImageBufferKind::Texture2D, ImageFormat::RGBA8, 1, 1, TextureFilter::Nearest, None,
    );
    device.upload_texture_immediate(&red, &[255, 0, 0, 255]);
    let program = device.create_program_linked("ps_clear", &[], &desc::CLEAR, &[]).unwrap();
    let vertices = device.create_buffer(BufferKind::Vertex);
    let mut instances = device.create_buffer(BufferKind::Vertex);
    let array = device.create_vertex_array(&desc::CLEAR, &vertices, Some(&instances), None, 1);
    device.write_buffer(&mut instances, &[0f32, 0., 2., 2., 0., 0., 1., 1.], VertexUsageHint::Stream);
    device.bind_vertex_array(&array);
    let rect = DeviceRect::from_size(size.to_f32());
    let tile = CompositeInstance::new(rect, rect, api::PremultipliedColorF::WHITE, (false, false), None);
    device.begin_render_pass(&pass(size));
    device.draw_tile_run(&[&red], &[tile.clone()], &projection);
    device.bind_program(&program);
    device.set_uniforms(&program, &projection);
    device.draw_indexed_triangles_instanced_u16(6, 1);
    device.set_scissor(Some(DeviceIntRect::from_origin_and_size(
        DeviceIntPoint::new(2, 0), DeviceIntSize::new(2, 2),
    ).cast_unit()));
    device.draw_tile_run(&[&red], &[tile], &projection);
    device.end_render_pass(StoreOp::Store);
    device.end_frame();
    assert_eq!(pixels(&mut device, size),
        [0, 0, 255, 255, 0, 0, 255, 255, 255, 0, 0, 255, 255, 0, 0, 255].repeat(2));
    let stats = owner.raw_device().wr_descriptor_heap_stats().unwrap();
    assert!(stats.diagnostics_enabled, "Build with descriptor-heap-diagnostics");
    assert_eq!(stats.heap_draws, 1, "{stats:?}");
    assert_eq!(stats.legacy_draws, 2, "{stats:?}");
    assert_eq!(stats.legacy_binds, 4, "Each indexed-tile draw binds two groups: {stats:?}");
    device.delete_program(program);
    device.delete_vertex_array(array);
    device.delete_buffer(vertices);
    device.delete_buffer(instances);
    device.delete_texture(red);
    device.deinit();
    assert_eq!(VALIDATION_ERRORS.load(Ordering::Relaxed), errors);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "Requires descriptor heaps, diagnostics, descriptor indexing and Vulkan validation"]
fn descriptor_heap_indexed_tiles_use_full_table_and_projection_cache() {
    use crate::gpu_types::CompositeInstance;

    super::super::tests::validation_logging();
    let errors = VALIDATION_ERRORS.load(Ordering::Relaxed);
    let owner = Arc::new(Device::new(&super::super::Options {
        validation: true, descriptor_heap: true, ..Default::default()
    }).unwrap());
    assert!(owner.descriptor_heap_enabled());
    let mut device = wr::Device {
        backend: Box::new(RenderDevice::new(owner.clone()).unwrap()),
        pending_state: RenderState::default(),
        #[cfg(debug_assertions)]
        pipeline_bound: false,
    };
    assert!(device.supports_indexed_tiles());
    let size = DeviceIntSize::new(TILE_TEXTURES as i32, 2);
    device.begin_frame();
    let mut expected = Vec::new();
    let textures: Vec<_> = (0..TILE_TEXTURES).map(|i| {
        let color = [i as u8 * 13, 255 - i as u8 * 11, i as u8 * 7, 255];
        expected.extend_from_slice(&color);
        let texture = device.create_texture(
            ImageBufferKind::Texture2D, ImageFormat::RGBA8, 1, 1, TextureFilter::Nearest, None,
        );
        device.upload_texture_immediate(&texture, &color);
        texture
    }).collect();
    device.begin_render_pass(&pass(size));
    for row in 0..2 {
        let projection = Transform3D::ortho(
            -(row as f32), TILE_TEXTURES as f32 - row as f32, 0., 2., -1., 1.,
        );
        let tiles: Vec<_> = (0..TILE_TEXTURES).map(|i| {
            let rect = DeviceRect::from_origin_and_size(
                DevicePoint::new(i as f32 - row as f32, row as f32), DeviceSize::new(1., 1.),
            );
            let mut tile = CompositeInstance::new(
                rect, rect, api::PremultipliedColorF::WHITE, (false, false), None,
            );
            tile.texture_index = i as f32;
            tile
        }).collect();
        device.draw_tile_run(&textures.iter().collect::<Vec<_>>(), &tiles, &projection);
    }
    device.end_render_pass(StoreOp::Store);
    device.end_frame();
    assert_eq!(pixels(&mut device, size), expected.repeat(2));
    let stats = owner.raw_device().wr_descriptor_heap_stats().unwrap();
    assert!(stats.diagnostics_enabled, "Build with descriptor-heap-diagnostics");
    assert_eq!(stats.heap_draws, 2, "{stats:?}");
    assert_eq!(stats.legacy_draws, 0, "{stats:?}");
    assert_eq!(stats.legacy_binds, 0, "{stats:?}");
    assert_eq!(stats.heap_binds, 1, "The table and projection changes must retain one heap page");
    for texture in textures {
        device.delete_texture(texture);
    }
    device.deinit();
    assert_eq!(VALIDATION_ERRORS.load(Ordering::Relaxed), errors);
}

#[test]
#[ignore = "Requires Vulkan and the Khronos validation layer"]
fn native_backend_pass_defaults_reset_scissor_and_keep_cropped_viewport() {
    let mut device = backend();
    let errors = VALIDATION_ERRORS.load(Ordering::Relaxed);
    let size = DeviceIntSize::new(4, 2);
    device.begin_frame();
    let program = device.create_program_linked("ps_clear", &[], &desc::CLEAR, &[]).unwrap();
    let vertices = device.create_buffer(BufferKind::Vertex);
    let mut instances = device.create_buffer(BufferKind::Vertex);
    let array = device.create_vertex_array(&desc::CLEAR, &vertices, Some(&instances), None, 1);
    device.bind_vertex_array(&array);
    device.begin_render_pass(&pass(size));
    device.bind_program(&program);
    device.set_uniforms(&program, &Transform3D::ortho(0., 4., 0., 2., -1., 1.));
    device.write_buffer(&mut instances, &[0f32, 0., 4., 2., 1., 0., 0., 1.], VertexUsageHint::Stream);
    device.set_scissor(Some(DeviceIntRect::from_size(DeviceIntSize::new(1, 1)).cast_unit()));
    device.draw_indexed_triangles_instanced_u16(6, 1);
    device.end_render_pass(StoreOp::Store);
    let mut desc = pass(size);
    desc.color_load = LoadOp::Load;
    device.begin_render_pass(&desc);
    device.bind_program(&program);
    device.write_buffer(&mut instances, &[0f32, 0., 4., 2., 0., 1., 0., 1.], VertexUsageHint::Stream);
    device.draw_indexed_triangles_instanced_u16(6, 1);
    device.end_render_pass(StoreOp::Store);
    desc.target = DrawTarget::Default {
        rect: DeviceIntRect::from_origin_and_size(DeviceIntPoint::new(1, 0), DeviceIntSize::new(2, 2)).cast_unit(),
        total_size: size.cast_unit(), surface_origin_is_top_left: true,
    };
    device.begin_render_pass(&desc);
    device.bind_program(&program);
    device.write_buffer(&mut instances, &[0f32, 0., 4., 2., 0., 0., 1., 1.], VertexUsageHint::Stream);
    device.draw_indexed_triangles_instanced_u16(6, 1);
    device.end_render_pass(StoreOp::Store);
    device.end_frame();
    let row = vec![0,255,0,255, 0,0,255,255, 0,0,255,255, 0,255,0,255];
    assert_eq!(pixels(&mut device, size), row.repeat(2));
    // Identical dynamic defaults must still be emitted for each new command buffer.
    for color in [[1.0, 0.0, 0.0, 1.0], [0.0, 1.0, 0.0, 1.0]] {
        device.begin_frame();
        device.bind_vertex_array(&array);
        device.begin_render_pass(&pass(size));
        device.bind_program(&program);
        device.set_uniforms(&program, &Transform3D::ortho(0., 4., 0., 2., -1., 1.));
        device.write_buffer(&mut instances,
            &[0f32, 0., 4., 2., color[0], color[1], color[2], color[3]], VertexUsageHint::Stream);
        device.draw_indexed_triangles_instanced_u16(6, 1);
        device.end_render_pass(StoreOp::Store);
        device.end_frame();
        let rgba = color.map(|v| (v * 255.0) as u8);
        assert_eq!(pixels(&mut device, size), rgba.repeat(8));
    }
    device.delete_program(program);
    device.delete_vertex_array(array);
    device.delete_buffer(vertices);
    device.delete_buffer(instances);
    device.deinit();
    assert_eq!(VALIDATION_ERRORS.load(Ordering::Relaxed), errors);
}

#[cfg(all(target_os = "linux", feature = "debugger"))]
#[test]
#[ignore = "Requires X11, Vulkan descriptor heaps, primary mapping and validation"]
fn window_replay_tracks_instances_bindings_and_clear_order() {
    use super::super::{Options, X11Window};
    use crate::gpu_types::CompositeInstance;

    super::super::tests::validation_logging();
    let errors = VALIDATION_ERRORS.load(Ordering::Relaxed);
    let mut native = RenderDevice::new_windowed(&Options {
        window: Some(Rc::new(unsafe { X11Window::new() })),
        validation: true,
        descriptor_heap: true,
        primary_mapping: Some(true),
        ..Default::default()
    }).unwrap();
    assert!(native.owner.descriptor_heap_enabled());
    let size = DeviceIntSize::new(64, 48);
    let rect = DeviceRect::from_size(size.to_f32());
    let projection = Transform3D::ortho(0., 64., 0., 48., -1., 1.);
    let mut texture = |color: [u8; 4]| {
        let t = native.create_texture(
            ImageBufferKind::Texture2D, ImageFormat::RGBA8, 1, 1, TextureFilter::Nearest, None,
        );
        native.upload_texture_immediate(&t, &color).unwrap();
        t
    };
    let red = texture([255, 0, 0, 255]);
    let green = texture([0, 255, 0, 255]);
    for frame in 0..24 {
        assert!(GpuBackend::prepare_readback(&mut native).unwrap());
        native.begin_frame().unwrap();
        native.begin_render_pass(&pass(size)).unwrap();
        let tile = |clip| CompositeInstance::new(
            rect, clip, api::PremultipliedColorF::WHITE, (false, false), None,
        );
        native.indexed_tiles(&[&red], &[tile(rect)], &projection, RenderState::default()).unwrap();
        let width = 8 + frame;
        let clip = DeviceRect::from_size(DeviceSize::new(width as f32, 48.));
        let overlay = if frame == 15 { &red } else { &green };
        native.indexed_tiles(&[overlay], &[tile(clip)], &projection, RenderState::default()).unwrap();
        if frame == 19 {
            native.clear_target(Some([0., 0., 1., 1.]), None, None).unwrap();
        }
        native.end_render_pass(StoreOp::Store).unwrap();
        native.end_frame().unwrap();
        let mut row = [0; 64 * 4];
        native.capture_into(
            native.textures.output().unwrap(),
            DeviceIntRect::from_size(DeviceIntSize::new(64, 1)),
            ImageFormat::BGRA8, &mut row,
        ).unwrap();
        for (x, pixel) in row.chunks_exact(4).enumerate() {
            let expected = if frame == 19 { [255, 0, 0, 255] }
                else if frame != 15 && x < width { [0, 255, 0, 255] }
                else { [0, 0, 255, 255] };
            assert_eq!(pixel, expected, "frame {frame}, x {x}");
        }
    }
    let stats = native.owner.raw_device().wr_descriptor_heap_stats().unwrap();
    if stats.diagnostics_enabled {
        assert!(stats.heap_draws > 0 && stats.heap_draws < 48, "{:?}", stats);
    }
    native.delete_texture(red);
    native.delete_texture(green);
    native.deinit();
    assert!(native.failure().is_none());
    assert_eq!(VALIDATION_ERRORS.load(Ordering::Relaxed), errors);
}
