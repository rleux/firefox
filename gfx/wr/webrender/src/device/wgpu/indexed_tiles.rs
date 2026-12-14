/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use super::*;
use super::core::binding_model::{BindGroup, BindGroupDescriptor, BindGroupEntry, BindingResource};
use smallvec::SmallVec;
use super::super::shaders::{TILE_SHADER, TILE_HEAP_SHADER};

const _: () = assert!(TILE_TEXTURES == super::super::shaders::TILE_ARRAY_SIZE);

struct TileTextures {
    ids: SmallVec<[u32; TILE_TEXTURES]>,
    group: Arc<BindGroup>,
    used: usize,
    filter: TextureFilter,
    projection: Option<Transform3D<f32>>,
}

#[derive(Default)]
pub(super) struct TileCache {
    pub(super) pipelines: Vec<(RenderState, Arc<DrawPipeline>)>,
    projection: Option<(Transform3D<f32>, Arc<BindGroup>)>,
    textures: Vec<TileTextures>,
}

impl TileCache {
    pub(super) fn forget(&mut self, id: u32) {
        self.textures.retain(|entry| !entry.ids.contains(&id));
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
                    if self.owner.descriptor_heap_enabled() { &TILE_HEAP_SHADER } else { &TILE_SHADER },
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
        let heap_tiles = pipeline.prepared.layouts.tile_textures.is_none();
        let projection_group = if heap_tiles { None } else { Some(match &self.tiles.projection {
            Some((previous, group)) if previous == transform => group.clone(),
            _ => {
                let buffer = self.projections.get(&self.owner, transform)?;
                let group = self.bindings.get(
                    &pipeline, Some(&buffer), &[], &self.samplers, self.frame.0, false,
                )?;
                self.tiles.projection = Some((*transform, group.clone()));
                group
            }
        }) };
        let projection_key = heap_tiles.then_some(transform);
        let cached = self.tiles.textures.iter_mut().find(|previous| {
            previous.projection.as_ref() == projection_key && previous.filter == textures[0].filter
                && previous.ids.iter().copied().eq(textures.iter().map(|t| t.id))
        });
        let bindings = match cached {
            Some(previous) => {
                previous.used = self.frame.0;
                previous.group.clone()
            }
            None => {
                let mut views = SmallVec::<[_; TILE_TEXTURES]>::new();
                for texture in textures {
                    views.push(self.textures.sampled_view(texture)?.clone());
                }
                let mut entries = SmallVec::<[_; 3]>::new();
                if heap_tiles {
                    entries.push(BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::Buffer(core::binding_model::BufferBinding {
                            buffer: self.projections.get(&self.owner, transform)?,
                            offset: 0,
                            size: Some(64),
                        }),
                    });
                }
                entries.extend([
                    BindGroupEntry {
                        binding: u32::from(heap_tiles),
                        resource: BindingResource::TextureViewArray(Cow::Borrowed(&views)),
                    },
                    BindGroupEntry {
                        binding: 1 + u32::from(heap_tiles),
                        resource: BindingResource::Sampler(self.samplers.get(textures[0].filter)),
                    },
                ]);
                let group = self.owner.device.create_bind_group(&BindGroupDescriptor {
                    label: Some("WR indexed tile textures".into()),
                    layout: pipeline.prepared.layouts.tile_textures
                        .as_ref().unwrap_or(&pipeline.prepared.layouts.bindings).clone(),
                    entries: Cow::Borrowed(&entries),
                });
                if self.tiles.textures.len() == 16 {
                    let oldest = self.tiles.textures.iter().enumerate()
                        .min_by_key(|(_, entry)| entry.used).unwrap().0;
                    self.tiles.textures.swap_remove(oldest);
                }
                self.tiles.textures.push(TileTextures {
                    ids: textures.iter().map(|t| t.id).collect(),
                    group: group.clone(),
                    used: self.frame.0,
                    filter: textures[0].filter,
                    projection: projection_key.copied(),
                });
                group
            }
        };
        let slice = self.instances
            .for_draw(&mut self.output_instances, pass, self.surface.is_some())
            .append(&self.owner, &mut self.instance_pool, as_bytes(instances))?;
        let (bindings, tile_textures) = match projection_group {
            Some(projection) => (projection, Some(bindings)),
            None => (bindings, None),
        };
        self.record_composite(Draw {
            pipeline,
            bindings,
            tile_textures,
            geometry: DrawGeometry::Quad,
            instances: Some(slice),
            first: 0,
            count: 6,
            instance_count: u32::try_from(instances.len()).map_err(|e| e.to_string())?,
            scissor,
        })
    }
}
