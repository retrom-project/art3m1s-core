// Retrom Artemis WebGL2 ARFP v1 Renderer (MPL-2.0).
// Implements Phase 1 (sprites, transitions, screenshots), Phase 2 (composite groups,
// E-mote meshes/materials, stencil groups), and Phase 3 (GLSL ES 1.00/3.00 lyshader).

const NO_TEXTURE = 0xffffffff;
const utf8Decoder = new TextDecoder("utf-8", {fatal: false});

const BLEND_ALPHA = 0;
const BLEND_ADD = 1;
const BLEND_SCREEN = 2;
const BLEND_MULTIPLY = 3;
const BLEND_EMOTE_ADD = 4;
const BLEND_EMOTE_REV_SUB = 5;
const BLEND_EMOTE_MULTIPLY = 6;
const BLEND_EMOTE_SCREEN = 7;
const BLEND_PREMULT_ALPHA = 8;
const BLEND_PREMULT_ADD = 9;

export function decodeArfpPacket(bytes) {
  if (!(bytes instanceof Uint8Array) || bytes.byteLength < 56) {
    throw new Error("ARFP_PACKET_TOO_SHORT");
  }
  const dv = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  if (bytes[0] !== 0x41 || bytes[1] !== 0x52 || bytes[2] !== 0x46 || bytes[3] !== 0x50) {
    throw new Error("ARFP_INVALID_MAGIC");
  }
  const version = dv.getUint16(4, true);
  const headerSize = dv.getUint16(6, true);
  const totalBytes = dv.getUint32(8, true);
  if (version !== 1 || headerSize !== 56 || totalBytes !== bytes.byteLength) {
    throw new Error("ARFP_INVALID_HEADER");
  }
  const textureCount = dv.getUint32(12, true);
  const recordCount = dv.getUint32(16, true);
  const sessionEpoch = dv.getBigUint64(24, true);
  const renderFrameId = dv.getBigUint64(32, true);
  const hostFrameId = dv.getBigUint64(40, true);
  const stageWidth = dv.getUint32(48, true);
  const stageHeight = dv.getUint32(52, true);
  if (stageWidth === 0 || stageHeight === 0) throw new Error("ARFP_INVALID_STAGE_SIZE");

  let pos = 56;
  const textures = new Array(textureCount);
  for (let i = 0; i < textureCount; i++) {
    if (pos + 24 > bytes.byteLength) throw new Error("ARFP_TEXTURE_TABLE_TRUNCATED");
    const revision = dv.getBigUint64(pos, true);
    const width = dv.getUint32(pos + 8, true);
    const height = dv.getUint32(pos + 12, true);
    const rowBytes = dv.getUint32(pos + 16, true);
    const format = dv.getUint16(pos + 20, true);
    if (format !== 1 || width * 4 !== rowBytes) throw new Error("ARFP_TEXTURE_DESC_INVALID");
    textures[i] = {revision, width, height};
    pos += 24;
  }

  let sprites = [];
  const masks = [];
  const oldMasks = [];
  const groups = [];
  const oldGroups = [];
  const shaders = new Map();
  let transitionInfo = null;

  const readTex = (raw) => {
    if (raw === NO_TEXTURE) return null;
    if (raw >= textureCount) throw new Error("ARFP_TEXTURE_INDEX_OOB");
    return raw;
  };

  for (let r = 0; r < recordCount; r++) {
    if (pos + 8 > bytes.byteLength) throw new Error("ARFP_RECORD_TRUNCATED");
    const recLen = dv.getUint32(pos, true);
    if (recLen < 8 || pos + recLen > bytes.byteLength) throw new Error("ARFP_RECORD_LEN_INVALID");
    const recEnd = pos + recLen;
    const opcode = dv.getUint16(pos + 4, true);
    const flags = dv.getUint16(pos + 6, true);
    let p = pos + 8;

    if (opcode === 1 || opcode === 4) {
      if (p + 96 > recEnd) throw new Error("ARFP_SPRITE_TRUNCATED");
      const texture = readTex(dv.getUint32(p, true));
      if (texture === null) throw new Error("ARFP_SPRITE_NO_TEXTURE");
      const mask = readTex(dv.getUint32(p + 4, true));
      const blend = dv.getUint32(p + 8, true);
      const idLen = dv.getUint32(p + 12, true);
      p += 16;
      const transform = [
        dv.getFloat32(p, true), dv.getFloat32(p + 4, true),
        dv.getFloat32(p + 8, true), dv.getFloat32(p + 12, true),
        dv.getFloat32(p + 16, true), dv.getFloat32(p + 20, true),
      ];
      p += 24;
      const quadSize = [dv.getFloat32(p, true), dv.getFloat32(p + 4, true)];
      const uvOffset = [dv.getFloat32(p + 8, true), dv.getFloat32(p + 12, true)];
      const uvScale = [dv.getFloat32(p + 16, true), dv.getFloat32(p + 20, true)];
      p += 24;
      const clipRaw = [
        dv.getFloat32(p, true), dv.getFloat32(p + 4, true),
        dv.getFloat32(p + 8, true), dv.getFloat32(p + 12, true),
      ];
      const clipBounds = (flags & 1) !== 0 ? clipRaw : null;
      p += 16;
      const opacity = dv.getFloat32(p, true);
      const colorMultiply = [
        dv.getFloat32(p + 4, true), dv.getFloat32(p + 8, true), dv.getFloat32(p + 12, true),
      ];
      p += 16;
      if (p + idLen > recEnd) throw new Error("ARFP_SPRITE_ID_TRUNCATED");
      const layerId = utf8Decoder.decode(bytes.subarray(p, p + idLen));
      p += idLen;

      let emoteMaterial = null;
      let mesh = null;
      if (opcode === 4) {
        if (p + 4 > recEnd) throw new Error("ARFP_EXT_SPRITE_TRUNCATED");
        const vertexCount = dv.getUint32(p, true);
        p += 4;
        if ((flags & 8) !== 0) {
          if (p + 112 > recEnd) throw new Error("ARFP_EMOTE_MATERIAL_TRUNCATED");
          const cornerColors = [];
          for (let c = 0; c < 4; c++) {
            cornerColors.push([
              dv.getFloat32(p, true), dv.getFloat32(p + 4, true),
              dv.getFloat32(p + 8, true), dv.getFloat32(p + 12, true),
            ]);
            p += 16;
          }
          const uvRect = [
            dv.getFloat32(p, true), dv.getFloat32(p + 4, true),
            dv.getFloat32(p + 8, true), dv.getFloat32(p + 12, true),
          ];
          p += 16;
          const blendMode = dv.getUint32(p, true);
          p += 4;
          const clipRect = [
            dv.getFloat32(p, true), dv.getFloat32(p + 4, true),
            dv.getFloat32(p + 8, true), dv.getFloat32(p + 12, true),
          ];
          p += 16;
          const wipe = [dv.getFloat32(p, true), dv.getFloat32(p + 4, true), dv.getFloat32(p + 8, true)];
          p += 12;
          emoteMaterial = {cornerColors, uvRect, blendMode, clipRect, wipe};
        }
        if (vertexCount > 0) {
          if (vertexCount % 3 !== 0 || p + vertexCount * 16 !== recEnd) {
            throw new Error("ARFP_MESH_INVALID");
          }
          mesh = new Float32Array(vertexCount * 4);
          for (let v = 0; v < vertexCount * 4; v++) {
            mesh[v] = dv.getFloat32(p, true);
            p += 4;
          }
        }
      }

      const sprite = {
        layerId,
        texture,
        mask,
        blend,
        transform,
        quadSize,
        uvOffset,
        uvScale,
        clipBounds,
        opacity,
        colorMultiply,
        grayscale: (flags & 2) !== 0,
        negative: (flags & 4) !== 0,
        emoteMaterial,
        mesh,
        shader: null,
      };
      if ((flags & 32) !== 0) oldMasks.push(sprite);
      else if ((flags & 16) !== 0) masks.push(sprite);
      else sprites.push(sprite);
    } else if (opcode === 2) {
      if (recLen !== 24) throw new Error("ARFP_TRANSITION_INVALID");
      const oldCount = dv.getUint32(p, true);
      const progress = dv.getFloat32(p + 4, true);
      const rule = readTex(dv.getUint32(p + 8, true));
      const vague = dv.getFloat32(p + 12, true);
      transitionInfo = {oldCount, progress, rule, vague};
    } else if (opcode === 6) {
      if (recLen < 16) throw new Error("ARFP_SHADER_INVALID");
      const revision = dv.getBigUint64(p, true);
      const source = bytes.slice(p + 8, recEnd);
      shaders.set(revision, {revision, language: flags, source});
    } else if (opcode === 3 || opcode === 5 || opcode === 7) {
      const isOld = (flags & 16) !== 0;
      const oldCount = transitionInfo ? transitionInfo.oldCount : 0;
      let shader = null;
      if (opcode === 7) {
        const shaderRev = dv.getBigUint64(p, true);
        p += 8;
        shader = shaders.get(shaderRev) ?? null;
      }
      const start = dv.getUint32(p, true);
      const end = dv.getUint32(p + 4, true);
      p += 8;

      if (opcode === 3) {
        const mask = readTex(dv.getUint32(p, true));
        const blend = dv.getUint32(p + 4, true);
        const opacity = dv.getFloat32(p + 8, true);
        const colorMultiply = [
          dv.getFloat32(p + 12, true), dv.getFloat32(p + 16, true), dv.getFloat32(p + 20, true),
        ];
        const clipRaw = [
          dv.getFloat32(p + 24, true), dv.getFloat32(p + 28, true),
          dv.getFloat32(p + 32, true), dv.getFloat32(p + 36, true),
        ];
        const group = {
          kind: "composite",
          start,
          end,
          mask,
          blend,
          opacity,
          colorMultiply,
          clipBounds: (flags & 1) !== 0 ? clipRaw : null,
          grayscale: (flags & 2) !== 0,
          negative: (flags & 4) !== 0,
          opaque: (flags & 8) !== 0,
          stencil: null,
          shader: null,
        };
        (isOld ? oldGroups : groups).push(group);
      } else if (opcode === 5) {
        const maskStart = dv.getUint32(p, true);
        const maskEnd = dv.getUint32(p + 4, true);
        const clipRaw = [
          dv.getFloat32(p + 8, true), dv.getFloat32(p + 12, true),
          dv.getFloat32(p + 16, true), dv.getFloat32(p + 20, true),
        ];
        const group = {
          kind: "stencil",
          start,
          end,
          mask: null,
          blend: BLEND_PREMULT_ALPHA,
          opacity: 1,
          colorMultiply: [1, 1, 1],
          clipBounds: (flags & 1) !== 0 ? clipRaw : null,
          grayscale: false,
          negative: false,
          opaque: false,
          stencil: [maskStart, maskEnd],
          shader: null,
        };
        (isOld ? oldGroups : groups).push(group);
      } else {
        const mask = readTex(dv.getUint32(p, true));
        const user = readTex(dv.getUint32(p + 4, true));
        const uniformCount = dv.getUint32(p + 8, true);
        const clipRaw = [
          dv.getFloat32(p + 12, true), dv.getFloat32(p + 16, true),
          dv.getFloat32(p + 20, true), dv.getFloat32(p + 24, true),
        ];
        p += 28;
        const uniforms = new Map();
        for (let u = 0; u < uniformCount; u++) {
          const nameLen = dv.getUint16(p, true);
          const valCount = dv.getUint16(p + 2, true);
          p += 4;
          const name = utf8Decoder.decode(bytes.subarray(p, p + nameLen));
          p += nameLen;
          const values = new Float32Array(valCount);
          for (let k = 0; k < valCount; k++) {
            values[k] = dv.getFloat32(p, true);
            p += 4;
          }
          uniforms.set(name, values);
        }
        const effect = shader ? {shader, mask, user, uniforms} : null;
        if ((flags & 2) === 0) {
          const targetIdx = start + (isOld ? 0 : oldCount);
          if (targetIdx < sprites.length && effect) {
            sprites[targetIdx].shader = effect;
          }
        } else if (effect) {
          const group = {
            kind: "shader",
            start,
            end,
            mask: null,
            blend: BLEND_ALPHA,
            opacity: 1,
            colorMultiply: [1, 1, 1],
            clipBounds: (flags & 1) !== 0 ? clipRaw : null,
            grayscale: false,
            negative: false,
            opaque: false,
            stencil: null,
            shader: effect,
          };
          (isOld ? oldGroups : groups).push(group);
        }
      }
    } else {
      throw new Error(`ARFP_UNKNOWN_OPCODE:${opcode}`);
    }
    pos = recEnd;
  }

  let transition = null;
  if (transitionInfo) {
    const source = sprites.slice(0, transitionInfo.oldCount);
    sprites = sprites.slice(transitionInfo.oldCount);
    transition = {
      source,
      sourceGroups: oldGroups,
      sourceMasks: oldMasks,
      progress: transitionInfo.progress,
      rule: transitionInfo.rule,
      vague: transitionInfo.vague,
    };
  }

  return {
    sessionEpoch,
    renderFrameId,
    hostFrameId,
    stageWidth,
    stageHeight,
    textures,
    sprites,
    groups,
    masks,
    transition,
    shaders,
  };
}

