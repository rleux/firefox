// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
#version 450
#extension GL_EXT_nonuniform_qualifier : require
layout(set = 1, binding = 0) uniform texture2D tileTextures[16];
layout(set = 1, binding = 1) uniform sampler tileSampler;
layout(location = 0) in vec2 uv;
layout(location = 1) flat in uint textureIndex;
layout(location = 0) out vec4 color;

void main() {
    color = textureGrad(nonuniformEXT(sampler2D(tileTextures[nonuniformEXT(textureIndex)], tileSampler)), uv, dFdx(uv), dFdy(uv));
}
