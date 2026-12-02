/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use super::*;
use crate::batch::{InlineReadback, PrimitiveBatch};
use crate::device::RenderState;
pub(crate) use super::shade::{ShaderHandle, SAMPLER_BINDINGS};

pub(crate) enum PrimitiveTexture<'a> {
    Owned(&'a Texture, Swizzle),
    External(&'a ExternalTexture),
    Unused,
}

pub(crate) struct PrimitiveVariant<'a> {
    pub handle: ShaderHandle,
    pub name: &'static str,
    pub features: &'a [&'static str],
}

pub trait PrimitivePassEncoder {
    fn draw_primitive_pass(&mut self, pass: PrimitivePass<'_>);
}

pub struct PrimitivePass<'a> {
    pub(super) batches: &'a AlphaBatchContainer,
    pub(crate) target: DrawTarget,
    pub(crate) projection: &'a default::Transform3D<f32>,
    pub(crate) scissor: Option<FramebufferIntRect>,
    pub(super) tasks: &'a RenderTaskGraph,
    pub(super) resolver: &'a TextureResolver,
    pub(super) vertex_data: &'a vertex::VertexDataRing,
    pub(super) gpu_f: Option<&'a Texture>,
    pub(super) gpu_i: Option<&'a Texture>,
    pub(super) edges: Option<&'a Texture>,
    pub(super) dither: Option<&'a Texture>,
    pub(super) shaders: &'a RefCell<Shaders>,
    pub(super) flags: DebugFlags,
    pub(super) overdraw: bool,
    pub(crate) max_instances: usize,
    pub(super) history: &'a mut Option<RenderCommandLog>,
    pub(super) profile: &'a mut TransactionProfile,
    pub(super) stats: &'a mut RendererStats,
}

impl PrimitivePass<'_> {
    pub(crate) fn texture(
        &self,
        sampler: TextureSampler,
        textures: &BatchTextures,
    ) -> PrimitiveTexture<'_> {
        use TextureSampler::*;
        let source = match sampler {
            Color0 => textures.input.colors[0],
            Color1 => textures.input.colors[1],
            Color2 => textures.input.colors[2],
            ClipMask => textures.clip_mask,
            other => {
                let table = match other {
                    GpuBufferF => self.gpu_f,
                    GpuBufferI => self.gpu_i,
                    PathEdges => self.edges,
                    Dither => self.dither,
                    _ => self.vertex_data.primitive_table(other),
                };
                return table.map_or(PrimitiveTexture::Unused, |t| {
                    PrimitiveTexture::Owned(t, Swizzle::default())
                });
            }
        };
        if let TextureSource::External(external) = source {
            return PrimitiveTexture::External(&self.resolver.external_images[&external.index]);
        }
        self.resolver
            .resolve(&source)
            .map_or(PrimitiveTexture::Unused, |(texture, swizzle)| {
                PrimitiveTexture::Owned(texture, swizzle)
            })
    }

    pub(crate) fn readback(
        &self,
        readback: InlineReadback,
    ) -> Option<(FramebufferIntRect, DrawTarget, FramebufferIntRect)> {
        Renderer::composite_readback(
            self.resolver,
            self.target,
            &self.tasks[readback.src_task_id],
            &self.tasks[readback.readback_task_id],
        )
    }

    pub(crate) fn encode(
        self,
        mut draw: impl FnMut(
            &Self,
            &PrimitiveBatch,
            PrimitiveVariant<'_>,
            RenderState,
        ) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut shaders = self.shaders.borrow_mut();
        let opaque = if self.flags.contains(DebugFlags::DISABLE_OPAQUE_PASS) {
            &[][..]
        } else {
            &self.batches.opaque_batches[..]
        };
        let alpha = if self.flags.contains(DebugFlags::DISABLE_ALPHA_PASS) {
            &[][..]
        } else {
            &self.batches.alpha_batches[..]
        };
        let ordered = opaque
            .iter()
            .rev()
            .map(|b| (b, false))
            .chain(alpha.iter().map(|b| (b, true)));
        for (batch, alpha) in ordered {
            if batch.instances.is_empty() || should_skip_batch(&batch.key.kind, self.flags) {
                continue;
            }
            let features = if alpha {
                batch.features | BatchFeatures::ALPHA_PASS
            } else {
                batch.features
            };
            let handle = shaders.get_handle(&batch.key, features, self.flags);
            let (name, features) = shaders.primitive_variant(handle);
            let state = RenderState {
                blend_mode: if self.overdraw {
                    BlendMode::ShowOverdraw
                } else if alpha {
                    batch.key.blend_mode
                } else {
                    BlendMode::None
                },
                depth_test: (!opaque.is_empty()).then_some(DepthFunction::LessEqual),
                depth_write: !alpha,
                color_write: true,
            };
            draw(
                &self,
                batch,
                PrimitiveVariant {
                    handle,
                    name,
                    features,
                },
                state,
            )?;
            let count = batch.instances.len();
            if let Some(history) = self.history.as_mut() {
                history.set_shader(name);
                history.draw(count as u32);
            }
            let calls = count.div_ceil(self.max_instances);
            self.profile.add(profiler::DRAW_CALLS, calls);
            self.profile.add(profiler::VERTICES, 6 * count);
            self.stats.total_draw_calls += calls;
        }
        Ok(())
    }
}