const SPRITE_VERTEX_BODY = `
#if __VERSION__ < 130
#define ART_VERTEX_IN attribute
#define ART_VERTEX_OUT varying
#else
#define ART_VERTEX_IN in
#define ART_VERTEX_OUT out
#endif
ART_VERTEX_IN vec2 a_pos;
ART_VERTEX_IN vec2 a_uv;

uniform mat3 u_projection;
uniform mat3 u_transform;
uniform vec2 u_size;
uniform vec2 u_stage_size;
uniform vec2 u_uv_offset;
uniform vec2 u_uv_scale;

ART_VERTEX_OUT vec2 v_uv;
ART_VERTEX_OUT vec2 v_model_position;
ART_VERTEX_OUT mediump vec2 resultCoord;
ART_VERTEX_OUT mediump vec2 resultCoord0;
ART_VERTEX_OUT mediump vec2 resultCoord1;

void main() {
    vec2 local = a_pos * u_size;
    vec3 world = u_transform * vec3(local, 1.0);
    vec3 ndc = u_projection * vec3(world.xy, 1.0);
    gl_Position = vec4(ndc.xy, 0.0, 1.0);
    v_uv = u_uv_offset + a_uv * u_uv_scale;
    resultCoord = v_uv;
    resultCoord0 = world.xy / u_stage_size;
    resultCoord1 = v_uv;
    v_model_position = a_pos;
}
`;

