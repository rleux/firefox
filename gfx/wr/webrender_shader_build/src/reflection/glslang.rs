/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use super::*;

pub(crate) fn reflect(source: &str) -> Reflection {
    let mut names = BTreeMap::new();
    let mut types = BTreeMap::new();
    let mut decorations = BTreeMap::<&str, BTreeMap<&str, &str>>::new();
    let mut members = BTreeMap::<(&str, &str), BTreeMap<&str, &str>>::new();
    let mut variables = Vec::new();
    let mut constants = BTreeMap::new();
    let mut result = Reflection::default();
    for line in source.lines() {
        let words: Vec<_> = line.split_whitespace().collect();
        match words.as_slice() {
            ["OpEntryPoint", stage, _, name, ..] => {
                result
                    .entry_points
                    .push((stage.to_string(), name.trim_matches('"').to_owned()));
            }
            ["OpCapability", capability] => result.capabilities.push(capability.to_string()),
            ["OpExtension", extension] => result.extensions.push(extension.to_string()),
            ["OpName", id, name] => {
                names.insert(*id, name.trim_matches('"'));
            }
            ["OpDecorate", id, key, rest @ ..] => {
                decorations
                    .entry(*id)
                    .or_default()
                    .insert(*key, rest.first().copied().unwrap_or(""));
            }
            ["OpMemberDecorate", id, member, key, rest @ ..] => {
                members
                    .entry((*id, *member))
                    .or_default()
                    .insert(*key, rest.first().copied().unwrap_or(""));
            }
            [id, "=", kind, rest @ ..] if kind.starts_with("OpType") => {
                types.insert(*id, (&kind[6..], rest.to_vec()));
            }
            [id, "=", "OpConstant", _, value] => {
                if let Ok(value) = value.parse::<u32>() {
                    constants.insert(*id, value);
                }
            }
            [id, "=", "OpVariable", pointer, storage, ..] => {
                variables.push((*id, *pointer, *storage));
            }
            _ => {}
        }
    }
    fn shape(
        id: &str,
        types: &BTreeMap<&str, (&str, Vec<&str>)>,
        constants: &BTreeMap<&str, u32>,
    ) -> (&'static str, u32, u32) {
        let (kind, args) = &types[id];
        match *kind {
            "Float" => {
                assert_eq!(args, &["32"]);
                ("Float", 1, 1)
            }
            "Int" => {
                assert_eq!(args[0], "32");
                (if args[1] == "1" { "Sint" } else { "Uint" }, 1, 1)
            }
            "Vector" => {
                let (scalar, _, _) = shape(args[0], types, constants);
                (scalar, args[1].parse().unwrap(), 1)
            }
            "Matrix" => {
                let (scalar, components, _) = shape(args[0], types, constants);
                (scalar, components, args[1].parse().unwrap())
            }
            "Array" => {
                let (scalar, components, locations) = shape(args[0], types, constants);
                (scalar, components, locations * constants[args[1]])
            }
            _ => panic!("Unsupported Vulkan interface type {} {:?}", kind, args),
        }
    }
    for (id, pointer, storage) in variables {
        let Some(decoration) = decorations.get(id) else {
            continue;
        };
        let (kind, args) = &types[pointer];
        assert_eq!(*kind, "Pointer");
        let ty = args[1];
        if let Some(location) = decoration.get("Location") {
            let (scalar, components, locations) = shape(ty, &types, &constants);
            let interface = Interface {
                location: location.parse().unwrap(),
                scalar,
                components,
                locations,
                flat: decoration.contains_key("Flat"),
                interpolation: ["NoPerspective", "Centroid", "Sample"]
                    .iter()
                    .enumerate()
                    .fold(0, |flags, (bit, name)| {
                        flags | (u8::from(decoration.contains_key(name)) << bit)
                    }),
                index: decoration.get("Index").unwrap_or(&"0").parse().unwrap(),
            };
            let map = match storage {
                "Input" => &mut result.inputs,
                "Output" => &mut result.outputs,
                _ => panic!("Invalid interface storage {}", storage),
            };
            assert!(map.insert(names[id].to_owned(), interface).is_none());
        }
        if let Some(binding) = decoration.get("Binding") {
            let set = decoration.get("DescriptorSet").copied();
            if set == Some("1")
                || matches!(names.get(id).copied(), Some("tileTextures" | "tileSampler"))
            {
                assert_eq!(storage, "UniformConstant");
                let (kind, args) = &types[ty];
                match (set, *binding, *kind) {
                    (Some("1"), "0", "Array") | (Some("0"), "1", "Array") => {
                        let (image, shape) = &types[args[0]];
                        assert_eq!((*image, types[shape[0]].0), ("Image", "Float"));
                        assert_eq!(&shape[1..], &["2D", "0", "0", "0", "1", "Unknown"]);
                        assert!(result.tile_array_size.replace(constants[args[1]]).is_none());
                    }
                    (Some("1"), "1", "Sampler") | (Some("0"), "2", "Sampler") => result.tile_sampler = true,
                    _ => panic!("Unexpected tile descriptor {binding} {kind}"),
                }
                continue;
            }
            assert_eq!(decoration.get("DescriptorSet"), Some(&"0"));
            let binding = binding.parse::<u32>().unwrap();
            let (kind, args) = &types[ty];
            match *kind {
                "Struct" if storage == "StorageBuffer" => {
                    assert_eq!(args.len(), 1);
                    assert!(decorations[ty].contains_key("Block"));
                    let layout = &members[&(ty, "0")];
                    assert_eq!(layout.get("Offset"), Some(&"0"));
                    assert!(
                        layout.contains_key("NonWritable")
                            || decoration.contains_key("NonWritable")
                    );
                    let (kind, element) = &types[args[0]];
                    assert_eq!((*kind, element.len()), ("RuntimeArray", 1));
                    assert_eq!(decorations[args[0]].get("ArrayStride"), Some(&"16"));
                    let (scalar, components, locations) = shape(element[0], &types, &constants);
                    assert_eq!((components, locations), (4, 1));
                    assert!(matches!(scalar, "Float" | "Sint"));
                    result.storage_buffers.insert(
                        binding,
                        (names[id].strip_prefix("b_").unwrap().to_owned(), scalar),
                    );
                }
                "Struct" => {
                    assert_eq!((binding, storage, args.len()), (0, "Uniform", 1));
                    assert!(decorations[ty].contains_key("Block"));
                    assert_eq!(shape(args[0], &types, &constants), ("Float", 4, 4));
                    let layout = &members[&(ty, "0")];
                    assert_eq!(layout.get("Offset"), Some(&"0"));
                    assert_eq!(layout.get("MatrixStride"), Some(&"16"));
                    assert!(layout.contains_key("ColMajor"));
                    result.projection = true;
                }
                "Image" => {
                    assert_eq!(storage, "UniformConstant");
                    assert_eq!(&args[1..], &["2D", "0", "0", "0", "1", "Unknown"]);
                    let (scalar, _, _) = shape(args[0], &types, &constants);
                    result.textures.insert(
                        binding,
                        (names[id].strip_prefix("t_").unwrap().to_owned(), scalar),
                    );
                }
                "Sampler" => {
                    assert_eq!(storage, "UniformConstant");
                    result.samplers.push(binding);
                }
                _ => panic!("Unsupported Vulkan descriptor {} {:?}", kind, args),
            }
        }
    }
    result
}

#[cfg(test)]
#[path = "glslang_tests.rs"]
mod tests;
