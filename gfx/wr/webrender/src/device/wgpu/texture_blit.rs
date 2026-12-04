/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use super::*;

fn clip_source_axis(
    source: [i32; 2],
    target: [i32; 2],
    source_size: u32,
    target_size: u32,
) -> Option<[f32; 4]> {
    let s = source.map(f64::from);
    let d = target.map(f64::from);
    let ds = s[1] - s[0];
    let dd = d[1] - d[0];
    if ds == 0.0 || dd == 0.0 {
        return None;
    }
    let a = -s[0] / ds;
    let b = (f64::from(source_size) - s[0]) / ds;
    let lo = 0.0f64.max(a.min(b));
    let hi = 1.0f64.min(a.max(b));
    if lo >= hi {
        return None;
    }
    let d0 = d[0] + lo * dd;
    let d1 = d[0] + hi * dd;
    if d0.max(d1) <= 0.0 || d0.min(d1) >= f64::from(target_size) {
        return None;
    }
    // Let rasterization clip the destination without moving the shader's UV clamp edges.
    Some([
        (s[0] + lo * ds) as f32,
        (s[0] + hi * ds) as f32,
        d0 as f32,
        d1 as f32,
    ])
}

impl RenderDevice {
    pub(super) fn copy_scratch(&mut self, size: wgt::Extent3d, format: wgt::TextureFormat)
        -> Result<Arc<core::resource::Texture>>
    {
        if let Some(texture) = &self.copy_scratch {
            let desc = texture.descriptor();
            if desc.format == format && desc.size.width >= size.width
                && desc.size.height >= size.height {
                return Ok(texture.clone());
            }
        }
        let texture = self.owner.create_texture(&core::resource::TextureDescriptor {
            label: Some("WR copy scratch".into()), size, format,
            mip_level_count: 1, sample_count: 1, dimension: wgt::TextureDimension::D2,
            usage: wgt::TextureUsages::COPY_SRC | wgt::TextureUsages::COPY_DST,
            texture_binding_view_dimension: None,
            view_formats: vec![],
        }).map_err(|e| e.to_string())?;
        let (bw, bh) = format.block_dimensions();
        let bytes = u64::from(size.width.div_ceil(bw)) * u64::from(size.height.div_ceil(bh))
            * u64::from(format.block_copy_size(None).unwrap_or(16));
        // Ordered copies can reuse one scratch image; bound retention after large blits.
        self.copy_scratch = (bytes <= 16 * 1024 * 1024).then(|| texture.clone());
        Ok(texture)
    }

    pub fn blit_render_target(
        &mut self,
        source: ReadTarget,
        source_rect: FramebufferIntRect,
        target: DrawTarget,
        target_rect: FramebufferIntRect,
        filter: TextureFilter,
    ) -> Result<()> {
        if !self.prepare_default_target(target)? {
            return Ok(());
        }
        self.flush_pass(StoreOp::Store)?;
        let source = self.textures.read_target(source)?;
        let (target, _, _) = self.textures.draw_target(target)?;
        self.blit_level(
            source,
            0,
            target,
            0,
            source_rect.cast_unit(),
            target_rect.cast_unit(),
            filter,
        )
    }
    pub(super) fn schedule_mipmaps(&mut self, image: Arc<Image>) {
        if image.levels.len() > 1
            && !self.pending_mipmaps.iter().any(|old| Arc::ptr_eq(&old.raw, &image.raw))
        {
            self.pending_mipmaps.push(image);
        }
    }

    pub(super) fn flush_mipmaps(&mut self) -> Result<()> {
        if self.pending_mipmaps.is_empty() { return Ok(()); }
        let mut pending = std::mem::take(&mut self.pending_mipmaps);
        for image in pending.drain(..) {
            self.generate_mipmaps(&image)?;
        }
        self.pending_mipmaps = pending;
        Ok(())
    }