const SPRITE_FRAGMENT_300 = `#version 300 es
precision highp float;
in vec2 v_uv;
in vec2 v_model_position;
out vec4 frag_color;

uniform sampler2D u_sampler;
uniform float u_opacity;
uniform vec3 u_multiply;
uniform int u_grayscale;
uniform int u_negative;
uniform int u_emote_enabled;
uniform vec4 u_emote_uv_rect;
uniform vec4 u_emote_color_tl;
uniform vec4 u_emote_color_tr;
uniform vec4 u_emote_color_bl;
uniform vec4 u_emote_color_br;
uniform int u_emote_blend_mode;
uniform vec4 u_emote_clip_rect;
uniform vec3 u_emote_wipe;

void main() {
    vec4 c = texture(u_sampler, v_uv);
    if (u_emote_enabled != 0) {
        if (v_model_position.x < u_emote_clip_rect.x ||
            v_model_position.y < u_emote_clip_rect.y ||
            v_model_position.x > u_emote_clip_rect.z ||
            v_model_position.y > u_emote_clip_rect.w) {
            discard;
        }
        vec2 uv_span = u_emote_uv_rect.zw - u_emote_uv_rect.xy;
        vec2 local_uv = clamp(
            (v_uv - u_emote_uv_rect.xy) /
                vec2(abs(uv_span.x) > 0.000001 ? uv_span.x : 1.0,
                     abs(uv_span.y) > 0.000001 ? uv_span.y : 1.0),
            vec2(0.0),
            vec2(1.0)
        );
        vec4 top = mix(u_emote_color_tl, u_emote_color_tr, local_uv.x);
        vec4 bottom = mix(u_emote_color_bl, u_emote_color_br, local_uv.x);
        c *= mix(top, bottom, local_uv.y);
        if (u_emote_wipe.z > 0.5) {
            c.a = clamp(c.a * u_emote_wipe.x + u_emote_wipe.y, 0.0, 1.0);
        }
        if ((u_emote_blend_mode & 0xF0) == 0x10) {
            c.rgb = clamp(c.rgb * 2.0, vec3(0.0), vec3(1.0));
        }
        int native_mode = u_emote_blend_mode & 0x0F;
        if (native_mode == 3 || native_mode == 4) {
            c.rgb *= c.a;
        } else if (native_mode == 5) {
            c.rgb = vec3(1.0) - c.rgb;
        }
        if (c.a <= 0.003) {
            discard;
        }
    }
    c.rgb *= u_multiply;
    if (u_grayscale != 0) {
        float g = dot(c.rgb, vec3(0.299, 0.587, 0.114));
        c.rgb = vec3(g);
    }
    if (u_negative != 0) {
        c.rgb = vec3(1.0) - c.rgb;
    }
    c.a *= u_opacity;
    frag_color = c;
}
`;

const RULE_TRANS_FRAGMENT_300 = `#version 300 es
precision highp float;
in vec2 v_uv;
in vec2 v_model_position;
out vec4 frag_color;

uniform sampler2D u_texture_fore;
uniform sampler2D u_texture_mask;
uniform float alpha;
uniform vec3 colorMultiply;
uniform float progress;
uniform float vague;

void main() {
    vec4 c = texture(u_texture_fore, v_uv);
    float rule = texture(u_texture_mask, v_model_position).r;
    float v = max(vague, 1.0 / 255.0);
    float t = progress * (1.0 + v) - v;
    float keep = smoothstep(t, t + v, rule);
    c.rgb *= colorMultiply;
    c.a *= alpha * keep;
    frag_color = c;
}
`;

const ALPHA_MASK_FRAGMENT_300 = `#version 300 es
precision highp float;
in vec2 v_uv;
out vec4 frag_color;

uniform sampler2D u_texture_fore;
uniform sampler2D u_texture_mask;
uniform float alpha;
uniform float invertMask;
uniform vec3 colorMultiply;

void main() {
    vec4 c = texture(u_texture_fore, v_uv);
    float coverage = texture(u_texture_mask, v_uv).a;
    float mask_alpha = alpha * mix(coverage, 1.0 - coverage, invertMask);
    c.rgb *= colorMultiply * mask_alpha;
    c.a *= mask_alpha;
    frag_color = c;
}
`;

const GROUP_COMPOSITE_FRAGMENT_300 = `#version 300 es
precision highp float;
in vec2 v_uv;
in vec2 v_model_position;
out vec4 frag_color;

uniform sampler2D u_texture_fore;
uniform sampler2D u_texture_mask;
uniform float alpha;
uniform vec3 colorMultiply;
uniform float grayscale;
uniform float negative;
uniform float opaque;

void main() {
    vec4 c = texture(u_texture_fore, v_uv);
    float source_alpha = c.a;
    vec3 rgb = source_alpha > 0.0 ? c.rgb / source_alpha : vec3(0.0);
    rgb *= colorMultiply;
    if (grayscale != 0.0) {
        float gray = dot(rgb, vec3(0.299, 0.587, 0.114));
        rgb = vec3(gray);
    }
    if (negative != 0.0) {
        rgb = vec3(1.0) - rgb;
    }
    float mask_alpha = texture(u_texture_mask, v_model_position).a;
    float output_alpha = mix(source_alpha, 1.0, opaque) * alpha * mask_alpha;
    frag_color = vec4(rgb * output_alpha, output_alpha);
}
`;

// Artemis intermediate_render_mask assets may be either RGBA alpha masks (varying alpha)
// or opaque grayscale/RGB masks (A=255 everywhere, coverage encoded in luminance).
export function normalizeGroupMaskRgba(rgba) {
  let hasAlpha = false;
  for (let i = 3; i < rgba.length; i += 4) {
    if (rgba[i] < 255) {
      hasAlpha = true;
      break;
    }
  }
  if (hasAlpha) return rgba;
  const out = new Uint8Array(rgba.length);
  for (let i = 0; i + 3 < rgba.length; i += 4) {
    out[i] = rgba[i];
    out[i + 1] = rgba[i + 1];
    out[i + 2] = rgba[i + 2];
    out[i + 3] = (77 * rgba[i] + 150 * rgba[i + 1] + 29 * rgba[i + 2]) >> 8;
  }
  return out;
}

// Applies a sprite-level `lyc mask=` texture onto straight-alpha RGBA pixels,
// supporting both opaque grayscale masks (luminance) and RGBA alpha masks (alpha).
export function applySpriteAlphaMask(rgba, maskBytes) {
  const normMask = normalizeGroupMaskRgba(maskBytes);
  const merged = new Uint8Array(rgba);
  const len = Math.min(merged.length, normMask.length);
  for (let i = 0; i + 3 < len; i += 4) {
    merged[i + 3] = (merged[i + 3] * normMask[i + 3] / 255) | 0;
  }
  return merged;
}

// Localizes a masked composite group's quad to its mask clipBounds so v_model_position
// samples u_texture_mask over [0,1]^2 of the mask rect while v_uv samples gTarget at
// matching stage coordinates.
export function computeCompositeGroupQuad(group, stageW, stageH) {
  const b = group.kind === "composite" && group.mask !== null ? group.clipBounds : null;
  if (b && b[2] > 0 && b[3] > 0 && stageW > 0 && stageH > 0) {
    return {
      transform: [1, 0, 0, 1, b[0], b[1]],
      quadSize: [b[2], b[3]],
      uvOffset: [b[0] / stageW, b[1] / stageH],
      uvScale: [b[2] / stageW, b[3] / stageH],
    };
  }
  return {
    transform: [1, 0, 0, 1, 0, 0],
    quadSize: [stageW, stageH],
    uvOffset: [0, 0],
    uvScale: [1, 1],
  };
}

