/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use super::*;

struct Entry {
    draws: Vec<Draw>,
    bundle: Option<Arc<core::command::RenderBundle>>,
    used: usize,
}

#[derive(Default)]
pub(super) struct Replay {
    entries: Vec<Entry>,
    scratch: Vec<Draw>,
}

impl Replay {
    pub(super) fn take_scratch(&mut self) -> Vec<Draw> {
        std::mem::take(&mut self.scratch)
    }

    pub(super) fn retire(&mut self, frame: usize) {
        self.entries
            .retain(|entry| frame.saturating_sub(entry.used) <= 8);
    }

    fn slot(&mut self, buffer: &Arc<core::resource::Buffer>, frame: usize) -> &mut Entry {
        let index = self
            .entries
            .iter()
            .position(|entry| {
                Arc::ptr_eq(&entry.draws[0].instances.as_ref().unwrap().buffer, buffer)
            })
            .unwrap_or_else(|| {
                if self.entries.len() == 4 {
                    self.entries
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, entry)| entry.used)
                        .unwrap()
                        .0
                } else {
                    self.entries.push(Entry {
                        draws: Vec::new(),
                        bundle: None,
                        used: frame,
                    });
                    self.entries.len() - 1
                }
            });
        self.entries[index].used = frame;
        &mut self.entries[index]
    }
}

fn same_draw(a: &Draw, b: &Draw) -> bool {
    let ia = a.instances.as_ref().unwrap();
    let ib = b.instances.as_ref().unwrap();
    Arc::ptr_eq(&a.pipeline, &b.pipeline)
        && Arc::ptr_eq(&a.bindings, &b.bindings)
        && match (&a.tile_textures, &b.tile_textures) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
        && Arc::ptr_eq(&ia.buffer, &ib.buffer)
        && ia.offset == ib.offset
        && ia.size == ib.size
        && a.instance_count == b.instance_count
        && a.scissor == b.scissor
}

impl RenderDevice {
    pub(super) fn record_composite(&mut self, draw: Draw) -> Result<()> {
        self.ensure_render_pass()?;
        let pass = self.pass.as_mut().unwrap();
        if let Some(draws) = &mut pass.deferred {
            if draws.len() < 16
                && draw.scissor == pass.bounds
                && draw.first == 0
                && draw.count == 6
                && matches!(draw.geometry, DrawGeometry::Quad)
                && draw.instances.is_some()
            {
                draws.push(draw);
                return Ok(());
            }
            self.flush_deferred(false);
        }
        self.record_inline(draw);
        Ok(())
    }

    pub(super) fn flush_deferred(&mut self, at_end: bool) {
        let pass = self.pass.as_mut().unwrap();
        let Some(mut draws) = pass.deferred.take() else {
            return;
        };
        if at_end && draws.len() >= 2 {
            let buffer = &draws[0].instances.as_ref().unwrap().buffer;
            let entry = self.replay.slot(buffer, self.frame.0);
            if entry.draws.len() == draws.len()
                && draws.iter().zip(&entry.draws).all(|(a, b)| same_draw(a, b))
            {
                if entry.bundle.is_none() {
                    let mut encoder = self.owner.device.create_render_bundle_encoder(
                        &core::command::RenderBundleEncoderDescriptor {
                            label: Some("WR window composition".into()),
                            color_formats: Cow::Borrowed(&[Some(pass.color.format())]),
                            depth_stencil: None,
                            sample_count: 1,
                            multiview: None,
                        },
                    );
                    encoder.set_vertex_buffer(0, Some(self.quad.clone()), 0, None);
                    encoder.set_index_buffer(
                        self.quad_indices.clone(),
                        wgt::IndexFormat::Uint16,
                        0,
                        None,
                    );
                    for draw in &draws {
                        let instances = draw.instances.as_ref().unwrap();
                        encoder.set_pipeline(draw.pipeline.raw.clone());
                        encoder.set_bind_group(
                            0,
                            Some(draw.bindings.clone()),
                            if draw.pipeline.prepared.layouts.projection_dynamic {
                                &[0]
                            } else {
                                &[]
                            },
                        );
                        if let Some(group) = &draw.tile_textures {
                            encoder.set_bind_group(1, Some(group.clone()), &[]);
                        }
                        encoder.set_vertex_buffer(
                            1,
                            Some(instances.buffer.clone()),
                            instances.offset,
                            Some(instances.size),
                        );
                        encoder.draw_indexed(6, draw.instance_count, 0, 0, 0);
                    }
                    entry.bundle = Some(encoder.finish(&Default::default()));
                }
                pass.native
                    .as_mut()
                    .unwrap()
                    .execute_bundles(entry.bundle.as_slice());
                draws.clear();
            } else {
                // A changing pass must repeat on the same page before we allocate a secondary.
                entry.bundle = None;
                entry.draws.clone_from(&draws);
            }
        }
        for draw in draws.drain(..) {
            self.record_inline(draw);
        }
        self.replay.scratch = draws;
    }
}
