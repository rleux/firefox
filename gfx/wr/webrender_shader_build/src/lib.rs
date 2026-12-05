/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use regex::Regex;
use webrender_build::shader::{build_shader_strings, shader_source_from_file, ShaderVersion};
use webrender_build::shader_features::get_vulkan_shader_features;
mod compiler;
mod reflection;
pub use compiler::Compiler;
use std::borrow::Cow;
use std::collections::hash_map::DefaultHasher;
use std::collections::BTreeMap;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io;
use std::path::Path;

fn scalar_type(ty: &str) -> (&'static str, u32) {
    match ty {
        "float" => ("Float", 1),
        "vec2" => ("Float", 2),
        "vec3" => ("Float", 3),
        "vec4" => ("Float", 4),
        "int" => ("Sint", 1),
        "ivec2" => ("Sint", 2),
        "ivec3" => ("Sint", 3),
        "ivec4" => ("Sint", 4),
        "uint" => ("Uint", 1),
        "uvec2" => ("Uint", 2),
        "uvec3" => ("Uint", 3),
        "uvec4" => ("Uint", 4),
        _ => panic!("Unsupported Vulkan vertex type {}", ty),
    }
}

fn specialize_samplers(source: &str) -> io::Result<String> {
    let signature =
        Regex::new(r"(?m)^\s*(\w+)\s+(\w+)\s*\(\s*sampler2D\s+(\w+)\s*,([^)]*)\)\s*\{").unwrap();
    let mut output = source.to_owned();
    while let Some(declaration) = signature.captures(&output) {
        let range = declaration.get(0).unwrap();
        let (start, body_start) = (range.start(), range.end());
        let mut depth = 1;
        let mut end = body_start;
        for (index, character) in output[body_start..].char_indices() {
            match character {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                end = body_start + index + 1;
                break;
            }
        }
        if depth != 0 {
            return Err(io::Error::other("Unterminated Vulkan sampler helper"));
        }
        let return_type = declaration[1].to_owned();
        let name = declaration[2].to_owned();
        let parameter = declaration[3].to_owned();
        let arguments = declaration[4].to_owned();
        let body = output[body_start..end - 1].to_owned();
        output.replace_range(start..end, "");
        let calls = Regex::new(&format!(r"\b{}\s*\(\s*(\w+)\s*,", name)).unwrap();
        let mut sources = std::collections::BTreeSet::new();
        output = calls
            .replace_all(&output, |call: &regex::Captures| {
                sources.insert(call[1].to_owned());
                format!("{}_{}(", name, &call[1])
            })
            .into_owned();
        if Regex::new(&format!(r"\b{}\s*\(", name))
            .unwrap()
            .is_match(&output)
        {
            return Err(io::Error::other(format!(
                "Unsupported Vulkan sampler argument to {name}"
            )));
        }
        let parameter = Regex::new(&format!(r"\b{}\b", parameter)).unwrap();
        let mut functions = String::new();
        for sampler in sources {
            let uniform = Regex::new(&format!(r"uniform\s+sampler2D\s+{}\s*;", sampler)).unwrap();
            if !uniform.is_match(&output) {
                return Err(io::Error::other(format!(
                    "Vulkan sampler helper requires a declared sampler: {sampler}"
                )));
            }
            let body = parameter.replace_all(&body, sampler.as_str());
            functions.push_str(&format!(
                "\n{return_type} {name}_{sampler}({arguments}) {{ {body} }}\n"
            ));
        }
        output.insert_str(start, &functions);
    }
    Ok(output)
}