const FLIP_VERTEX_300 = `#version 300 es
precision highp float;
in vec2 a_pos;
in vec2 a_uv;
out vec2 v_uv;
void main() {
    v_uv = vec2(a_uv.x, 1.0 - a_uv.y);
    gl_Position = vec4(a_pos * 2.0 - 1.0, 0.0, 1.0);
}
`;

const FLIP_FRAGMENT_300 = `#version 300 es
precision highp float;
in vec2 v_uv;
out vec4 frag_color;
uniform sampler2D u_sampler;
void main() {
    frag_color = texture(u_sampler, v_uv);
}
`;

function skipGlslComments(source) {
  let s = source;
  for (;;) {
    s = s.trimStart();
    if (s.startsWith("//")) {
      const nl = s.indexOf("\n");
      s = nl < 0 ? "" : s.slice(nl + 1);
    } else if (s.startsWith("/*")) {
      const end = s.indexOf("*/", 2);
      if (end < 0) return s;
      s = s.slice(end + 2);
    } else {
      return s;
    }
  }
}

function detectGlslVersion(source) {
  const start = skipGlslComments(source);
  if (!start.startsWith("#")) return null;
  const line = start.slice(1).trimStart().split("\n", 1)[0];
  if (!line.startsWith("version")) return null;
  const rest = line.slice(7);
  if (!rest || !/\s/.test(rest[0])) return null;
  return rest.split("//", 1)[0].split("/*", 1)[0].trim();
}

function compileProgram(gl, vertSrc, fragSrc) {
  const vs = gl.createShader(gl.VERTEX_SHADER);
  gl.shaderSource(vs, vertSrc);
  gl.compileShader(vs);
  if (!gl.getShaderParameter(vs, gl.COMPILE_STATUS)) {
    const log = gl.getShaderInfoLog(vs) || "vertex compile failed";
    gl.deleteShader(vs);
    throw new Error(log);
  }
  const fs = gl.createShader(gl.FRAGMENT_SHADER);
  gl.shaderSource(fs, fragSrc);
  gl.compileShader(fs);
  if (!gl.getShaderParameter(fs, gl.COMPILE_STATUS)) {
    const log = gl.getShaderInfoLog(fs) || "fragment compile failed";
    gl.deleteShader(vs);
    gl.deleteShader(fs);
    throw new Error(log);
  }
  const prog = gl.createProgram();
  gl.attachShader(prog, vs);
  gl.attachShader(prog, fs);
  gl.bindAttribLocation(prog, 0, "a_pos");
  gl.bindAttribLocation(prog, 1, "a_uv");
  gl.linkProgram(prog);
  gl.detachShader(prog, vs);
  gl.detachShader(prog, fs);
  gl.deleteShader(vs);
  gl.deleteShader(fs);
  if (!gl.getProgramParameter(prog, gl.LINK_STATUS)) {
    const log = gl.getProgramInfoLog(prog) || "program link failed";
    gl.deleteProgram(prog);
    throw new Error(log);
  }
  return prog;
}

function reflectProgram(gl, program) {
  const loc = (name) => gl.getUniformLocation(program, name);
  const samplers = [];
  const constants = new Map();
  let samplesBackdrop = false;

  const samplerUnit = {
    u_texture_fore: 0, textureFore: 0, samplerFore: 0,
    u_texture_mask: 1, textureMask: 1, samplerMask: 1,
    u_texture_back: 2, textureBack: 2, samplerBack: 2,
    u_texture_user: 3, textureUser: 3, samplerUser: 3,
  };

  const activeCount = gl.getProgramParameter(program, gl.ACTIVE_UNIFORMS);
  for (let i = 0; i < activeCount; i++) {
    const info = gl.getActiveUniform(program, i);
    if (!info) continue;
    const baseName = info.name.endsWith("[0]") ? info.name.slice(0, -3) : info.name;
    const uLoc = gl.getUniformLocation(program, info.name);
    if (!uLoc) continue;
    if (info.type === gl.SAMPLER_2D && Object.hasOwn(samplerUnit, baseName)) {
      const unit = samplerUnit[baseName];
      samplers.push({loc: uLoc, unit});
      if (unit === 2) samplesBackdrop = true;
    } else if (
      info.type === gl.FLOAT ||
      info.type === gl.FLOAT_VEC2 ||
      info.type === gl.FLOAT_VEC3 ||
      info.type === gl.FLOAT_VEC4
    ) {
      constants.set(baseName, {loc: uLoc, type: info.type, size: info.size});
    }
  }

  return {
    program,
    projection: loc("u_projection"),
    transform: loc("u_transform"),
    size: loc("u_size"),
    stageSize: loc("u_stage_size"),
    uvOffset: loc("u_uv_offset"),
    uvScale: loc("u_uv_scale"),
    sampler: loc("u_sampler"),
    opacity: loc("u_opacity"),
    multiply: loc("u_multiply"),
    grayscale: loc("u_grayscale"),
    negative: loc("u_negative"),
    emoteEnabled: loc("u_emote_enabled"),
    emoteUvRect: loc("u_emote_uv_rect"),
    emoteColorTl: loc("u_emote_color_tl"),
    emoteColorTr: loc("u_emote_color_tr"),
    emoteColorBl: loc("u_emote_color_bl"),
    emoteColorBr: loc("u_emote_color_br"),
    emoteBlendMode: loc("u_emote_blend_mode"),
    emoteClipRect: loc("u_emote_clip_rect"),
    emoteWipe: loc("u_emote_wipe"),
    alpha: loc("alpha"),
    colorMultiply: loc("colorMultiply"),
    invertMask: loc("invertMask"),
    samplers,
    constants,
    samplesBackdrop,
  };
}

function buildGlslEffectProgram(gl, sourceBytes) {
  let fragment = utf8Decoder.decode(sourceBytes);
  if (fragment.startsWith("\ufeff")) fragment = fragment.slice(1);
  if (fragment.includes("\r")) fragment = fragment.replace(/\r\n/g, "\n").replace(/\r/g, "\n");
  const version = detectGlslVersion(fragment);
  let vertHeader;
  if (version === null) {
    vertHeader = "#version 100\nprecision highp float;\n";
    const trimmed = skipGlslComments(fragment);
    if (!trimmed.startsWith("#")) {
      fragment = `precision mediump float;\n#line 1\n${fragment}`;
    }
  } else {
    const parts = version.split(/\s+/);
    if (parts.length === 1 && parts[0] === "100") {
      vertHeader = "#version 100\nprecision highp float;\n";
    } else if (parts.length === 2 && parts[0] === "300" && parts[1] === "es") {
      vertHeader = "#version 300 es\nprecision highp float;\n";
    } else {
      throw new Error(`Unsupported GLSL #version ${version}`);
    }
  }
  return compileProgram(gl, `${vertHeader}${SPRITE_VERTEX_BODY}`, fragment);
}

function createSolidTexture(gl, rgba) {
  const tex = gl.createTexture();
  gl.bindTexture(gl.TEXTURE_2D, tex);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
  gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, 1, 1, 0, gl.RGBA, gl.UNSIGNED_BYTE, new Uint8Array(rgba));
  return tex;
}

function createFboTarget(gl, width, height) {
  const tex = gl.createTexture();
  gl.bindTexture(gl.TEXTURE_2D, tex);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
  gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, width, height, 0, gl.RGBA, gl.UNSIGNED_BYTE, null);
  const fbo = gl.createFramebuffer();
  gl.bindFramebuffer(gl.FRAMEBUFFER, fbo);
  gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.TEXTURE_2D, tex, 0);
  gl.bindFramebuffer(gl.FRAMEBUFFER, null);
  return {fbo, tex, width, height};
}

