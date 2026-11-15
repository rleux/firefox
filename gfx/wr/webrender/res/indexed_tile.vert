// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
#version 450
layout(set = 0, binding = 0, std140) uniform Projection { mat4 uTransform; };
layout(location = 0) in vec2 aPosition;
layout(location = 1) in vec4 aDeviceRect;
layout(location = 2) in vec4 aDeviceClipRect;
layout(location = 3) in vec4 aParams;
layout(location = 4) in vec2 aFlip;
layout(location = 0) out vec2 uv;
layout(location = 1) flat out uint textureIndex;

void main() {
    vec4 rect = mix(aDeviceRect, aDeviceRect.zwxy, aFlip.xyxy);
    vec2 position = mix(rect.xy, rect.zw, aPosition);
    vec2 clipped = clamp(position, aDeviceClipRect.xy, aDeviceClipRect.zw);
    uv = (clipped - rect.xy) / (rect.zw - rect.xy);
    textureIndex = uint(aParams.x);
    gl_Position = uTransform * vec4(clipped, 0.0, 1.0);
}
