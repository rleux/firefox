/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use super::*;
use crate::internal_types::{FastHashMap, Swizzle};
use crate::renderer::primitive_pass::{
    PrimitivePass, PrimitiveTexture, PrimitiveVariant, ShaderHandle, SAMPLER_BINDINGS,
};
use crate::renderer::TextureSampler;
use smallvec::SmallVec;
use webrender_build::vulkan::ShaderArtifact;

struct Variant {
    shader: &'static ShaderArtifact,
    samplers: Vec<TextureSampler>,
    pipelines: Vec<(RenderState, Arc<DrawPipeline>)>,
}

#[derive(Default)]
pub(super) struct PrimitivePipelines {
    variants: FastHashMap<ShaderHandle, Variant>,
    projection: Option<(Transform3D<f32>, Arc<core::resource::Buffer>)>,
}

impl PrimitivePipelines {
    fn pipeline(
        &mut self,
        owner: &Arc<Device>,
        variant: PrimitiveVariant<'_>,
        state: RenderState,
        format: wgt::TextureFormat,
        depth: bool,
    ) -> Result<Arc<DrawPipeline>> {
        use std::collections::hash_map::Entry;
        let entry = match self.variants.entry(variant.handle) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let shader = select_draw_shader(variant.name, variant.features, false)?;
                let samplers = shader
                    .textures
                    .iter()
                    .map(|binding| {
                        SAMPLER_BINDINGS
                            .iter()
                            .find(|(name, _)| *name == binding.name)
                            .map(|(_, sampler)| *sampler)
                            .ok_or_else(|| format!("Unknown primitive sampler {}", binding.name))
                    })
                    .collect::<Result<Vec<_>>>()?;
                entry.insert(Variant {
                    shader,
                    samplers,
                    pipelines: Vec::new(),
                })
            }
        };
        if let Some((_, pipeline)) = entry
            .pipelines
            .iter()
            .find(|(s, p)| *s == state && p.format == format && p.has_depth == depth)
        {
            return Ok(pipeline.clone());
        }
        let pipeline = DrawPipeline::new(
            owner,
            entry.shader,
            format,
            depth,
            state,
            wgt::PrimitiveTopology::TriangleList,
        )
        .map_err(|e| e.to_string())?;
        entry.pipelines.push((state, pipeline.clone()));
        Ok(pipeline)
    }
}

impl RenderDevice {
    pub(super) fn primitive_pass(&mut self, inputs: PrimitivePass<'_>) -> Result<()> {
        if self.skipped_pass {
            return Ok(());
        }
        let pass = self.pass.as_mut().ok_or("No Vulkan primitive pass")?;
        let format = pass.color.format();
        let depth = pass.depth.is_some();
        let viewport = pass.viewport;
        let scissor = inputs
            .scissor
            .map(|r| r.cast_unit())
            .unwrap_or(pass.bounds)
            .intersection(&pass.bounds);
        // Legacy callers leave the pass without a scissor.
        pass.scissor = None;
        let mut current_pipeline = None;
        let mut uniform = None;
        inputs.encode(|inputs, batch, variant, state| {
            if let Some(readback) = batch.readback {
                debug_assert_eq!(batch.instances.len(), 1);
                if let Some((src, dst, rect)) = inputs.readback(readback) {
                    self.blit_render_target(
                        inputs.target.into(),
                        src,
                        dst,
                        rect,
                        TextureFilter::Linear,
                    )?;
                }
            }
            let Some(scissor) = scissor else {
                return Ok(());
            };
            let handle = variant.handle;
            let key = (handle, state);
            if current_pipeline
                .as_ref()
                .is_none_or(|(previous, _)| *previous != key)
            {
                let pipeline =
                    self.primitives
                        .pipeline(&self.owner, variant, state, format, depth)?;
                current_pipeline = Some((key, pipeline));
            }
            let pipeline = &current_pipeline.as_ref().unwrap().1;
            let pass = self.pass.as_ref().unwrap();
            let mut textures = SmallVec::new();
            for &sampler in &self.primitives.variants[&handle].samplers {
                let external;
                let (image, filter) = match inputs.texture(sampler, &batch.key.textures) {
                    PrimitiveTexture::Owned(t, swizzle) => {
                        if swizzle != Swizzle::default() {
                            return Err("Vulkan sampling swizzles are unsupported".into());
                        }
                        (self.textures.borrow_image(t)?, t.get_filter())
                    }
                    PrimitiveTexture::External(t) => {
                        external = self.external_texture_image(t)?;
                        (&*external, TextureStore::external_filter(t.image_rendering))
                    }
                    PrimitiveTexture::Unused
                        if matches!(
                            sampler,
                            TextureSampler::Color0
                                | TextureSampler::Color1
                                | TextureSampler::Color2
                                | TextureSampler::ClipMask
                        ) =>
                    {
                        (&*self.fallback, TextureFilter::Nearest)
                    }
                    PrimitiveTexture::Unused => {
                        return Err(format!("Missing Vulkan primitive input {sampler:?}"))
                    }
                };
                if Arc::ptr_eq(&image.raw, &pass.color.raw)
                    || pass
                        .depth
                        .as_ref()
                        .is_some_and(|d| Arc::ptr_eq(&image.raw, &d.raw))
                {
                    return Err("Vulkan draw attachment feedback is unsupported".into());
                }
                textures.push((image.sampled.clone(), filter));
            }
            let projection = if pipeline.shader.projection_stages == 0 {
                None
            } else {
                if uniform.is_none() {
                    let snapshot = &mut self.primitives.projection;
                    if snapshot
                        .as_ref()
                        .is_none_or(|(previous, _)| previous != inputs.projection)
                    {
                        let buffer = self
                            .owner
                            .create_buffer_with_data(
                                "WR primitive projection",
                                as_bytes(&projection(inputs.projection)),
                                wgt::BufferUsages::UNIFORM,
                            )
                            .map_err(|e| e.to_string())?;
                        *snapshot = Some((*inputs.projection, buffer));
                    }
                    uniform = Some(snapshot.as_ref().unwrap().1.clone());
                }
                uniform.clone()
            };
            let bindings = self.draw_bindings(pipeline, projection, textures)?;
            let pass = self.pass.as_mut().unwrap();
            for instances in batch.instances.chunks(inputs.max_instances) {
                let data = pass.instances.append(&self.owner, as_bytes(instances))?;
                pass.pending.push(Draw {
                    pipeline: pipeline.clone(),
                    bindings: bindings.clone(),
                    tile_textures: None,
                    vertices: self.quad.clone(),
                    instances: Some(data),
                    indices: Some((self.quad_indices.clone(), wgt::IndexFormat::Uint16)),
                    first: 0,
                    count: 6,
                    instance_count: u32::try_from(instances.len()).map_err(|e| e.to_string())?,
                    scissor,
                    viewport,
                    depth: 0.0..1.0,
                });
            }
            Ok(())
        })
    }
}