function destroyFboTarget(gl, target) {
  if (!target) return;
  gl.deleteFramebuffer(target.fbo);
  gl.deleteTexture(target.tex);
}

function setUniformConstant(gl, uniform, values) {
  const {loc, type, size} = uniform;
  const width = type === gl.FLOAT ? 1 : type === gl.FLOAT_VEC2 ? 2 : type === gl.FLOAT_VEC3 ? 3 : 4;
  if (values.length < width || values.length % width !== 0) return;
  const count = Math.min(size, values.length / width);
  const slice = values.length === count * width ? values : values.subarray(0, count * width);
  if (width === 1) gl.uniform1fv(loc, slice);
  else if (width === 2) gl.uniform2fv(loc, slice);
  else if (width === 3) gl.uniform3fv(loc, slice);
  else gl.uniform4fv(loc, slice);
}

function nextShaderGroup(groups, start, end, groupLimit) {
  let bestIdx = -1;
  let best = null;
  const limit = Math.min(groupLimit, groups.length);
  for (let i = 0; i < limit; i++) {
    const g = groups[i];
    if (g.start === start && g.end > start && g.end <= end) {
      if (!best || g.end > best.end || (g.end === best.end && i > bestIdx)) {
        best = g;
        bestIdx = i;
      }
    }
  }
  return best ? {index: bestIdx, group: best} : null;
}

