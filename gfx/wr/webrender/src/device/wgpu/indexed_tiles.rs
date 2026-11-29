/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use super::*;
use super::core::binding_model::{BindGroup, BindGroupDescriptor, BindGroupEntry, BindingResource};
use smallvec::SmallVec;
use super::super::shaders::TILE_SHADER;

const _: () = assert!(TILE_TEXTURES == super::super::shaders::TILE_ARRAY_SIZE);

struct TileTextures {
    ids: SmallVec<[u32; TILE_TEXTURES]>,
    group: Arc<BindGroup>,
}

#[derive(Default)]
pub(super) struct TileCache {
    pipelines: Vec<(RenderState, Arc<DrawPipeline>)>,
    projection: Option<(Transform3D<f32>, Arc<BindGroup>)>,
    textures: Option<TileTextures>,
}

impl TileCache {
    pub(super) fn forget(&mut self, id: u32) {
        if self
            .textures
            .as_ref()
            .is_some_and(|tiles| tiles.ids.contains(&id))
        {
            self.textures = None;
        }
    }
}

impl RenderDevice {
    pub(super) fn indexed_tiles(
        &mut self,
        textures: &[&Texture],
        instances: &[crate::gpu_types::CompositeInstance],
        transform: &Transform3D<f32>,
        state: RenderState,
    ) -> Result<()> {
        debug_assert!(!textures.is_empty() && textures.len() <= TILE_TEXTURES);
        debug_assert!(instances
            .iter()
            .all(|tile| (tile.texture_index as usize) < textures.len()));
        if self.skipped_pass {
            return Ok(());
        }
        let pass = self.pass.as_mut().ok_or("No Vulkan tile pass")?;
        let Some(scissor) = pass
            .scissor
            .unwrap_or(pass.bounds)
            .intersection(&pass.bounds)
        else {
            return Ok(());
        };
        let format = pass.color.format();
        let depth = pass.depth.is_some();
        let pipeline = match self
            .tiles
            .pipelines
            .iter()
            .find(|(key, p)| *key == state && p.format == format && p.has_depth == depth)
        {
            Some((_, p)) => p.clone(),
            None => {
                let p = DrawPipeline::new(
                    &self.owner,
                    &TILE_SHADER,
                    format,
                    depth,
                    state,
                    wgt::PrimitiveTopology::TriangleList,
                )
                .map_err(|e| e.to_string())?;
                self.tiles.pipelines.push((state, p.clone()));
                p
            }
        };
        let projection_group = match &self.tiles.projection {
            Some((previous, group)) if previous == transform => group.clone(),
            _ => {
                let buffer = self
                    .owner
                    .create_buffer_with_data(
                        "WR tile projection",
                        as_bytes(&projection(transform)),
                        wgt::BufferUsages::UNIFORM,
                    )
                    .map_err(|e| e.to_string())?;
                let group = pipeline
                    .create_bindings(Some(buffer), &[], &[], &self.samplers)
                    .map_err(|e| e.to_string())?;
                self.tiles.projection = Some((*transform, group.clone()));
                group
            }
        };
        let bindings = match &self.tiles.textures {
            Some(previous)
                if previous
                    .ids
                    .iter()
                    .copied()
                    .eq(textures.iter().map(|t| t.id)) =>
            {
                previous.group.clone()
            }
            _ => {
                let mut views = SmallVec::<[_; TILE_TEXTURES]>::new();
                for texture in textures {
                    views.push(self.textures.sampled_view(texture)?.clone());
                }
                let entries = [
                    BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::TextureViewArray(Cow::Borrowed(&views)),
                    },
                    BindGroupEntry {
                        binding: 1,
                        resource: BindingResource::Sampler(self.samplers.get(textures[0].filter)),
                    },
                ];
                let group = self.owner.device.create_bind_group(&BindGroupDescriptor {
                    label: Some("WR indexed tile textures".into()),
                    layout: pipeline
                        .prepared
                        .layouts
                        .tile_textures
                        .as_ref()
                        .unwrap()
                        .clone(),
                    entries: Cow::Borrowed(&entries),
                });
                self.tiles.textures = Some(TileTextures {
                    ids: textures.iter().map(|t| t.id).collect(),
                    group: group.clone(),
                });
                group
            }
        };
        let slice = pass.instances.append(&self.owner, as_bytes(instances))?;
        pass.pending.push(Draw {
            pipeline,
            bindings: projection_group,
            tile_textures: Some(bindings),
            vertices: self.quad.clone(),
            instances: Some(slice),
            indices: Some((self.quad_indices.clone(), wgt::IndexFormat::Uint16)),
            first: 0,
            count: 6,
            instance_count: u32::try_from(instances.len()).map_err(|e| e.to_string())?,
            scissor,
            viewport: pass.viewport,
            depth: 0.0..1.0,
        });
        Ok(())
    }
}