    pub(super) fn generate_mipmaps(&mut self, image: &Arc<Image>) -> Result<()> {
        for level in 1..image.levels.len() as u32 {
            let rect = |level| {
                let s = image.raw.descriptor().mip_level_size(level).unwrap();
                DeviceIntRect::from_size(DeviceIntSize::new(s.width as i32, s.height as i32))
            };
            self.blit_level(
                image.clone(),
                level - 1,
                image.clone(),
                level,
                rect(level - 1),
                rect(level),
                TextureFilter::Linear,
            )?;
        }
        Ok(())
    }
    pub(in crate::device::wgpu) fn blit_level(
        &mut self,
        mut source: Arc<Image>,
        mut source_level: u32,
        target: Arc<Image>,
        target_level: u32,
        source_rect: DeviceIntRect,
        target_rect: DeviceIntRect,
        filter: TextureFilter,
    ) -> Result<()> {
        if filter == TextureFilter::Trilinear {
            return Err("Vulkan blits require nearest or linear filtering".into());
        }
        let ss = source
            .raw
            .descriptor()
            .mip_level_size(source_level)
            .ok_or("Invalid source mip")?;
        let ts = target
            .raw
            .descriptor()
            .mip_level_size(target_level)
            .ok_or("Invalid destination mip")?;
        let Some(mut x) = clip_source_axis(
            [source_rect.min.x, source_rect.max.x],
            [target_rect.min.x, target_rect.max.x],
            ss.width,
            ts.width,
        ) else {
            return Ok(());
        };
        let Some(mut y) = clip_source_axis(
            [source_rect.min.y, source_rect.max.y],
            [target_rect.min.y, target_rect.max.y],
            ss.height,
            ts.height,
        ) else {
            return Ok(());
        };
        let copy = source.format() == target.format()
            && source.raw.descriptor().usage.contains(wgt::TextureUsages::COPY_SRC)
            && target.raw.descriptor().usage.contains(wgt::TextureUsages::COPY_DST)
            && source.raw.descriptor().sample_count == 1
            && target.raw.descriptor().sample_count == 1
            && source_rect.size() == target_rect.size()
            && source_rect.width() > 0 && source_rect.height() > 0;
        let feedback = Arc::ptr_eq(&source.raw, &target.raw) && source_level == target_level;
        if copy {
            let size = wgt::Extent3d {
                width: (x[3] - x[2]) as u32, height: (y[3] - y[2]) as u32,
                depth_or_array_layers: 1,
            };
            let mut source_info = wgt::TexelCopyTextureInfo {
                texture: source.raw.clone(), mip_level: source_level,
                origin: wgt::Origin3d { x: x[0] as u32, y: y[0] as u32, z: 0 },
                aspect: wgt::TextureAspect::All,
            };
            if feedback {
                let scratch = wgt::TexelCopyTextureInfo {
                    texture: self.copy_scratch(size, source.format())?, mip_level: 0,
                    origin: wgt::Origin3d::ZERO, aspect: wgt::TextureAspect::All,
                };
                Self::commands(&self.owner, &mut self.encoder)?
                    .copy_texture_to_texture(&source_info, &scratch, &size);
                source_info = scratch;
            }
            Self::commands(&self.owner, &mut self.encoder)?.copy_texture_to_texture(
                &source_info,
                &wgt::TexelCopyTextureInfo {
                    texture: target.raw.clone(), mip_level: target_level,
                    origin: wgt::Origin3d { x: x[2] as u32, y: y[2] as u32, z: 0 },
                    aspect: wgt::TextureAspect::All,
                },
                &size,
            );
            return Ok(());
        }
        if feedback {
            // Linear sampling needs one neighboring texel beyond the requested region.
            let padding = if filter == TextureFilter::Linear { 1 } else { 0 };
            let left = ((x[0].min(x[1]).floor() as i32) - padding).max(0) as u32;
            let top = ((y[0].min(y[1]).floor() as i32) - padding).max(0) as u32;
            let right = ((x[0].max(x[1]).ceil() as i32) + padding).min(ss.width as i32) as u32;
            let bottom = ((y[0].max(y[1]).ceil() as i32) + padding).min(ss.height as i32) as u32;
            let size = wgt::Extent3d { width: right - left, height: bottom - top, depth_or_array_layers: 1 };
            let scratch = Image::new(
                &self.owner, size.width, size.height, source.format(), TextureFilter::Nearest, false,
            )?;
            let encoder = Self::commands(&self.owner, &mut self.encoder)?;
            encoder.copy_texture_to_texture(
                &wgt::TexelCopyTextureInfo {
                    texture: source.raw.clone(), mip_level: source_level,
                    origin: wgt::Origin3d { x: left, y: top, z: 0 }, aspect: wgt::TextureAspect::All,
                },
                &wgt::TexelCopyTextureInfo {
                    texture: scratch.raw.clone(), mip_level: 0,
                    origin: wgt::Origin3d::ZERO, aspect: wgt::TextureAspect::All,
                },
                &size,
            );
            x[0] -= left as f32; x[1] -= left as f32;
            y[0] -= top as f32; y[1] -= top as f32;
            source = scratch;
            source_level = 0;
        }
        let format = target.format();
        let pipeline = if let Some(pipeline) = self.blit_pipelines.get(&format) {
            pipeline.clone()
        } else {
            let pipeline = DrawPipeline::new(
                &self.owner,
                select_draw_shader("cs_scale", &["TEXTURE_2D"], false)?,
                format,
                false,
                RenderState::default(),
                wgt::PrimitiveTopology::TriangleList,
            )
            .map_err(|e| e.to_string())?;
            self.blit_pipelines.insert(format, pipeline.clone());
            pipeline
        };
        let uniform = self.projections.get(&self.owner, &Transform3D::ortho(
            0., ts.width as f32, 0., ts.height as f32, -1., 1.,
        ))?;
        let bindings = if feedback {
            pipeline.create_bindings(Some(uniform),
                &[(source.levels[source_level as usize].clone(), filter)], &[], &self.samplers)
                .map_err(|e| e.to_string())?
        } else {
            self.bindings.get(&pipeline, Some(&uniform),
                &[(Cow::Borrowed(&source.levels[source_level as usize]), filter)],
                &self.samplers, self.frame.0, true)?
        };
        let instances = self.instances.append(
            &self.owner, &mut self.instance_pool,
            crate::device::as_bytes(&[x[2], y[2], x[3], y[3], x[0], y[0], x[1], y[1], 1.]),
        )?;
        let full = DeviceIntRect::from_size(DeviceIntSize::new(ts.width as i32, ts.height as i32));
        let draw = Draw {
            pipeline,
            bindings,
            tile_textures: None,
            vertices: self.quad.clone(),
            instances: Some(instances),
            indices: Some((self.quad_indices.clone(), wgt::IndexFormat::Uint16)),
            first: 0,
            count: 6,
            instance_count: 1,
            scissor: full,
        };
        let previous = self.pass.take();
        self.pass = Some(Pass {
            color: target,
            depth: None,
            level: target_level,
            bounds: full,
            viewport: full,
            scissor: None,
            started: false,
            descriptor: RenderPassDescriptor {
                target: DrawTarget::new_default(full.size(), true),
                render_area: None,
                color_load: LoadOp::Load,
                depth_load: LoadOp::Load,
            },
            native: None,
            state: InlineDrawState::default(),
            #[cfg(test)]
            pending: Vec::new(),
        });
        let result = self.record_draw(draw).and_then(|_| self.flush_pass(StoreOp::Store));
        self.pass = previous;
        result
    }
    pub fn copy_texture_sub_region(
        &mut self,
        source: &Texture,
        x: usize,
        y: usize,
        target: &Texture,
        dx: usize,
        dy: usize,
        width: usize,
        height: usize,
    ) -> Result<()> {
        if width == 0 || height == 0 {
            return Ok(());
        }
        self.flush_pass(StoreOp::Store)?;
        let source = self.textures.image(source)?;
        let target = self.textures.image(target)?;
        let size = wgt::Extent3d {
            width: u32::try_from(width).map_err(|e| e.to_string())?,
            height: u32::try_from(height).map_err(|e| e.to_string())?,
            depth_or_array_layers: 1,
        };
        let info = |raw: &Arc<core::resource::Texture>, x: usize, y: usize| -> Result<_> {
            Ok(wgt::TexelCopyTextureInfo {
                texture: raw.clone(),
                mip_level: 0,
                origin: wgt::Origin3d {
                    x: u32::try_from(x).map_err(|e| e.to_string())?,
                    y: u32::try_from(y).map_err(|e| e.to_string())?,
                    z: 0,
                },
                aspect: wgt::TextureAspect::All,
            })
        };
        if Arc::ptr_eq(&source.raw, &target.raw) {
            let scratch = self.copy_scratch(size, source.format())?;
            let encoder = Self::commands(&self.owner, &mut self.encoder)?;
            encoder.copy_texture_to_texture(&info(&source.raw, x, y)?, &info(&scratch, 0, 0)?, &size);
            encoder.copy_texture_to_texture(&info(&scratch, 0, 0)?, &info(&target.raw, dx, dy)?, &size);
        } else {
            let encoder = Self::commands(&self.owner, &mut self.encoder)?;
            encoder.copy_texture_to_texture(&info(&source.raw, x, y)?, &info(&target.raw, dx, dy)?, &size);
        }
        Ok(())
    }
}