export function createArfpRenderer(canvas) {
  const gl = canvas.getContext("webgl2", {
    alpha: false,
    premultipliedAlpha: false,
    preserveDrawingBuffer: true,
    antialias: false,
    depth: false,
    stencil: false,
  });
  if (!gl) throw new Error("ARTEMIS_WEBGL2_UNAVAILABLE");

  const vert300 = `#version 300 es\nprecision highp float;\n${SPRITE_VERTEX_BODY}`;
  const spriteProg = reflectProgram(gl, compileProgram(gl, vert300, SPRITE_FRAGMENT_300));
  const ruleTransProg = reflectProgram(gl, compileProgram(gl, vert300, RULE_TRANS_FRAGMENT_300));
  const alphaMaskProg = reflectProgram(gl, compileProgram(gl, vert300, ALPHA_MASK_FRAGMENT_300));
  const groupCompositeProg = reflectProgram(gl, compileProgram(gl, vert300, GROUP_COMPOSITE_FRAGMENT_300));
  const flipProg = reflectProgram(gl, compileProgram(gl, FLIP_VERTEX_300, FLIP_FRAGMENT_300));

  const whiteTex = createSolidTexture(gl, [255, 255, 255, 255]);
  const transparentTex = createSolidTexture(gl, [0, 0, 0, 0]);

  const quadVerts = new Float32Array([
    0, 0, 0, 0,
    1, 0, 1, 0,
    1, 1, 1, 1,
    0, 0, 0, 0,
    1, 1, 1, 1,
    0, 1, 0, 1,
  ]);
  const quadVao = gl.createVertexArray();
  const quadVbo = gl.createBuffer();
  gl.bindVertexArray(quadVao);
  gl.bindBuffer(gl.ARRAY_BUFFER, quadVbo);
  gl.bufferData(gl.ARRAY_BUFFER, quadVerts, gl.STATIC_DRAW);
  gl.enableVertexAttribArray(0);
  gl.vertexAttribPointer(0, 2, gl.FLOAT, false, 16, 0);
  gl.enableVertexAttribArray(1);
  gl.vertexAttribPointer(1, 2, gl.FLOAT, false, 16, 8);
  gl.bindVertexArray(null);

  const meshVao = gl.createVertexArray();
  const meshVbo = gl.createBuffer();
  gl.bindVertexArray(meshVao);
  gl.bindBuffer(gl.ARRAY_BUFFER, meshVbo);
  gl.bufferData(gl.ARRAY_BUFFER, 0, gl.DYNAMIC_DRAW);
  gl.enableVertexAttribArray(0);
  gl.vertexAttribPointer(0, 2, gl.FLOAT, false, 16, 0);
  gl.enableVertexAttribArray(1);
  gl.vertexAttribPointer(1, 2, gl.FLOAT, false, 16, 8);
  gl.bindVertexArray(null);

  const textureCache = new Map(); // key -> WebGLTexture
  const shaderCache = new Map(); // `${epoch}:${rev}` -> reflectedProgram | null
  let transitionTarget = null;
  let captureTarget = null;
  let backdropTarget = null;
  let backdropFlipTarget = null;
  const groupTargets = [];
  const maskTargets = [];

  let stageW = canvas.width || 1280;
  let stageH = canvas.height || 720;

  const ensureFbo = (cur, w, h) => {
    if (cur && cur.width === w && cur.height === h) return cur;
    destroyFboTarget(gl, cur);
    return createFboTarget(gl, w, h);
  };

  const ensureIndexedFbo = (list, depth, w, h) => {
    while (list.length <= depth) list.push(createFboTarget(gl, w, h));
    if (list[depth].width !== w || list[depth].height !== h) {
      destroyFboTarget(gl, list[depth]);
      list[depth] = createFboTarget(gl, w, h);
    }
    return list[depth];
  };

  const projectionMat = (topLeft) => topLeft
    ? new Float32Array([2 / stageW, 0, 0, 0, -2 / stageH, 0, -1, 1, 1])
    : new Float32Array([2 / stageW, 0, 0, 0, 2 / stageH, 0, -1, -1, 1]);

  const setBlend = (mode) => {
    gl.enable(gl.BLEND);
    gl.blendEquationSeparate(gl.FUNC_ADD, gl.FUNC_ADD);
    switch (mode) {
      case BLEND_PREMULT_ALPHA:
        gl.blendFuncSeparate(gl.ONE, gl.ONE_MINUS_SRC_ALPHA, gl.ONE, gl.ONE_MINUS_SRC_ALPHA);
        break;
      case BLEND_PREMULT_ADD:
        gl.blendFunc(gl.ONE, gl.ONE);
        break;
      case BLEND_ADD:
        gl.blendFunc(gl.SRC_ALPHA, gl.ONE);
        break;
      case BLEND_SCREEN:
        gl.blendFunc(gl.ONE, gl.ONE_MINUS_SRC_COLOR);
        break;
      case BLEND_MULTIPLY:
        gl.blendFunc(gl.DST_COLOR, gl.ONE_MINUS_SRC_ALPHA);
        break;
      case BLEND_EMOTE_ADD:
        gl.blendFuncSeparate(gl.SRC_ALPHA, gl.ONE, gl.ZERO, gl.ONE);
        break;
      case BLEND_EMOTE_REV_SUB:
        gl.blendEquationSeparate(gl.FUNC_REVERSE_SUBTRACT, gl.FUNC_ADD);
        gl.blendFuncSeparate(gl.SRC_ALPHA, gl.ONE, gl.ZERO, gl.ONE);
        break;
      case BLEND_EMOTE_MULTIPLY:
        gl.blendFuncSeparate(gl.DST_COLOR, gl.ONE_MINUS_SRC_ALPHA, gl.ZERO, gl.ONE);
        break;
      case BLEND_EMOTE_SCREEN:
        gl.blendFuncSeparate(gl.ONE_MINUS_DST_COLOR, gl.ONE, gl.ZERO, gl.ONE);
        break;
      case BLEND_ALPHA:
      default:
        gl.blendFuncSeparate(gl.SRC_ALPHA, gl.ONE_MINUS_SRC_ALPHA, gl.ONE, gl.ONE_MINUS_SRC_ALPHA);
        break;
    }
  };

  const applyScissor = (clipBounds, topLeft, vpW, vpH) => {
    if (!clipBounds) {
      gl.disable(gl.SCISSOR_TEST);
      return true;
    }
    const sx = vpW / stageW;
    const sy = vpH / stageH;
    const left = Math.max(0, Math.floor(clipBounds[0] * sx));
    const right = Math.min(vpW, Math.ceil((clipBounds[0] + clipBounds[2]) * sx));
    const top = Math.max(0, Math.floor(clipBounds[1] * sy));
    const bottom = Math.min(vpH, Math.ceil((clipBounds[1] + clipBounds[3]) * sy));
    const w = right - left;
    const h = bottom - top;
    if (w <= 0 || h <= 0) return false;
    const y = topLeft ? vpH - bottom : top;
    gl.enable(gl.SCISSOR_TEST);
    gl.scissor(left, y, w, h);
    return true;
  };

  const copyBackdrop = (currentFbo, topLeft, vpW, vpH) => {
    backdropTarget = ensureFbo(backdropTarget, vpW, vpH);
    gl.bindFramebuffer(gl.READ_FRAMEBUFFER, currentFbo);
    gl.bindFramebuffer(gl.DRAW_FRAMEBUFFER, backdropTarget.fbo);
    gl.disable(gl.SCISSOR_TEST);
    gl.blitFramebuffer(0, 0, vpW, vpH, 0, 0, vpW, vpH, gl.COLOR_BUFFER_BIT, gl.NEAREST);
    if (!topLeft) {
      gl.bindFramebuffer(gl.FRAMEBUFFER, currentFbo);
      return backdropTarget.tex;
    }
    // Screen target is Y-flipped relative to top-left UV sampling; flip once into backdropFlipTarget.
    backdropFlipTarget = ensureFbo(backdropFlipTarget, vpW, vpH);
    gl.bindFramebuffer(gl.FRAMEBUFFER, backdropFlipTarget.fbo);
    gl.viewport(0, 0, vpW, vpH);
    gl.disable(gl.BLEND);
    gl.useProgram(flipProg.program);
    gl.activeTexture(gl.TEXTURE0);
    gl.bindTexture(gl.TEXTURE_2D, backdropTarget.tex);
    gl.uniform1i(flipProg.sampler, 0);
    gl.bindVertexArray(quadVao);
    gl.drawArrays(gl.TRIANGLES, 0, 6);
    gl.bindVertexArray(null);
    gl.bindFramebuffer(gl.FRAMEBUFFER, currentFbo);
    return backdropFlipTarget.tex;
  };

  const getOrUploadTexture = (packet, texIndex, maskIndex, liveKeys, getTextureRgba) => {
    const desc = packet.textures[texIndex];
    const maskDesc = maskIndex !== null ? packet.textures[maskIndex] : null;
    const validMask = maskDesc && maskDesc.width === desc.width && maskDesc.height === desc.height;
    const key = `${packet.sessionEpoch}:${desc.revision}:${validMask ? maskDesc.revision : 0n}`;
    liveKeys.add(key);
    const cached = textureCache.get(key);
    if (cached) return cached;

    let rgba = getTextureRgba(texIndex);
    if (!rgba || rgba.byteLength !== desc.width * desc.height * 4) return transparentTex;
    if (validMask) {
      const maskBytes = getTextureRgba(maskIndex);
      if (maskBytes && maskBytes.byteLength === rgba.byteLength) {
        rgba = applySpriteAlphaMask(rgba, maskBytes);
      }
    }
    const tex = gl.createTexture();
    gl.bindTexture(gl.TEXTURE_2D, tex);
    gl.pixelStorei(gl.UNPACK_ALIGNMENT, 1);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
    gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, desc.width, desc.height, 0, gl.RGBA, gl.UNSIGNED_BYTE, rgba);
    textureCache.set(key, tex);
    return tex;
  };

  const getOrUploadGroupMaskTexture = (packet, maskIndex, liveKeys, getTextureRgba) => {
    const desc = packet.textures[maskIndex];
    const key = `gmask:${packet.sessionEpoch}:${desc.revision}`;
    liveKeys.add(key);
    const cached = textureCache.get(key);
    if (cached) return cached;

    const raw = getTextureRgba(maskIndex);
    if (!raw || raw.byteLength !== desc.width * desc.height * 4) return transparentTex;
    const rgba = normalizeGroupMaskRgba(raw);
    const tex = gl.createTexture();
    gl.bindTexture(gl.TEXTURE_2D, tex);
    gl.pixelStorei(gl.UNPACK_ALIGNMENT, 1);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
    gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, desc.width, desc.height, 0, gl.RGBA, gl.UNSIGNED_BYTE, rgba);
    textureCache.set(key, tex);
    return tex;
  };

  const getOrCompileGlsl = (epoch, shader, liveShaders) => {
    if (!shader || shader.language !== 1) return null;
    const key = `${epoch}:${shader.revision}`;
    liveShaders.add(key);
    if (shaderCache.has(key)) return shaderCache.get(key);
    try {
      const prog = reflectProgram(gl, buildGlslEffectProgram(gl, shader.source));
      shaderCache.set(key, prog);
      return prog;
    } catch {
      // Per SHADER_ABI.md, fall back cleanly to unshaded draw without spamming errors.
      shaderCache.set(key, null);
      return null;
    }
  };

  const drawOne = (cmd, targetFbo, topLeft, vpW, vpH) => {
    const custom = cmd.customProgram;
    const prog = custom ?? spriteProg;
    const backdropTex = custom?.samplesBackdrop
      ? copyBackdrop(targetFbo, topLeft, vpW, vpH)
      : transparentTex;

    if (!applyScissor(cmd.clipBounds, topLeft, vpW, vpH)) return;
    setBlend(cmd.blend);
    gl.useProgram(prog.program);
    if (prog.projection) gl.uniformMatrix3fv(prog.projection, false, projectionMat(topLeft));
    const t = cmd.transform;
    if (prog.transform) {
      gl.uniformMatrix3fv(prog.transform, false, new Float32Array([
        t[0], t[1], 0,
        t[2], t[3], 0,
        t[4], t[5], 1,
      ]));
    }
    const hasMesh = cmd.mesh && cmd.mesh.length >= 12;
    if (prog.size) gl.uniform2f(prog.size, hasMesh ? 1 : cmd.quadSize[0], hasMesh ? 1 : cmd.quadSize[1]);
    if (prog.stageSize) gl.uniform2f(prog.stageSize, stageW, stageH);
    if (prog.uvOffset) gl.uniform2f(prog.uvOffset, cmd.uvOffset[0], cmd.uvOffset[1]);
    if (prog.uvScale) gl.uniform2f(prog.uvScale, cmd.uvScale[0], cmd.uvScale[1]);

    gl.activeTexture(gl.TEXTURE0);
    gl.bindTexture(gl.TEXTURE_2D, cmd.texture);

    if (custom) {
      gl.activeTexture(gl.TEXTURE1);
      gl.bindTexture(gl.TEXTURE_2D, cmd.maskTexture ?? whiteTex);
      gl.activeTexture(gl.TEXTURE2);
      gl.bindTexture(gl.TEXTURE_2D, backdropTex);
      gl.activeTexture(gl.TEXTURE3);
      gl.bindTexture(gl.TEXTURE_2D, cmd.userTexture ?? transparentTex);
      for (const s of prog.samplers) gl.uniform1i(s.loc, s.unit);
      if (prog.alpha) gl.uniform1f(prog.alpha, cmd.opacity);
      if (prog.invertMask) gl.uniform1f(prog.invertMask, 0);
      if (prog.colorMultiply) {
        gl.uniform3f(prog.colorMultiply, cmd.colorMultiply[0], cmd.colorMultiply[1], cmd.colorMultiply[2]);
      }
      if (cmd.uniforms) {
        for (const [name, vals] of cmd.uniforms) {
          const u = prog.constants.get(name);
          if (u) setUniformConstant(gl, u, vals);
        }
      }
    } else {
      if (prog.sampler) gl.uniform1i(prog.sampler, 0);
      if (prog.opacity) gl.uniform1f(prog.opacity, cmd.opacity);
      if (prog.multiply) gl.uniform3f(prog.multiply, cmd.colorMultiply[0], cmd.colorMultiply[1], cmd.colorMultiply[2]);
      if (prog.grayscale) gl.uniform1i(prog.grayscale, cmd.grayscale ? 1 : 0);
      if (prog.negative) gl.uniform1i(prog.negative, cmd.negative ? 1 : 0);
      const em = cmd.emoteMaterial;
      if (prog.emoteEnabled) gl.uniform1i(prog.emoteEnabled, em ? 1 : 0);
      if (em) {
        if (prog.emoteUvRect) gl.uniform4f(prog.emoteUvRect, em.uvRect[0], em.uvRect[1], em.uvRect[2], em.uvRect[3]);
        if (prog.emoteColorTl) gl.uniform4fv(prog.emoteColorTl, em.cornerColors[0]);
        if (prog.emoteColorTr) gl.uniform4fv(prog.emoteColorTr, em.cornerColors[1]);
        if (prog.emoteColorBl) gl.uniform4fv(prog.emoteColorBl, em.cornerColors[2]);
        if (prog.emoteColorBr) gl.uniform4fv(prog.emoteColorBr, em.cornerColors[3]);
        if (prog.emoteBlendMode) gl.uniform1i(prog.emoteBlendMode, em.blendMode | 0);
        if (prog.emoteClipRect) gl.uniform4fv(prog.emoteClipRect, em.clipRect);
        if (prog.emoteWipe) gl.uniform3fv(prog.emoteWipe, em.wipe);
      }
    }

    if (hasMesh) {
      gl.bindVertexArray(meshVao);
      gl.bindBuffer(gl.ARRAY_BUFFER, meshVbo);
      gl.bufferData(gl.ARRAY_BUFFER, cmd.mesh, gl.DYNAMIC_DRAW);
      gl.drawArrays(gl.TRIANGLES, 0, cmd.mesh.length / 4);
      gl.bindVertexArray(null);
    } else {
      gl.bindVertexArray(quadVao);
      gl.drawArrays(gl.TRIANGLES, 0, 6);
      gl.bindVertexArray(null);
    }
  };

  const renderRange = (packet, sprites, groups, masks, start, end, groupLimit, depth, targetFbo, topLeft, vpW, vpH, liveKeys, liveShaders, getTextureRgba) => {
    const buildSpriteCmd = (sp) => {
      const tex = getOrUploadTexture(packet, sp.texture, sp.mask, liveKeys, getTextureRgba);
      let customProgram = null;
      let maskTexture = null;
      let userTexture = null;
      let uniforms = null;
      if (sp.shader) {
        const compiled = getOrCompileGlsl(packet.sessionEpoch, sp.shader.shader, liveShaders);
        if (compiled) {
          customProgram = compiled;
          maskTexture = sp.shader.mask !== null ? getOrUploadTexture(packet, sp.shader.mask, null, liveKeys, getTextureRgba) : null;
          userTexture = sp.shader.user !== null ? getOrUploadTexture(packet, sp.shader.user, null, liveKeys, getTextureRgba) : null;
          uniforms = sp.shader.uniforms;
        }
      }
      return {
        texture: tex,
        transform: sp.transform,
        quadSize: sp.quadSize,
        uvOffset: sp.uvOffset,
        uvScale: sp.uvScale,
        clipBounds: sp.clipBounds,
        opacity: sp.opacity,
        colorMultiply: sp.colorMultiply,
        grayscale: sp.grayscale,
        negative: sp.negative,
        blend: sp.blend,
        mesh: sp.mesh,
        emoteMaterial: sp.emoteMaterial,
        customProgram,
        maskTexture,
        userTexture,
        uniforms,
      };
    };

    let idx = start;
    while (idx < end) {
      const found = nextShaderGroup(groups, idx, end, groupLimit);
      if (!found) {
        drawOne(buildSpriteCmd(sprites[idx]), targetFbo, topLeft, vpW, vpH);
        idx++;
        continue;
      }
      const {index: groupIndex, group} = found;
      let customProgram = null;
      let maskTexture = null;
      let userTexture = null;
      let uniforms = null;
      let groupBlend = BLEND_PREMULT_ALPHA;

      if (group.kind === "shader") {
        customProgram = getOrCompileGlsl(packet.sessionEpoch, group.shader.shader, liveShaders);
        if (!customProgram) {
          // Shader failed to compile: draw group contents directly unshaded.
          renderRange(packet, sprites, groups, masks, group.start, group.end, groupIndex, depth, targetFbo, topLeft, vpW, vpH, liveKeys, liveShaders, getTextureRgba);
          idx = group.end;
          continue;
        }
        // Artemis custom GLSL fragment shaders output straight-alpha gl_FragColor
        // (e.g. cadd/nega/rgb/sepia2 modify RGB even on transparent pixels and multiply
        // alpha separately), so blend with SRC_ALPHA rather than premultiplied ONE.
        groupBlend = BLEND_ALPHA;
        maskTexture = group.shader.mask !== null ? getOrUploadTexture(packet, group.shader.mask, null, liveKeys, getTextureRgba) : null;
        userTexture = group.shader.user !== null ? getOrUploadTexture(packet, group.shader.user, null, liveKeys, getTextureRgba) : null;
        uniforms = group.shader.uniforms;
      } else if (group.kind === "stencil") {
        customProgram = alphaMaskProg;
        uniforms = new Map([["invertMask", new Float32Array([0])]]);
      } else {
        customProgram = groupCompositeProg;
        maskTexture = group.mask !== null ? getOrUploadGroupMaskTexture(packet, group.mask, liveKeys, getTextureRgba) : null;
        uniforms = new Map([
          ["alpha", new Float32Array([group.opacity])],
          ["colorMultiply", new Float32Array(group.colorMultiply)],
          ["grayscale", new Float32Array([group.grayscale ? 1 : 0])],
          ["negative", new Float32Array([group.negative ? 1 : 0])],
          ["opaque", new Float32Array([group.opaque ? 1 : 0])],
        ]);
        groupBlend = group.blend === BLEND_ADD ? BLEND_PREMULT_ADD
          : group.blend === BLEND_SCREEN ? BLEND_SCREEN
          : group.blend === BLEND_MULTIPLY ? BLEND_MULTIPLY
          : BLEND_PREMULT_ALPHA;
      }

      const gTarget = ensureIndexedFbo(groupTargets, depth, stageW, stageH);
      gl.bindFramebuffer(gl.FRAMEBUFFER, gTarget.fbo);
      gl.viewport(0, 0, stageW, stageH);
      gl.disable(gl.SCISSOR_TEST);
      gl.clearColor(0, 0, 0, 0);
      gl.clear(gl.COLOR_BUFFER_BIT);
      renderRange(packet, sprites, groups, masks, group.start, group.end, groupIndex, depth + 1, gTarget.fbo, false, stageW, stageH, liveKeys, liveShaders, getTextureRgba);

      if (group.kind === "stencil" && group.stencil) {
        const mTarget = ensureIndexedFbo(maskTargets, depth, stageW, stageH);
        gl.bindFramebuffer(gl.FRAMEBUFFER, mTarget.fbo);
        gl.viewport(0, 0, stageW, stageH);
        gl.disable(gl.SCISSOR_TEST);
        gl.clearColor(0, 0, 0, 0);
        gl.clear(gl.COLOR_BUFFER_BIT);
        for (let m = group.stencil[0]; m < group.stencil[1]; m++) {
          if (m < masks.length) {
            drawOne(buildSpriteCmd(masks[m]), mTarget.fbo, false, stageW, stageH);
          }
        }
        maskTexture = mTarget.tex;
      }

      gl.bindFramebuffer(gl.FRAMEBUFFER, targetFbo);
      gl.viewport(0, 0, vpW, vpH);
      const quad = computeCompositeGroupQuad(group, stageW, stageH);
      drawOne({
        texture: gTarget.tex,
        transform: quad.transform,
        quadSize: quad.quadSize,
        uvOffset: quad.uvOffset,
        uvScale: quad.uvScale,
        clipBounds: group.clipBounds,
        opacity: 1,
        colorMultiply: [1, 1, 1],
        grayscale: false,
        negative: false,
        blend: groupBlend,
        mesh: null,
        emoteMaterial: null,
        customProgram,
        maskTexture,
        userTexture,
        uniforms,
      }, targetFbo, topLeft, vpW, vpH);
      idx = group.end;
    }
  };

  const renderSceneToTarget = (packet, targetFbo, topLeft, vpW, vpH, liveKeys, liveShaders, getTextureRgba) => {
    const tr = packet.transition;
    if (tr) {
      transitionTarget = ensureFbo(transitionTarget, stageW, stageH);
      gl.bindFramebuffer(gl.FRAMEBUFFER, transitionTarget.fbo);
      gl.viewport(0, 0, stageW, stageH);
      gl.disable(gl.SCISSOR_TEST);
      gl.clearColor(0, 0, 0, 1);
      gl.clear(gl.COLOR_BUFFER_BIT);
      renderRange(packet, tr.source, tr.sourceGroups, tr.sourceMasks, 0, tr.source.length, tr.sourceGroups.length, 0, transitionTarget.fbo, false, stageW, stageH, liveKeys, liveShaders, getTextureRgba);
    }

    gl.bindFramebuffer(gl.FRAMEBUFFER, targetFbo);
    gl.viewport(0, 0, vpW, vpH);
    gl.disable(gl.SCISSOR_TEST);
    gl.clearColor(0, 0, 0, 1);
    gl.clear(gl.COLOR_BUFFER_BIT);
    renderRange(packet, packet.sprites, packet.groups, packet.masks, 0, packet.sprites.length, packet.groups.length, 0, targetFbo, topLeft, vpW, vpH, liveKeys, liveShaders, getTextureRgba);

    if (tr) {
      const ruleTex = tr.rule !== null ? getOrUploadTexture(packet, tr.rule, null, liveKeys, getTextureRgba) : null;
      drawOne({
        texture: transitionTarget.tex,
        transform: [1, 0, 0, 1, 0, 0],
        quadSize: [stageW, stageH],
        uvOffset: [0, 0],
        uvScale: [1, 1],
        clipBounds: null,
        opacity: ruleTex ? 1 : 1 - tr.progress,
        colorMultiply: [1, 1, 1],
        grayscale: false,
        negative: false,
        blend: BLEND_ALPHA,
        mesh: null,
        emoteMaterial: null,
        customProgram: ruleTex ? ruleTransProg : null,
        maskTexture: ruleTex,
        userTexture: null,
        uniforms: ruleTex ? new Map([
          ["progress", new Float32Array([tr.progress])],
          ["vague", new Float32Array([tr.vague])],
        ]) : null,
      }, targetFbo, topLeft, vpW, vpH);
    }
    gl.disable(gl.SCISSOR_TEST);
  };

  const pruneCaches = (liveKeys, liveShaders) => {
    for (const [key, tex] of textureCache) {
      if (!liveKeys.has(key)) {
        gl.deleteTexture(tex);
        textureCache.delete(key);
      }
    }
    for (const [key, prog] of shaderCache) {
      if (!liveShaders.has(key)) {
        if (prog) gl.deleteProgram(prog.program);
        shaderCache.delete(key);
      }
    }
  };

  const renderPacket = (packet, getTextureRgba) => {
    stageW = packet.stageWidth;
    stageH = packet.stageHeight;
    if (canvas.width !== stageW || canvas.height !== stageH) {
      canvas.width = stageW;
      canvas.height = stageH;
    }
    const liveKeys = new Set();
    const liveShaders = new Set();
    renderSceneToTarget(packet, null, true, stageW, stageH, liveKeys, liveShaders, getTextureRgba);
    pruneCaches(liveKeys, liveShaders);
  };

  const capturePacketRgba = (packet, getTextureRgba) => {
    stageW = packet.stageWidth;
    stageH = packet.stageHeight;
    captureTarget = ensureFbo(captureTarget, stageW, stageH);
    const liveKeys = new Set();
    const liveShaders = new Set();
    renderSceneToTarget(packet, captureTarget.fbo, false, stageW, stageH, liveKeys, liveShaders, getTextureRgba);
    const rgba = new Uint8Array(stageW * stageH * 4);
    gl.bindFramebuffer(gl.FRAMEBUFFER, captureTarget.fbo);
    gl.readPixels(0, 0, stageW, stageH, gl.RGBA, gl.UNSIGNED_BYTE, rgba);
    gl.bindFramebuffer(gl.FRAMEBUFFER, null);
    // Because topLeft=false projects y=0 to bottom of FBO, gl.readPixels row 0 IS stage top row!
    return {width: stageW, height: stageH, rgba};
  };

  const dispose = () => {
    for (const tex of textureCache.values()) gl.deleteTexture(tex);
    textureCache.clear();
    for (const prog of shaderCache.values()) if (prog) gl.deleteProgram(prog.program);
    shaderCache.clear();
    destroyFboTarget(gl, transitionTarget);
    destroyFboTarget(gl, captureTarget);
    destroyFboTarget(gl, backdropTarget);
    destroyFboTarget(gl, backdropFlipTarget);
    for (const t of groupTargets) destroyFboTarget(gl, t);
    for (const t of maskTargets) destroyFboTarget(gl, t);
    groupTargets.length = 0;
    maskTargets.length = 0;
    gl.deleteTexture(whiteTex);
    gl.deleteTexture(transparentTex);
    gl.deleteBuffer(quadVbo);
    gl.deleteVertexArray(quadVao);
    gl.deleteBuffer(meshVbo);
    gl.deleteVertexArray(meshVao);
    gl.deleteProgram(spriteProg.program);
    gl.deleteProgram(ruleTransProg.program);
    gl.deleteProgram(alphaMaskProg.program);
    gl.deleteProgram(groupCompositeProg.program);
    gl.deleteProgram(flipProg.program);
  };

  return {renderPacket, capturePacketRgba, dispose};
}