pub fn build(
    res: &Path,
    out: &Path,
    compiler: Compiler,
    optimize: impl Fn(String, bool) -> io::Result<String>,
) -> io::Result<()> {
    compiler.rerun_if_changed();
    let directory = out.join(format!("vulkan-shaders-{}", compiler.name()));
    fs::create_dir_all(&directory)?;
    let uniforms =
        Regex::new(r"(?m)^\s*uniform\s+(?:(?:highp|mediump|lowp)\s+)?(\w+)\s+(\w+)\s*;").unwrap();
    let interface = Regex::new(
        r"(?m)^\s*((?:(?:flat|smooth|noperspective|centroid|sample)\s+)*)(in|out)\s+(?:(?:highp|mediump|lowp)\s+)?(\w+)\s+(\w+)\s*(\[\s*\d+\s*\])?\s*;",
    )
    .unwrap();
    let mut catalog: Vec<_> = get_vulkan_shader_features().into_iter().collect();
    catalog.sort_by_key(|entry| entry.0);
    let mut sources = Vec::new();
    let mut textures = BTreeMap::new();
    for (name, variants) in catalog {
        for features in variants {
            let mut defines: Vec<_> = features.split(',').filter(|s| !s.is_empty()).collect();
            defines.push("VULKAN");
            let (vertex, fragment, _, _) =
                build_shader_strings(ShaderVersion::Gl, &defines, name, &|file| {
                    Cow::Owned(shader_source_from_file(&res.join(format!("{file}.glsl"))))
                });
            let stem = format!("{name}_{}", features.replace(',', "_"));
            let mut stages = Vec::new();
            for (stage, source) in [("vert", vertex), ("frag", fragment)] {
                let source = if features.contains("DITHERING") {
                    source
                } else {
                    optimize(source, stage == "vert")?
                };
                let path = directory.join(format!("{stem}.{stage}"));
                fs::write(&path, source.replacen("#version 150", "#version 450", 1))?;
                let source = compiler.preprocess(&path)?;
                let source = Regex::new(r"\bsampler\b")
                    .unwrap()
                    .replace_all(&source, "wr_sampler")
                    .into_owned();
                let source = specialize_samplers(&source)?;
                for declaration in uniforms.captures_iter(&source) {
                    let ty = &declaration[1];
                    let name = &declaration[2];
                    if name == "uTransform" && ty == "mat4" {
                        continue;
                    }
                    if !matches!(ty, "sampler2D" | "isampler2D" | "usampler2D") {
                        return Err(io::Error::other(format!(
                            "Unsupported Vulkan uniform {ty} {name}"
                        )));
                    }
                    if let Some(old) = textures.insert(name.to_owned(), ty.to_owned()) {
                        assert_eq!(old, ty, "Conflicting Vulkan texture type for {name}");
                    }
                }
                stages.push((path, source));
            }
            sources.push((name, features, stages));
        }
    }
    let bindings: BTreeMap<_, _> = textures
        .iter()
        .enumerate()
        .map(|(index, (name, ty))| (name.as_str(), (1 + index as u32 * 2, ty.as_str())))
        .collect();
    let variant_count = sources.len();
    let mut generated = String::from(
        "use webrender_build::vulkan::{ScalarType, TextureBinding, VertexInput, ShaderArtifact};\n",
    );
    generated.push_str("pub static SHADERS: &[ShaderArtifact] = &[\n");
    for (name, features, stages) in sources {
        let mut varying_locations = BTreeMap::new();
        for (index, (_, source)) in stages.iter().enumerate() {
            for declaration in interface.captures_iter(source) {
                if (index == 0 && &declaration[2] == "out")
                    || (index == 1 && &declaration[2] == "in")
                {
                    let columns = if declaration[3].starts_with("mat") {
                        let dimensions: Vec<_> = declaration[3][3..]
                            .split('x')
                            .map(|n| n.parse::<usize>().unwrap())
                            .collect();
                        assert!(
                            dimensions.len() <= 2 && dimensions.iter().all(|n| (2..=4).contains(n))
                        );
                        dimensions[0]
                    } else {
                        scalar_type(&declaration[3]);
                        1
                    };
                    let count = declaration
                        .get(5)
                        .map(|array| {
                            array
                                .as_str()
                                .trim_matches(['[', ']'])
                                .trim()
                                .parse::<usize>()
                                .unwrap()
                        })
                        .unwrap_or(1);
                    assert!(count > 0);
                    let columns = columns.checked_mul(count).unwrap();
                    if let Some(previous) =
                        varying_locations.insert(declaration[4].to_owned(), (0, columns))
                    {
                        assert_eq!(previous.1, columns);
                    }
                }
            }
        }
        let mut next_location = 0;
        for (location, columns) in varying_locations.values_mut() {
            *location = next_location;
            next_location += *columns;
        }
        let mut inputs = Vec::new();
        let mut reflected = Vec::new();
        let mut binaries = Vec::new();
        let mut linked_sources = Vec::new();
        let mut digest = DefaultHasher::new();
        (
            name,
            &features,
            false,
            "vulkan1.1",
            compiler.name(),
            &textures,
        )
            .hash(&mut digest);
        for (index, (path, source)) in stages.into_iter().enumerate() {
            let source = uniforms.replace_all(&source, |declaration: &regex::Captures| {
                let name = &declaration[2];
                if name == "uTransform" {
                    return "\nlayout(set = 0, binding = 0, std140) uniform Projection { mat4 uTransform; };\n".to_owned();
                }
                let (binding, ty) = bindings[name];
                let texture_type = ty.replace("sampler", "texture");
                format!("\nlayout(set = 0, binding = {binding}) uniform {texture_type} t_{name};\nlayout(set = 0, binding = {}) uniform sampler p_{name};\n#define {name} {ty}(t_{name}, p_{name})\n", binding + 1)
            });
            let source = interface.replace_all(&source, |declaration: &regex::Captures| {
                let direction = &declaration[2];
                let ty = &declaration[3];
                let name = &declaration[4];
                let location = if index == 0 && direction == "in" {
                    let location = inputs.len();
                    let (scalar, components) = scalar_type(ty);
                    inputs.push(format!("VertexInput {{ name: {name:?}, location: {location}, scalar: ScalarType::{scalar}, components: {components} }}"));
                    location
                } else if index == 1 && direction == "out" { 0 } else { varying_locations[name].0 };
                format!("\nlayout(location = {location}) {}{direction} {ty} {name}{};\n", &declaration[1], declaration.get(5).map(|v| v.as_str()).unwrap_or(""))
            });
            fs::write(&path, source.as_bytes())?;
            source.hash(&mut digest);
            linked_sources.push(path.clone());
            let binary = path.with_extension(format!(
                "{}.spv",
                path.extension().unwrap().to_str().unwrap()
            ));
            compiler.compile(&path, &binary)?;
            let reflection = compiler.reflect(&binary)?;
            reflection
                .check_stage(if index == 0 { "Vertex" } else { "Fragment" })
                .map_err(|error| io::Error::other(format!("{}: {error}", path.display())))?;
            reflected.push(reflection);
            fs::read(&binary)?.hash(&mut digest);
            binaries.push(fs::canonicalize(binary)?);
        }
        compiler.link(&linked_sources, &directory)?;
        let mut active_textures = BTreeMap::new();
        let mut projection_stages = 0;
        for (index, stage) in reflected.iter().enumerate() {
            if stage.projection {
                projection_stages |= 1 << index;
            }
            for (&binding, (name, scalar)) in &stage.textures {
                assert_eq!(bindings[name.as_str()].0, binding);
                let entry = active_textures
                    .entry(binding)
                    .or_insert((name, *scalar, 0, 0));
                assert_eq!(entry.1, *scalar);
                entry.2 |= 1 << index;
                if stage.samplers.contains(&(binding + 1)) {
                    entry.3 |= 1 << index;
                }
            }
            assert!(stage.storage_buffers.is_empty());
            for binding in &stage.samplers {
                assert!(stage.textures.contains_key(&(binding - 1)));
            }
        }
        for input in reflected[1].inputs.values() {
            let output = reflected[0]
                .outputs
                .values()
                .find(|output| output.location == input.location)
                .unwrap();
            assert_eq!(
                input, output,
                "Vulkan varying mismatch in {name} {features}"
            );
        }
        for output in reflected[1].outputs.values() {
            assert_eq!(
                (
                    output.location,
                    output.scalar,
                    output.components,
                    output.locations
                ),
                (0, "Float", 4, 1)
            );
            assert!(
                output.index == 0
                    || (output.index == 1 && features.contains("DUAL_SOURCE_BLENDING"))
            );
        }
        let varying_locations = reflected[0]
            .outputs
            .values()
            .chain(reflected[1].inputs.values())
            .map(|value| value.location + value.locations)
            .max()
            .unwrap_or(0);
        let mut active_inputs = Vec::new();
        for (input_name, input) in &reflected[0].inputs {
            assert_eq!(
                input.locations, 1,
                "Vulkan vertex arrays/matrices need explicit vertex descriptors"
            );
            let declaration = format!("VertexInput {{ name: {input_name:?}, location: {}, scalar: ScalarType::{}, components: {} }}", input.location, input.scalar, input.components);
            assert!(
                inputs.contains(&declaration),
                "SPIR-V vertex input differs from generated declaration"
            );
            active_inputs.push(declaration);
        }
        let mut native_bindings = BTreeMap::new();
        if projection_stages != 0 {
            native_bindings.insert(0, 0);
        }
        let active_bindings: std::collections::BTreeSet<_> =
            active_textures.keys().copied().collect();
        for binding in active_bindings {
            native_bindings.insert(binding, native_bindings.len() as u32);
            if active_textures
                .get(&binding)
                .map_or(false, |entry| entry.3 != 0)
            {
                native_bindings.insert(binding + 1, native_bindings.len() as u32);
            }
        }
        for (index, binary) in binaries.iter().enumerate() {
            let bytes = reflection::remap_bindings(&fs::read(binary)?, &native_bindings);
            fs::write(binary, &bytes)?;
            bytes.hash(&mut digest);
            let native = compiler.reflect(binary)?;
            let expected: BTreeMap<_, _> = reflected[index]
                .textures
                .iter()
                .map(|(binding, value)| (native_bindings[binding], value.clone()))
                .collect();
            assert_eq!(native.textures, expected);
            let expected_buffers: BTreeMap<_, _> = reflected[index]
                .storage_buffers
                .iter()
                .map(|(binding, value)| (native_bindings[binding], value.clone()))
                .collect();
            assert_eq!(native.storage_buffers, expected_buffers);
            assert_eq!(native.projection, reflected[index].projection);
            assert_eq!(native.inputs, reflected[index].inputs);
            assert_eq!(native.outputs, reflected[index].outputs);
            let mut samplers: Vec<_> = reflected[index]
                .samplers
                .iter()
                .map(|binding| native_bindings[binding])
                .collect();
            samplers.sort_unstable();
            let mut actual = native.samplers;
            actual.sort_unstable();
            assert_eq!(actual, samplers);
        }
        let texture_entries: Vec<_> = active_textures.iter().map(|(binding, (name, scalar, stages, sampler_stages))| {
            let binding = native_bindings[binding];
            format!("TextureBinding {{ name: {name:?}, binding: {binding}, scalar: ScalarType::{scalar}, stages: {stages}, sampler_stages: {sampler_stages} }}")
        }).collect();
        generated.push_str(&format!("ShaderArtifact {{ name: {name:?}, features: {features:?}, buffer_tables: false, varying_locations: {varying_locations}, vertex: include_bytes!({:?}), fragment: include_bytes!({:?}), inputs: &[{}], textures: &[{}], storage_buffers: &[], projection_stages: {projection_stages}, digest: {} }},\n",
            binaries[0].to_str().unwrap(), binaries[1].to_str().unwrap(), active_inputs.join(","), texture_entries.join(","), digest.finish()));
    }
    generated.push_str("];\n");
    generated.push_str(&indexed_tile_shader(res, out, compiler)?);
    fs::write(out.join("vulkan_shaders.rs"), generated)?;
    println!(
        "Validated {variant_count} Vulkan variants ({} stages) with spirv-val",
        variant_count * 2
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specializes_only_declared_sampler_arguments() {
        let source = "uniform sampler2D sColor0;\nvec4 sampleInput(sampler2D value, vec2 uv) { return texture(value, uv); }\nvoid main() { vec4 color = sampleInput(sColor0, vec2(0)); }";
        let result = specialize_samplers(source).unwrap();
        assert_eq!(result.matches("sampleInput_sColor0(").count(), 2);
        assert!(!result.contains("sampler2D value"));
        assert!(result.contains("texture(sColor0, uv)"));
        assert!(result.contains("sampleInput_sColor0( vec2(0))"));
        assert!(specialize_samplers(
            &source.replace("sampleInput(sColor0,", "sampleInput(unknown,")
        )
        .is_err());
        assert!(specialize_samplers(
            &source.replace("sampleInput(sColor0,", "sampleInput(selectSampler(),")
        )
        .is_err());
    }
}

#[cfg(all(test, feature = "gecko-core-shader-tests"))]
mod timestamp_normalization_tests;

fn indexed_tile_shader(res: &Path, out: &Path, compiler: Compiler) -> io::Result<String> {
    let stages = ["vert", "frag"].map(|suffix| res.join(format!("indexed_tile.{suffix}")));
    let binaries = ["vert", "frag"].map(|suffix| out.join(format!("indexed_tile.{suffix}.spv")));
    for (source, binary) in stages.iter().zip(&binaries) {
        compiler.compile(source, binary)?;
    }
    compiler.link(&stages, out)?;
    let vertex = compiler.reflect(&binaries[0])?;
    vertex.check_stage("Vertex")?;
    assert!(vertex.projection && vertex.textures.is_empty() && vertex.storage_buffers.is_empty());
    let fragment = compiler.reflect(&binaries[1])?;
    assert_eq!(fragment.entry_points, [("Fragment".into(), "main".into())]);
    assert_eq!(fragment.extensions, ["\"SPV_EXT_descriptor_indexing\""]);
    assert!(fragment.capabilities.iter().all(|cap| matches!(cap.as_str(),
        "Shader" | "ShaderNonUniform" | "SampledImageArrayNonUniformIndexing")));
    assert!(fragment.tile_sampler && !fragment.projection && fragment.textures.is_empty()
        && fragment.storage_buffers.is_empty() && fragment.samplers.is_empty());
    assert_eq!(vertex.outputs, fragment.inputs);
    let inputs: Vec<_> = vertex.inputs.iter().map(|(name, attr)| {
        format!("VertexInput {{ name: {name:?}, location: {}, scalar: ScalarType::{}, components: {} }}",
            attr.location, attr.scalar, attr.components)
    }).collect();
    let mut hash = DefaultHasher::new();
    for binary in &binaries {
        fs::read(binary)?.hash(&mut hash);
    }
    let heap_source = out.join("indexed_tile_heap.frag");
    let source = fs::read_to_string(&stages[1])?;
    assert!(source.contains("set = 1, binding = 0") && source.contains("set = 1, binding = 1"));
    fs::write(&heap_source, source
        .replace("set = 1, binding = 0", "set = 0, binding = 1")
        .replace("set = 1, binding = 1", "set = 0, binding = 2"))?;
    let heap_binary = out.join("indexed_tile_heap.frag.spv");
    compiler.compile(&heap_source, &heap_binary)?;
    compiler.link(&[stages[0].clone(), heap_source], out)?;
    let heap_fragment = compiler.reflect(&heap_binary)?;
    assert_eq!(heap_fragment.tile_array_size, fragment.tile_array_size);
    assert!(heap_fragment.tile_sampler && heap_fragment.textures.is_empty()
        && heap_fragment.storage_buffers.is_empty() && heap_fragment.samplers.is_empty());
    assert_eq!(vertex.outputs, heap_fragment.inputs);
    let mut heap_hash = DefaultHasher::new();
    fs::read(&binaries[0])?.hash(&mut heap_hash);
    fs::read(&heap_binary)?.hash(&mut heap_hash);
    Ok(format!(r#"
pub const TILE_ARRAY_SIZE: usize = {count};
pub static TILE_SHADER: ShaderArtifact = ShaderArtifact {{
    name: "indexed_tile", features: "", inputs: &[{inputs}], projection_stages: 1,
    varying_locations: 2, vertex: include_bytes!({vert:?}), fragment: include_bytes!({frag:?}),
    textures: &[], storage_buffers: &[], buffer_tables: false, digest: {digest}
}};
pub static TILE_HEAP_SHADER: ShaderArtifact = ShaderArtifact {{
    name: "indexed_tile_heap", fragment: include_bytes!({heap_frag:?}), digest: {heap_digest},
    ..TILE_SHADER
}};
"#, count = fragment.tile_array_size.unwrap(), inputs = inputs.join(","),
        vert = fs::canonicalize(&binaries[0])?, frag = fs::canonicalize(&binaries[1])?,
        digest = hash.finish(), heap_frag = fs::canonicalize(heap_binary)?,
        heap_digest = heap_hash.finish()))
}
