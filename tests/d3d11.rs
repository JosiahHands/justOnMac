//! Tests for windows/d3d11.rs. They call our Direct3D 11 and DXGI objects
//! through their method tables, by the numbers in Microsoft's headers, as the
//! game does, and check what Metal drew by reading the pixels back.
//!
//! Shaders are Metal source here, through a test translator, so these don't
//! depend on the DXBC translator.

#![cfg(target_arch = "x86_64")]

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use just_on_mac::objc::{self, Id};
use just_on_mac::send;
use just_on_mac::windows::d3d11::{self, *};
use just_on_mac::windows::shaders::{Buffer, Geometry, Signature, Stage, Tessellation, Translated};

type P = *mut c_void;

/// Calls method `index` of a COM object.
macro_rules! call {
    ($object:expr, $index:expr $(, $argument:expr => $type:ty)*; $result:ty) => {{
        let object: P = $object as P;
        assert!(!object.is_null(), "calling method {} of null", $index);
        let vtbl = *(object as *const *const usize);
        let method: unsafe extern "win64" fn(P $(, $type)*) -> $result = std::mem::transmute(*vtbl.add($index));
        method(object $(, $argument)*)
    }};
}

// Method numbers, from d3d11.h and dxgi.h.
const QUERY_INTERFACE: usize = 0;
const ADD_REF: usize = 1;
const RELEASE: usize = 2;
const CHILD_GET_DEVICE: usize = 3;
const CHILD_GET_PRIVATE_DATA: usize = 4;
const CHILD_SET_PRIVATE_DATA: usize = 5;
const CHILD_SET_PRIVATE_DATA_INTERFACE: usize = 6;
const RESOURCE_GET_TYPE: usize = 7;
const RESOURCE_GET_DESC: usize = 10;
const VIEW_GET_RESOURCE: usize = 7;

const DEV_CREATE_BUFFER: usize = 3;
const DEV_CREATE_TEXTURE2D: usize = 5;
const DEV_CREATE_SRV: usize = 7;
const DEV_CREATE_UAV: usize = 8;
const DEV_CREATE_RTV: usize = 9;
const DEV_CREATE_DSV: usize = 10;
const DEV_CREATE_INPUT_LAYOUT: usize = 11;
const DEV_CREATE_VERTEX_SHADER: usize = 12;
const DEV_CREATE_GEOMETRY_SHADER: usize = 13;
const DEV_CREATE_PIXEL_SHADER: usize = 15;
const DEV_CREATE_HULL_SHADER: usize = 16;
const DEV_CREATE_DOMAIN_SHADER: usize = 17;
const DEV_CREATE_COMPUTE_SHADER: usize = 18;
const DEV_CREATE_BLEND_STATE: usize = 20;
const DEV_CREATE_DEPTH_STENCIL_STATE: usize = 21;
const DEV_CREATE_RASTERIZER_STATE: usize = 22;
const DEV_CREATE_SAMPLER_STATE: usize = 23;
const DEV_CREATE_QUERY: usize = 24;
const DEV_CREATE_PREDICATE: usize = 25;
const DEV_CREATE_DEFERRED_CONTEXT: usize = 27;
const DEV_CHECK_FORMAT_SUPPORT: usize = 29;
const DEV_CHECK_MULTISAMPLE_QUALITY_LEVELS: usize = 30;
const DEV_CHECK_FEATURE_SUPPORT: usize = 33;
const DEV_GET_FEATURE_LEVEL: usize = 37;
const DEV_GET_IMMEDIATE_CONTEXT: usize = 40;

const CTX_PS_SET_SHADER_RESOURCES: usize = 8;
const CTX_PS_SET_SHADER: usize = 9;
const CTX_PS_SET_SAMPLERS: usize = 10;
const CTX_VS_SET_SHADER: usize = 11;
const CTX_DRAW_INDEXED: usize = 12;
const CTX_DRAW: usize = 13;
const CTX_DRAW_INDEXED_INSTANCED_INDIRECT: usize = 39;
const CTX_MAP: usize = 14;
const CTX_UNMAP: usize = 15;
const CTX_PS_SET_CONSTANT_BUFFERS: usize = 16;
const CTX_VS_SET_CONSTANT_BUFFERS: usize = 7;
const CTX_IA_SET_INPUT_LAYOUT: usize = 17;
const CTX_IA_SET_VERTEX_BUFFERS: usize = 18;
const CTX_IA_SET_INDEX_BUFFER: usize = 19;
const CTX_GS_SET_SHADER: usize = 23;
const CTX_GS_SET_SHADER_RESOURCES: usize = 31;
const CTX_IA_SET_PRIMITIVE_TOPOLOGY: usize = 24;
const CTX_BEGIN: usize = 27;
const CTX_END: usize = 28;
const CTX_GET_DATA: usize = 29;
const CTX_SET_PREDICATION: usize = 30;
const CTX_OM_SET_RENDER_TARGETS: usize = 33;
const CTX_OM_SET_BLEND_STATE: usize = 35;
const CTX_OM_SET_DEPTH_STENCIL_STATE: usize = 36;
const CTX_DISPATCH: usize = 41;
const CTX_RS_SET_STATE: usize = 43;
const CTX_RS_SET_VIEWPORTS: usize = 44;
const CTX_RS_SET_SCISSOR_RECTS: usize = 45;
const CTX_COPY_SUBRESOURCE_REGION: usize = 46;
const CTX_COPY_RESOURCE: usize = 47;
const CTX_UPDATE_SUBRESOURCE: usize = 48;
const CTX_COPY_STRUCTURE_COUNT: usize = 49;
const CTX_CLEAR_RENDER_TARGET_VIEW: usize = 50;
const CTX_CLEAR_UAV_UINT: usize = 51;
const CTX_CLEAR_DEPTH_STENCIL_VIEW: usize = 53;
const CTX_GENERATE_MIPS: usize = 54;
const CTX_EXECUTE_COMMAND_LIST: usize = 58;
const CTX_HS_SET_SHADER: usize = 60;
const CTX_DS_SET_SHADER: usize = 64;
const CTX_CS_SET_SHADER_RESOURCES: usize = 67;
const CTX_CS_SET_UAVS: usize = 68;
const CTX_CS_SET_SHADER: usize = 69;
const CTX_VS_GET_CONSTANT_BUFFERS: usize = 72;
const CTX_PS_GET_SHADER_RESOURCES: usize = 73;
const CTX_PS_GET_SHADER: usize = 74;
const CTX_CS_GET_SHADER_RESOURCES: usize = 105;
const CTX_OM_GET_RENDER_TARGETS: usize = 89;
const CTX_RS_GET_VIEWPORTS: usize = 95;
const CTX_CLEAR_STATE: usize = 110;
const CTX_FLUSH: usize = 111;
const CTX_GET_TYPE: usize = 112;
const CTX_CS_SET_CONSTANT_BUFFERS: usize = 71;
const CTX_FINISH_COMMAND_LIST: usize = 114;

const DXGI_GET_PARENT: usize = 6;
const FACTORY_ENUM_ADAPTERS: usize = 7;
const FACTORY_CREATE_SWAP_CHAIN: usize = 10;
const FACTORY_ENUM_ADAPTERS1: usize = 12;
const FACTORY_IS_CURRENT: usize = 13;
const ADAPTER_ENUM_OUTPUTS: usize = 7;
const ADAPTER_GET_DESC1: usize = 10;
const OUTPUT_GET_DESC: usize = 7;
const OUTPUT_GET_DISPLAY_MODE_LIST: usize = 8;
const OUTPUT_FIND_CLOSEST_MATCHING_MODE: usize = 9;
const DXGI_DEVICE_GET_ADAPTER: usize = 7;
const DXGI_DEVICE_SET_MAXIMUM_FRAME_LATENCY: usize = 12;
const DXGI_DEVICE_GET_MAXIMUM_FRAME_LATENCY: usize = 13;
const SWAP_GET_DEVICE: usize = 7;
const SWAP_PRESENT: usize = 8;
const SWAP_GET_BUFFER: usize = 9;
const SWAP_SET_FULLSCREEN_STATE: usize = 10;
const SWAP_GET_FULLSCREEN_STATE: usize = 11;
const SWAP_GET_DESC: usize = 12;
const SWAP_RESIZE_BUFFERS: usize = 13;
const SWAP_RESIZE_TARGET: usize = 14;
const SWAP_GET_LAST_PRESENT_COUNT: usize = 17;

const RGBA8: u32 = 28;
const R32G32_FLOAT: u32 = 16;
const R8_UNORM: u32 = 61;
const BGRA8: u32 = 87;
const R32G32B32A32_FLOAT: u32 = 2;
const D32_FLOAT: u32 = 40;
const D24_UNORM_S8_UINT: u32 = 45;
const R32G8X24_TYPELESS: u32 = 19;
const D32_FLOAT_S8X24_UINT: u32 = 20;
const R24G8_TYPELESS: u32 = 44;
const R32_TYPELESS: u32 = 39;
const R32_FLOAT: u32 = 41;
const R16_UINT: u32 = 57;

const BIND_VERTEX_BUFFER: u32 = 0x1;
const BIND_INDEX_BUFFER: u32 = 0x2;
const BIND_CONSTANT_BUFFER: u32 = 0x4;
const BIND_SHADER_RESOURCE: u32 = 0x8;
const BIND_RENDER_TARGET: u32 = 0x20;
const BIND_DEPTH_STENCIL: u32 = 0x40;
const BIND_UNORDERED_ACCESS: u32 = 0x80;
const USAGE_DEFAULT: u32 = 0;
const USAGE_DYNAMIC: u32 = 2;
const USAGE_STAGING: u32 = 3;
const CPU_WRITE: u32 = 0x10000;
const CPU_READ: u32 = 0x20000;
const MAP_READ: u32 = 1;
const MAP_WRITE_DISCARD: u32 = 4;
const MAP_WRITE_NO_OVERWRITE: u32 = 5;
const TRIANGLE_LIST: u32 = 4;
const PATCH_LIST_3: u32 = 35;
const MISC_BUFFER_STRUCTURED: u32 = 0x40;
const UAV_FLAG_COUNTER: u32 = 4;
const MISC_GENERATE_MIPS: u32 = 1;

/// Turns the tests' shaders into what d3d11.rs expects from the DXBC
/// translator. Each is a header, then `---`, then Metal source. The header's
/// first line is the stage, the function and, for compute shaders, the
/// thread group size. Each later line is a vertex input (semantic, index
/// and register), or starts with a word saying what else it sets:
///
/// - `buffer Kind N slot`, or `buffer Kind slot` for kinds without a
///   number, such as `buffer Uav 0 29` or `buffer Params 30`
/// - `cb slot bytes`, a constant buffer the shader reads
/// - `extra name`, the `buffer_entry` or `draw_entry`
/// - `outputs N`, the `output_registers`
/// - `geometry inputs primitive vertices instances`
/// - `tessellation domain partitioning primitive inputs outputs max patch`
fn translator(code: &[u8]) -> Result<Translated, String> {
    *TRANSLATIONS
        .lock()
        .unwrap()
        .entry(code.to_vec())
        .or_insert(0) += 1;
    let text = std::str::from_utf8(code).map_err(|e| e.to_string())?;
    let (header, msl) = text.split_once("\n---\n").ok_or("no header")?;
    let mut lines = header.lines();
    let first: Vec<&str> = lines.next().ok_or("empty")?.split_whitespace().collect();
    let stage = match first[0] {
        "vertex" => Stage::Vertex,
        "pixel" => Stage::Pixel,
        "compute" => Stage::Compute,
        "geometry" => Stage::Geometry,
        "hull" => Stage::Hull,
        "domain" => Stage::Domain,
        other => return Err(format!("unknown stage {other}")),
    };
    let threads = if first.len() == 5 {
        [
            first[2].parse().unwrap(),
            first[3].parse().unwrap(),
            first[4].parse().unwrap(),
        ]
    } else {
        [1, 1, 1]
    };
    let mut translated = Translated {
        stage,
        msl: msl.into(),
        entry: first[1].into(),
        inputs: Vec::new(),
        outputs: Vec::new(),
        threads,
        buffers: Vec::new(),
        constant_buffers: Vec::new(),
        buffer_entry: None,
        draw_entry: None,
        output_registers: 0,
        tessellation: None,
        geometry: None,
        early_depth: false,
    };
    for line in lines {
        let parts: Vec<&str> = line.split_whitespace().collect();
        let n = |i: usize| -> u32 { parts[i].parse().unwrap() };
        match parts[0] {
            "buffer" => {
                let kind = match parts[1] {
                    "Resource" => Buffer::Resource(n(2)),
                    "Uav" => Buffer::Uav(n(2)),
                    "Counter" => Buffer::Counter(n(2)),
                    "Sizes" => Buffer::Sizes,
                    "Params" => Buffer::Params,
                    "Indices" => Buffer::Indices,
                    "StageIn" => Buffer::StageIn,
                    "StageOut" => Buffer::StageOut,
                    "Patches" => Buffer::Patches,
                    "TessFactors" => Buffer::TessFactors,
                    "Counts" => Buffer::Counts,
                    other => return Err(format!("unknown buffer {other}")),
                };
                translated.buffers.push((kind, n(parts.len() - 1)));
            }
            "cb" => translated.constant_buffers.push((n(1), n(2))),
            "extra" if stage == Stage::Vertex => translated.buffer_entry = Some(parts[1].into()),
            "extra" => translated.draw_entry = Some(parts[1].into()),
            "outputs" => translated.output_registers = n(1),
            "geometry" => {
                translated.geometry = Some(Geometry {
                    input_vertices: n(1),
                    output_primitive: n(2),
                    vertices: n(3),
                    instances: n(4),
                })
            }
            "tessellation" => {
                translated.tessellation = Some(Tessellation {
                    domain: n(1),
                    partitioning: n(2),
                    output_primitive: n(3),
                    input_points: n(4),
                    output_points: n(5),
                    max_factor: n(6) as f32,
                    patch_registers: n(7),
                })
            }
            _ => translated.inputs.push(Signature {
                semantic: parts[0].into(),
                index: n(1),
                register: n(2),
                mask: 15,
            }),
        }
    }
    Ok(translated)
}

/// How many times `translator` translated each shader.
static TRANSLATIONS: Mutex<BTreeMap<Vec<u8>, u32>> = Mutex::new(BTreeMap::new());

fn translations(code: &[u8]) -> u32 {
    TRANSLATIONS.lock().unwrap().get(code).copied().unwrap_or(0)
}

/// Where these tests keep translated shaders, instead of the user's cache.
fn test_cache() -> &'static PathBuf {
    static FOLDER: OnceLock<PathBuf> = OnceLock::new();
    FOLDER.get_or_init(|| {
        std::env::temp_dir().join(format!("justonmac-d3d11-tests-{}", std::process::id()))
    })
}

const COMMON: &str = "#include <metal_stdlib>\nusing namespace metal;\n\
    struct Out { float4 position [[position]]; float4 color [[user(COLOR0)]]; };\n";

fn vertex_shader() -> Vec<u8> {
    format!(
        "vertex vs_main\nPOSITION 0 0\nCOLOR 0 1\n---\n{COMMON}\
         struct In {{ float4 position [[attribute(0)]]; float4 color [[attribute(1)]]; }};\n\
         vertex Out vs_main(In input [[stage_in]]) {{ Out o; o.position = input.position; o.color = input.color; return o; }}\n"
    )
    .into_bytes()
}

/// Multiplies the vertex color by constant buffer 0.
fn tint_shader() -> Vec<u8> {
    format!(
        "pixel ps_main\n---\n{COMMON}\
         fragment float4 ps_main(Out input [[stage_in]], constant float4& tint [[buffer(0)]]) {{ return input.color * tint; }}\n"
    )
    .into_bytes()
}

/// Samples texture 0 at the vertex color's red and green.
fn texture_shader() -> Vec<u8> {
    format!(
        "pixel ps_texture\n---\n{COMMON}\
         fragment float4 ps_texture(Out input [[stage_in]], texture2d<float> image [[texture(0)]], sampler s [[sampler(0)]]) {{\n\
         return image.sample(s, input.color.xy); }}\n"
    )
    .into_bytes()
}

/// Writes each pixel's position into UAV 0.
fn compute_shader() -> Vec<u8> {
    "compute cs_main 4 4 1\n---\n#include <metal_stdlib>\nusing namespace metal;\n\
     kernel void cs_main(texture2d<float, access::write> output [[texture(64)]], uint2 id [[thread_position_in_grid]]) {\n\
     output.write(float4(float(id.x) / 255.0, float(id.y) / 255.0, 1, 1), id); }\n"
        .as_bytes()
        .to_vec()
}

/// Passes the vertex color through.
fn color_shader() -> Vec<u8> {
    format!("pixel ps_color\n---\n{COMMON}fragment float4 ps_color(Out input [[stage_in]]) {{ return input.color; }}\n").into_bytes()
}

/// shaders.rs's `StageParams`, as the shaders below see it.
const STAGE_PARAMS: &str = "struct StageParams { uint input_stride; uint index_size; uint first; int base_vertex; \
    uint count; uint vertices; uint instances; uint patch_stride; uint strip; };\n\
    static inline uint d3d_vertex(constant StageParams& p, const device uchar* indices, uint position) {\n\
    if (p.index_size == 2u) return uint(int(((const device ushort*)indices)[p.first + position]) + p.base_vertex);\n\
    if (p.index_size == 4u) return uint(int(((const device uint*)indices)[p.first + position]) + p.base_vertex);\n\
    return p.first + position; }\n";

/// A vertex shader that can also write its positions to a buffer, for a
/// hull or geometry shader, as shaders.rs's do.
fn staged_vertex_shader() -> Vec<u8> {
    format!(
        "vertex vs_main\nPOSITION 0 0\nCOLOR 0 1\noutputs 1\nextra vs_buffer\nbuffer Params 30\nbuffer StageOut 29\n---\n{COMMON}{STAGE_PARAMS}\
         struct In {{ float4 position [[attribute(0)]]; float4 color [[attribute(1)]]; }};\n\
         vertex Out vs_main(In input [[stage_in]]) {{ Out o; o.position = input.position; o.color = input.color; return o; }}\n\
         vertex void vs_buffer(In input [[stage_in]], uint vid [[vertex_id]], uint iid [[instance_id]], uint base_instance [[base_instance]],\n\
             constant StageParams& params [[buffer(30)]], device uint4* stage_out [[buffer(29)]]) {{\n\
             stage_out[(iid - base_instance) * params.vertices + vid] = as_type<uint4>(input.position); }}\n"
    )
    .into_bytes()
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Vertex {
    position: [f32; 4],
    color: [f32; 4],
}

/// Two triangles covering a rectangle in clip space.
fn quad(left: f32, top: f32, right: f32, bottom: f32, z: f32, color: [f32; 4]) -> Vec<Vertex> {
    let v = |x, y| Vertex {
        position: [x, y, z, 1.0],
        color,
    };
    vec![
        v(left, top),
        v(right, top),
        v(left, bottom),
        v(left, bottom),
        v(right, top),
        v(right, bottom),
    ]
}

fn bytes_of<T>(items: &[T]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(items.as_ptr().cast(), std::mem::size_of_val(items)) }
}

fn guid_of(text: &str) -> [u8; 16] {
    let hex: String = text.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    let byte = |i: usize| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
    let mut guid = [0u8; 16];
    for (i, slot) in [3, 2, 1, 0, 5, 4, 7, 6].iter().enumerate() {
        guid[i] = byte(*slot);
    }
    for (i, slot) in guid.iter_mut().enumerate().skip(8) {
        *slot = byte(i);
    }
    guid
}

/// A device and its immediate context.
struct Gfx {
    device: P,
    context: P,
}

impl Gfx {
    fn new() -> Gfx {
        set_translator(translator);
        set_shader_cache(Some(test_cache().clone()));
        let mut device = null_mut();
        let mut context = null_mut();
        let mut level = 0u32;
        let levels = [0xb000u32, 0xa100, 0xa000];
        let result = unsafe {
            D3D11CreateDevice(
                null_mut(),
                1,
                0,
                0,
                levels.as_ptr(),
                3,
                7,
                &mut device,
                &mut level,
                &mut context,
            )
        };
        assert_eq!(result, 0);
        assert_eq!(level, 0xb000);
        Gfx {
            device: device.cast(),
            context: context.cast(),
        }
    }

    fn buffer(&self, bytes: &[u8], bind: u32, usage: u32, cpu: u32) -> P {
        let desc = BufferDesc {
            ByteWidth: bytes.len() as u32,
            Usage: usage,
            BindFlags: bind,
            CPUAccessFlags: cpu,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let init = SubresourceData {
            pSysMem: bytes.as_ptr().cast(),
            SysMemPitch: 0,
            SysMemSlicePitch: 0,
        };
        let mut out = null_mut();
        let result = unsafe {
            call!(self.device, DEV_CREATE_BUFFER, &desc => *const BufferDesc, &init => *const SubresourceData, &mut out => *mut P; i32)
        };
        assert_eq!(result, 0);
        out
    }

    fn buffer_desc(&self, desc: BufferDesc, bytes: &[u8]) -> P {
        let init = SubresourceData {
            pSysMem: bytes.as_ptr().cast(),
            SysMemPitch: 0,
            SysMemSlicePitch: 0,
        };
        let mut out = null_mut();
        let result = unsafe {
            call!(self.device, DEV_CREATE_BUFFER, &desc => *const BufferDesc, &init => *const SubresourceData, &mut out => *mut P; i32)
        };
        assert_eq!(result, 0);
        out
    }

    /// Reads back a buffer's first `size` bytes as `u32`s.
    fn read_buffer(&self, buffer: P, size: u32) -> Vec<u32> {
        let desc = BufferDesc {
            ByteWidth: size,
            Usage: USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: CPU_READ,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let staging = self.buffer_desc(desc, &vec![0; size as usize]);
        unsafe {
            let region = Box3 {
                left: 0,
                top: 0,
                front: 0,
                right: size,
                bottom: 1,
                back: 1,
            };
            call!(self.context, CTX_COPY_SUBRESOURCE_REGION, staging => P, 0u32 => u32, 0u32 => u32, 0u32 => u32, 0u32 => u32,
                buffer => P, 0u32 => u32, &region => *const Box3; ());
            let mut mapped = MappedSubresource {
                pData: null_mut(),
                RowPitch: 0,
                DepthPitch: 0,
            };
            let result = call!(self.context, CTX_MAP, staging => P, 0u32 => u32, MAP_READ => u32, 0u32 => u32, &mut mapped => *mut MappedSubresource; i32);
            assert_eq!(result, 0, "Map");
            let values =
                std::slice::from_raw_parts(mapped.pData.cast::<u32>(), size as usize / 4).to_vec();
            call!(self.context, CTX_UNMAP, staging => P, 0u32 => u32; ());
            release(staging);
            values
        }
    }

    fn texture(&self, desc: Texture2DDesc, init: &[SubresourceData]) -> P {
        let mut out = null_mut();
        let init = if init.is_empty() {
            null()
        } else {
            init.as_ptr()
        };
        let result = unsafe {
            call!(self.device, DEV_CREATE_TEXTURE2D, &desc => *const Texture2DDesc, init => *const SubresourceData, &mut out => *mut P; i32)
        };
        assert_eq!(result, 0, "CreateTexture2D");
        out
    }

    fn target(&self, width: u32, height: u32, format: u32) -> (P, P) {
        let texture = self.texture(
            tex_desc(
                width,
                height,
                format,
                BIND_RENDER_TARGET | BIND_SHADER_RESOURCE,
                USAGE_DEFAULT,
                0,
            ),
            &[],
        );
        let mut view = null_mut();
        let result = unsafe {
            call!(self.device, DEV_CREATE_RTV, texture => P, null::<c_void>() => *const c_void, &mut view => *mut P; i32)
        };
        assert_eq!(result, 0);
        (texture, view)
    }

    /// Reads back a 2D texture's first subresource, rows packed together.
    fn read(
        &self,
        texture: P,
        width: u32,
        height: u32,
        format: u32,
        pixel_bytes: usize,
    ) -> Vec<u8> {
        self.read_sub(texture, 0, width, height, format, pixel_bytes, 1)
    }

    #[allow(clippy::too_many_arguments)]
    fn read_sub(
        &self,
        texture: P,
        sub: u32,
        width: u32,
        height: u32,
        format: u32,
        pixel_bytes: usize,
        mips: u32,
    ) -> Vec<u8> {
        unsafe {
            let mut desc = tex_desc(width, height, format, 0, USAGE_STAGING, CPU_READ);
            desc.MipLevels = mips;
            let staging = self.texture(desc, &[]);
            if mips == 1 && sub == 0 {
                call!(self.context, CTX_COPY_RESOURCE, staging => P, texture => P; ());
            } else {
                call!(self.context, CTX_COPY_SUBRESOURCE_REGION, staging => P, 0u32 => u32, 0u32 => u32, 0u32 => u32, 0u32 => u32,
                    texture => P, sub => u32, null::<Box3>() => *const Box3; ());
            }
            let mut mapped = MappedSubresource {
                pData: null_mut(),
                RowPitch: 0,
                DepthPitch: 0,
            };
            let result = call!(self.context, CTX_MAP, staging => P, 0u32 => u32, MAP_READ => u32, 0u32 => u32, &mut mapped => *mut MappedSubresource; i32);
            assert_eq!(result, 0, "Map");
            let row = width as usize * pixel_bytes;
            let mut pixels = Vec::new();
            for y in 0..height as usize {
                let start = mapped.pData.cast::<u8>().add(y * mapped.RowPitch as usize);
                pixels.extend_from_slice(std::slice::from_raw_parts(start, row));
            }
            call!(self.context, CTX_UNMAP, staging => P, 0u32 => u32; ());
            release(staging);
            pixels
        }
    }

    fn shader(&self, method: usize, code: &[u8]) -> P {
        let mut out = null_mut();
        let result = unsafe {
            call!(self.device, method, code.as_ptr() => *const u8, code.len() => usize, null_mut::<c_void>() => P, &mut out => *mut P; i32)
        };
        assert_eq!(result, 0);
        out
    }

    /// Sets up the vertex shader, input layout and vertex buffer for `vertices`.
    fn geometry(&self, context: P, vertices: &[Vertex]) -> Vec<P> {
        self.geometry_with(context, vertices, &vertex_shader())
    }

    /// The same with another vertex shader, which reads the same inputs.
    fn geometry_with(&self, context: P, vertices: &[Vertex], vs_code: &[u8]) -> Vec<P> {
        self.geometry_named(context, vertices, vs_code, [c"POSITION", c"color"])
    }

    /// The same with other semantics for the position and color.
    fn geometry_named(
        &self,
        context: P,
        vertices: &[Vertex],
        vs_code: &[u8],
        names: [&std::ffi::CStr; 2],
    ) -> Vec<P> {
        unsafe {
            let vs = self.shader(DEV_CREATE_VERTEX_SHADER, vs_code);
            let elements = [
                InputElementDesc {
                    SemanticName: names[0].as_ptr(),
                    SemanticIndex: 0,
                    Format: R32G32B32A32_FLOAT,
                    InputSlot: 0,
                    AlignedByteOffset: 0,
                    InputSlotClass: 0,
                    InstanceDataStepRate: 0,
                },
                InputElementDesc {
                    SemanticName: names[1].as_ptr(),
                    SemanticIndex: 0,
                    Format: R32G32B32A32_FLOAT,
                    InputSlot: 0,
                    AlignedByteOffset: u32::MAX,
                    InputSlotClass: 0,
                    InstanceDataStepRate: 0,
                },
            ];
            let mut layout = null_mut();
            let result = call!(self.device, DEV_CREATE_INPUT_LAYOUT, elements.as_ptr() => *const InputElementDesc, 2u32 => u32,
                vs_code.as_ptr() => *const u8, vs_code.len() => usize, &mut layout => *mut P; i32);
            assert_eq!(result, 0);
            let vb = self.buffer(bytes_of(vertices), BIND_VERTEX_BUFFER, USAGE_DEFAULT, 0);
            let stride = size_of::<Vertex>() as u32;
            let offset = 0u32;
            call!(context, CTX_VS_SET_SHADER, vs => P, null::<P>() => *const P, 0u32 => u32; ());
            call!(context, CTX_IA_SET_INPUT_LAYOUT, layout => P; ());
            call!(context, CTX_IA_SET_VERTEX_BUFFERS, 0u32 => u32, 1u32 => u32, &vb => *const P, &stride => *const u32, &offset => *const u32; ());
            call!(context, CTX_IA_SET_PRIMITIVE_TOPOLOGY, TRIANGLE_LIST => u32; ());
            vec![vs, layout, vb]
        }
    }

    fn viewport(&self, context: P, width: u32, height: u32) {
        let viewport = Viewport {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: width as f32,
            Height: height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        unsafe {
            call!(context, CTX_RS_SET_VIEWPORTS, 1u32 => u32, &viewport => *const Viewport; ())
        };
    }
}

fn tex_desc(
    width: u32,
    height: u32,
    format: u32,
    bind: u32,
    usage: u32,
    cpu: u32,
) -> Texture2DDesc {
    Texture2DDesc {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleCount: 1,
        SampleQuality: 0,
        Usage: usage,
        BindFlags: bind,
        CPUAccessFlags: cpu,
        MiscFlags: 0,
    }
}

fn release(object: P) -> u32 {
    unsafe { call!(object, RELEASE; u32) }
}

fn pixel(pixels: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
    let i = (y * width + x) as usize * 4;
    [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
}

#[test]
fn structs_match_windows_sizes() {
    assert_eq!(size_of::<BufferDesc>(), 24);
    assert_eq!(size_of::<SubresourceData>(), 16);
    assert_eq!(size_of::<Texture1DDesc>(), 32);
    assert_eq!(size_of::<Texture2DDesc>(), 44);
    assert_eq!(size_of::<Texture3DDesc>(), 36);
    assert_eq!(size_of::<Box3>(), 24);
    assert_eq!(size_of::<MappedSubresource>(), 16);
    assert_eq!(size_of::<BlendDesc>(), 264);
    assert_eq!(size_of::<DepthStencilDesc>(), 52);
    assert_eq!(size_of::<RasterizerDesc>(), 40);
    assert_eq!(size_of::<SamplerDesc>(), 52);
    assert_eq!(size_of::<InputElementDesc>(), 32);
    assert_eq!(size_of::<Viewport>(), 24);
    assert_eq!(size_of::<Rect>(), 16);
    assert_eq!(size_of::<ModeDesc>(), 28);
    assert_eq!(size_of::<SwapChainDesc>(), 72);
    assert_eq!(size_of::<AdapterDesc1>(), 312);
    assert_eq!(size_of::<OutputDesc>(), 96);
}

#[test]
fn interface_ids_match_the_headers() {
    let known = [
        (IID_D3D11_DEVICE, "db6f6ddb-ac77-4e88-8253-819df9bbf140"),
        (
            IID_D3D11_DEVICE_CONTEXT,
            "c0bfa96c-e089-44fb-8eaf-26f8796190da",
        ),
        (IID_D3D11_TEXTURE2D, "6f15aaf2-d208-4e89-9ab4-489535d34f9c"),
        (IID_D3D11_TEXTURE3D, "037e866e-f56d-4357-a8af-9dabbe6e250e"),
        (IID_D3D11_TEXTURE1D, "f8fb5c27-c6b3-4f75-a4c8-439af2ef564c"),
        (IID_D3D11_BUFFER, "48570b85-d1ee-4fcd-a250-eb350722b037"),
        (IID_D3D11_RESOURCE, "dc8e63f3-d12b-4952-b47b-5e45026a862d"),
        (IID_DXGI_FACTORY, "7b7166ec-21c7-44ae-b21a-c9ae321ae369"),
        (IID_DXGI_FACTORY1, "770aae78-f26f-4dba-a829-253c83d1b387"),
        (IID_DXGI_DEVICE, "54ec77fa-1377-44e6-8c32-88fd5f44c84c"),
        (IID_DXGI_DEVICE1, "77db970f-6276-48ba-ba28-070143b4392c"),
        (IID_DXGI_ADAPTER1, "29038f61-3839-4626-91fd-086879011a05"),
        (IID_DXGI_SWAP_CHAIN, "310d36a0-d2e7-4c0a-aa04-6a9d23b8886a"),
        (IID_IUNKNOWN, "00000000-0000-0000-c000-000000000046"),
    ];
    for (iid, text) in known {
        assert_eq!(iid, guid_of(text), "{text}");
    }
}

#[test]
fn exports_what_the_game_imports() {
    let exports = d3d11::exports();
    for (dll, name) in [
        ("d3d11.dll", "D3D11CreateDevice"),
        ("dxgi.dll", "CreateDXGIFactory"),
        ("dxgi.dll", "CreateDXGIFactory1"),
        ("d3d9.dll", "D3DPERF_SetOptions"),
    ] {
        let export = exports
            .iter()
            .find(|e| e.dll == dll && e.name == name)
            .unwrap_or_else(|| panic!("{dll}!{name}"));
        assert_ne!(export.address, 0);
    }
}

#[test]
fn makes_a_device_and_finds_its_adapter_and_display() {
    let gfx = Gfx::new();
    unsafe {
        assert_eq!(call!(gfx.device, DEV_GET_FEATURE_LEVEL; u32), 0xb000);
        assert_eq!(call!(gfx.context, CTX_GET_TYPE; u32), 0);
        let mut context = null_mut();
        call!(gfx.device, DEV_GET_IMMEDIATE_CONTEXT, &mut context => *mut P; ());
        assert_eq!(context, gfx.context);
        release(context);

        // The game's path: device -> IDXGIDevice1 -> adapter -> factory.
        let mut dxgi = null_mut();
        assert_eq!(
            call!(gfx.device, QUERY_INTERFACE, &IID_DXGI_DEVICE1 => *const [u8; 16], &mut dxgi => *mut P; i32),
            0
        );
        let mut back = null_mut();
        assert_eq!(
            call!(dxgi, QUERY_INTERFACE, &IID_IUNKNOWN => *const [u8; 16], &mut back => *mut P; i32),
            0
        );
        assert_eq!(back, gfx.device, "IUnknown is the same object");
        release(back);
        assert_eq!(
            call!(dxgi, DXGI_DEVICE_SET_MAXIMUM_FRAME_LATENCY, 2u32 => u32; i32),
            0
        );
        let mut latency = 0u32;
        call!(dxgi, DXGI_DEVICE_GET_MAXIMUM_FRAME_LATENCY, &mut latency => *mut u32; i32);
        assert_eq!(latency, 2);
        let mut adapter = null_mut();
        assert_eq!(
            call!(dxgi, DXGI_DEVICE_GET_ADAPTER, &mut adapter => *mut P; i32),
            0
        );
        let mut factory = null_mut();
        assert_eq!(
            call!(adapter, DXGI_GET_PARENT, &IID_DXGI_FACTORY1 => *const [u8; 16], &mut factory => *mut P; i32),
            0
        );
        assert_eq!(call!(factory, FACTORY_IS_CURRENT; i32), 1);

        let mut desc: AdapterDesc1 = std::mem::zeroed();
        assert_eq!(
            call!(adapter, ADAPTER_GET_DESC1, &mut desc => *mut AdapterDesc1; i32),
            0
        );
        let name = String::from_utf16_lossy(&desc.Description)
            .trim_end_matches('\0')
            .to_string();
        assert!(!name.is_empty());
        assert!(desc.DedicatedVideoMemory > 0);

        let mut output = null_mut();
        assert_eq!(
            call!(adapter, ADAPTER_ENUM_OUTPUTS, 0u32 => u32, &mut output => *mut P; i32),
            0
        );
        let mut none = null_mut();
        assert_ne!(
            call!(adapter, ADAPTER_ENUM_OUTPUTS, 1u32 => u32, &mut none => *mut P; i32),
            0
        );
        let mut output_desc: OutputDesc = std::mem::zeroed();
        assert_eq!(
            call!(output, OUTPUT_GET_DESC, &mut output_desc => *mut OutputDesc; i32),
            0
        );
        assert!(output_desc.DesktopCoordinates[2] > 0);
        let mut count = 0u32;
        assert_eq!(
            call!(output, OUTPUT_GET_DISPLAY_MODE_LIST, RGBA8 => u32, 0u32 => u32, &mut count => *mut u32, null_mut::<ModeDesc>() => *mut ModeDesc; i32),
            0
        );
        assert!(count > 0);
        let mut modes = vec![ModeDesc::default(); count as usize];
        assert_eq!(
            call!(output, OUTPUT_GET_DISPLAY_MODE_LIST, RGBA8 => u32, 0u32 => u32, &mut count => *mut u32, modes.as_mut_ptr() => *mut ModeDesc; i32),
            0
        );
        assert!(
            modes
                .iter()
                .all(|m| m.Width > 0 && m.Height > 0 && m.Format == RGBA8)
        );
        let want = ModeDesc {
            Width: 1280,
            Height: 720,
            RefreshNumerator: 60,
            RefreshDenominator: 1,
            Format: RGBA8,
            ..ModeDesc::default()
        };
        let mut closest = ModeDesc::default();
        assert_eq!(
            call!(output, OUTPUT_FIND_CLOSEST_MATCHING_MODE, &want => *const ModeDesc, &mut closest => *mut ModeDesc, null_mut::<c_void>() => P; i32),
            0
        );
        assert!(closest.Width > 0);

        for object in [output, factory, adapter, dxgi] {
            release(object);
        }
    }
}

#[test]
fn factory_lists_one_adapter() {
    unsafe {
        let mut factory = null_mut();
        assert_eq!(CreateDXGIFactory1(&IID_DXGI_FACTORY1, &mut factory), 0);
        let mut adapter = null_mut();
        assert_eq!(
            call!(factory, FACTORY_ENUM_ADAPTERS1, 0u32 => u32, &mut adapter => *mut P; i32),
            0
        );
        let mut second = null_mut();
        assert_eq!(
            call!(factory, FACTORY_ENUM_ADAPTERS, 1u32 => u32, &mut second => *mut P; i32),
            0x887A0002u32 as i32
        );
        // The game may make its device on the adapter it found.
        let mut device = null_mut();
        let mut context = null_mut();
        assert_eq!(
            D3D11CreateDevice(
                adapter.cast(),
                0,
                0,
                0,
                null(),
                0,
                7,
                &mut device,
                null_mut(),
                &mut context
            ),
            0
        );
        let mut wrong = null_mut();
        assert_eq!(
            CreateDXGIFactory(&IID_D3D11_DEVICE, &mut wrong),
            0x80004002u32 as i32
        );
        for object in [context.cast(), device.cast(), adapter, factory] {
            release(object);
        }
    }
}

#[test]
fn checks_formats_and_features() {
    let gfx = Gfx::new();
    unsafe {
        let mut support = 0u32;
        assert_eq!(
            call!(gfx.device, DEV_CHECK_FORMAT_SUPPORT, RGBA8 => u32, &mut support => *mut u32; i32),
            0
        );
        assert_ne!(support & 0x4000, 0, "render target");
        assert_ne!(support & 0x20, 0, "texture 2D");
        assert_eq!(
            call!(gfx.device, DEV_CHECK_FORMAT_SUPPORT, D24_UNORM_S8_UINT => u32, &mut support => *mut u32; i32),
            0
        );
        assert_ne!(support & 0x10000, 0, "depth stencil");
        let mut levels = 0u32;
        call!(gfx.device, DEV_CHECK_MULTISAMPLE_QUALITY_LEVELS, RGBA8 => u32, 4u32 => u32, &mut levels => *mut u32; i32);
        assert_eq!(levels, 1);
        let mut threading = [7u32; 2];
        assert_eq!(
            call!(gfx.device, DEV_CHECK_FEATURE_SUPPORT, 0u32 => u32, threading.as_mut_ptr() => *mut u32, 8u32 => u32; i32),
            0
        );
        // Command lists count as the driver's, so games don't move a
        // deferred UpdateSubresource's source back by its box's offset.
        assert_eq!(threading, [1, 1]);
    }
}

#[test]
fn buffers_update_copy_and_read_back() {
    let gfx = Gfx::new();
    unsafe {
        let data: Vec<u8> = (0..64).collect();
        let buffer = gfx.buffer(&data, BIND_VERTEX_BUFFER, USAGE_DEFAULT, 0);
        let mut desc = BufferDesc::default();
        call!(buffer, RESOURCE_GET_DESC, &mut desc => *mut BufferDesc; ());
        assert_eq!(desc.ByteWidth, 64);
        let mut dim = 0u32;
        call!(buffer, RESOURCE_GET_TYPE, &mut dim => *mut u32; ());
        assert_eq!(dim, 1);

        let patch = [0xAAu8; 8];
        let region = Box3 {
            left: 8,
            top: 0,
            front: 0,
            right: 16,
            bottom: 1,
            back: 1,
        };
        call!(gfx.context, CTX_UPDATE_SUBRESOURCE, buffer => P, 0u32 => u32, &region => *const Box3, patch.as_ptr() => *const u8, 0u32 => u32, 0u32 => u32; ());

        let staging = gfx.buffer(&[0u8; 64], 0, USAGE_STAGING, CPU_READ);
        let from = Box3 {
            left: 4,
            top: 0,
            front: 0,
            right: 20,
            bottom: 1,
            back: 1,
        };
        call!(gfx.context, CTX_COPY_SUBRESOURCE_REGION, staging => P, 0u32 => u32, 32u32 => u32, 0u32 => u32, 0u32 => u32,
            buffer => P, 0u32 => u32, &from => *const Box3; ());
        let mut mapped = MappedSubresource {
            pData: null_mut(),
            RowPitch: 0,
            DepthPitch: 0,
        };
        assert_eq!(
            call!(gfx.context, CTX_MAP, staging => P, 0u32 => u32, MAP_READ => u32, 0u32 => u32, &mut mapped => *mut MappedSubresource; i32),
            0
        );
        let read = std::slice::from_raw_parts(mapped.pData.cast::<u8>(), 64);
        let mut want = data[4..20].to_vec();
        want[4..12].fill(0xAA);
        assert_eq!(&read[32..48], &want[..]);
        assert_eq!(&read[..32], &[0u8; 32]);
        call!(gfx.context, CTX_UNMAP, staging => P, 0u32 => u32; ());
        release(staging);
        assert_eq!(release(buffer), 0);
    }
}

#[test]
fn textures_upload_and_read_back() {
    let gfx = Gfx::new();
    let (width, height) = (5u32, 3u32);
    // Rows with padding the texture must skip.
    let pitch = 32usize;
    let mut data = vec![0xEEu8; pitch * height as usize];
    for y in 0..height as usize {
        for x in 0..width as usize {
            data[y * pitch + x * 4..y * pitch + x * 4 + 4]
                .copy_from_slice(&[x as u8, y as u8, 7, 255]);
        }
    }
    let init = [SubresourceData {
        pSysMem: data.as_ptr().cast(),
        SysMemPitch: pitch as u32,
        SysMemSlicePitch: 0,
    }];
    let texture = gfx.texture(
        tex_desc(width, height, RGBA8, BIND_SHADER_RESOURCE, USAGE_DEFAULT, 0),
        &init,
    );
    let pixels = gfx.read(texture, width, height, RGBA8, 4);
    for y in 0..height {
        for x in 0..width {
            assert_eq!(pixel(&pixels, width, x, y), [x as u8, y as u8, 7, 255]);
        }
    }
    // Change one pixel with UpdateSubresource.
    let region = Box3 {
        left: 2,
        top: 1,
        front: 0,
        right: 3,
        bottom: 2,
        back: 1,
    };
    let red = [255u8, 0, 0, 255];
    unsafe {
        call!(gfx.context, CTX_UPDATE_SUBRESOURCE, texture => P, 0u32 => u32, &region => *const Box3, red.as_ptr() => *const u8, 4u32 => u32, 4u32 => u32; ());
    }
    let pixels = gfx.read(texture, width, height, RGBA8, 4);
    assert_eq!(pixel(&pixels, width, 2, 1), red);
    assert_eq!(pixel(&pixels, width, 1, 1), [1, 1, 7, 255]);
}

#[test]
fn clears_color_and_depth() {
    let gfx = Gfx::new();
    unsafe {
        let (texture, view) = gfx.target(8, 8, BGRA8);
        let color = [1.0f32, 0.5, 0.0, 1.0];
        call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, view => P, &color => *const [f32; 4]; ());
        let pixels = gfx.read(texture, 8, 8, BGRA8, 4);
        assert_eq!(pixel(&pixels, 8, 3, 3), [0, 128, 255, 255]);

        for (format, check) in [(D32_FLOAT, 0u8), (D24_UNORM_S8_UINT, 1)] {
            let depth = gfx.texture(
                tex_desc(4, 4, format, BIND_DEPTH_STENCIL, USAGE_DEFAULT, 0),
                &[],
            );
            let mut dsv = null_mut();
            assert_eq!(
                call!(gfx.device, DEV_CREATE_DSV, depth => P, null::<c_void>() => *const c_void, &mut dsv => *mut P; i32),
                0
            );
            call!(gfx.context, CTX_CLEAR_DEPTH_STENCIL_VIEW, dsv => P, 3u32 => u32, 0.25f32 => f32, 9u8 => u8; ());
            let pixels = gfx.read(depth, 4, 4, format, 4);
            let value = u32::from_le_bytes([pixels[0], pixels[1], pixels[2], pixels[3]]);
            if check == 0 {
                assert_eq!(f32::from_bits(value), 0.25);
            } else {
                let unorm = value & 0xffffff;
                assert!((unorm as f32 / 16777215.0 - 0.25).abs() < 1e-4, "{unorm:x}");
            }
            release(dsv);
            release(depth);
        }
        release(view);
        release(texture);
    }
}

#[test]
fn draws_with_constant_buffers_discarded_between_draws() {
    let gfx = Gfx::new();
    unsafe {
        let (texture, view) = gfx.target(16, 16, RGBA8);
        let white = [1.0f32; 4];
        let mut vertices = quad(-1.0, 1.0, 0.0, -1.0, 0.5, white);
        vertices.extend(quad(0.0, 1.0, 1.0, -1.0, 0.5, white));
        let objects = gfx.geometry(gfx.context, &vertices);
        let ps = gfx.shader(DEV_CREATE_PIXEL_SHADER, &tint_shader());
        let cb = gfx.buffer(&[0u8; 16], BIND_CONSTANT_BUFFER, USAGE_DYNAMIC, CPU_WRITE);
        call!(gfx.context, CTX_PS_SET_SHADER, ps => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_PS_SET_CONSTANT_BUFFERS, 0u32 => u32, 1u32 => u32, &cb => *const P; ());
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &view => *const P, null_mut::<c_void>() => P; ());
        gfx.viewport(gfx.context, 16, 16);
        let black = [0.0f32, 0.0, 0.0, 1.0];
        call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, view => P, &black => *const [f32; 4]; ());
        for (i, tint) in [[1.0f32, 0.0, 0.0, 1.0], [0.0, 1.0, 0.0, 1.0]]
            .iter()
            .enumerate()
        {
            let mut mapped = MappedSubresource {
                pData: null_mut(),
                RowPitch: 0,
                DepthPitch: 0,
            };
            assert_eq!(
                call!(gfx.context, CTX_MAP, cb => P, 0u32 => u32, MAP_WRITE_DISCARD => u32, 0u32 => u32, &mut mapped => *mut MappedSubresource; i32),
                0
            );
            std::ptr::copy_nonoverlapping(tint.as_ptr(), mapped.pData.cast::<f32>(), 4);
            call!(gfx.context, CTX_UNMAP, cb => P, 0u32 => u32; ());
            call!(gfx.context, CTX_DRAW, 6u32 => u32, (i * 6) as u32 => u32; ());
        }
        let pixels = gfx.read(texture, 16, 16, RGBA8, 4);
        assert_eq!(pixel(&pixels, 16, 3, 8), [255, 0, 0, 255], "left half");
        assert_eq!(pixel(&pixels, 16, 12, 8), [0, 255, 0, 255], "right half");

        // The getters return what was bound.
        let mut bound = null_mut();
        call!(gfx.context, CTX_VS_GET_CONSTANT_BUFFERS, 0u32 => u32, 1u32 => u32, &mut bound => *mut P; ());
        assert!(bound.is_null());
        let mut shader = null_mut();
        call!(gfx.context, CTX_PS_GET_SHADER, &mut shader => *mut P, null_mut::<P>() => *mut P, null_mut::<u32>() => *mut u32; ());
        assert_eq!(shader, ps);
        release(shader);
        let mut targets = [null_mut(); 2];
        let mut dsv = null_mut();
        call!(gfx.context, CTX_OM_GET_RENDER_TARGETS, 2u32 => u32, targets.as_mut_ptr() => *mut P, &mut dsv => *mut P; ());
        assert_eq!(targets, [view, null_mut()]);
        assert!(dsv.is_null());
        release(targets[0]);
        let mut count = 0u32;
        call!(gfx.context, CTX_RS_GET_VIEWPORTS, &mut count => *mut u32, null_mut::<Viewport>() => *mut Viewport; ());
        assert_eq!(count, 1);
        call!(gfx.context, CTX_CLEAR_STATE; ());
        call!(gfx.context, CTX_PS_GET_SHADER, &mut shader => *mut P, null_mut::<P>() => *mut P, null_mut::<u32>() => *mut u32; ());
        assert!(shader.is_null());
        for object in objects.into_iter().chain([ps, cb, view, texture]) {
            release(object);
        }
    }
}

/// A dynamic vertex buffer filled a draw at a time, as games stream
/// vertices: WRITE_DISCARD starts it again, WRITE_NO_OVERWRITE adds to it.
/// Each draw sees what was written before it, though the encoding thread
/// runs it later.
#[test]
fn draws_from_a_dynamic_buffer_filled_between_draws() {
    let gfx = Gfx::new();
    unsafe {
        let (texture, view) = gfx.target(16, 16, RGBA8);
        let red = [1.0f32, 0.0, 0.0, 1.0];
        let green = [0.0f32, 1.0, 0.0, 1.0];
        let blue = [0.0f32, 0.0, 1.0, 1.0];
        let objects = gfx.geometry(gfx.context, &quad(-1.0, 1.0, 1.0, -1.0, 0.5, red));
        let vb = gfx.buffer(
            &[0u8; 12 * size_of::<Vertex>()],
            BIND_VERTEX_BUFFER,
            USAGE_DYNAMIC,
            CPU_WRITE,
        );
        let stride = size_of::<Vertex>() as u32;
        let offset = 0u32;
        call!(gfx.context, CTX_IA_SET_VERTEX_BUFFERS, 0u32 => u32, 1u32 => u32, &vb => *const P, &stride => *const u32, &offset => *const u32; ());
        let ps = gfx.shader(DEV_CREATE_PIXEL_SHADER, &color_shader());
        call!(gfx.context, CTX_PS_SET_SHADER, ps => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &view => *const P, null_mut::<c_void>() => P; ());
        gfx.viewport(gfx.context, 16, 16);
        call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, view => P, &[0.0f32; 4] => *const [f32; 4]; ());
        let write = |ty: u32, at: usize, vertices: &[Vertex]| {
            let mut mapped = MappedSubresource {
                pData: null_mut(),
                RowPitch: 0,
                DepthPitch: 0,
            };
            assert_eq!(
                call!(gfx.context, CTX_MAP, vb => P, 0u32 => u32, ty => u32, 0u32 => u32, &mut mapped => *mut MappedSubresource; i32),
                0
            );
            let to = mapped.pData.cast::<Vertex>().add(at);
            std::ptr::copy_nonoverlapping(vertices.as_ptr(), to, vertices.len());
            call!(gfx.context, CTX_UNMAP, vb => P, 0u32 => u32; ());
        };
        // The whole target red, then its left half green after it.
        write(MAP_WRITE_DISCARD, 0, &quad(-1.0, 1.0, 1.0, -1.0, 0.5, red));
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        write(
            MAP_WRITE_NO_OVERWRITE,
            6,
            &quad(-1.0, 1.0, 0.0, -1.0, 0.5, green),
        );
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 6u32 => u32; ());
        // New memory for the top right in blue, leaving the draws before
        // with what they had.
        write(MAP_WRITE_DISCARD, 0, &quad(0.0, 1.0, 1.0, 0.0, 0.5, blue));
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        let pixels = gfx.read(texture, 16, 16, RGBA8, 4);
        assert_eq!(pixel(&pixels, 16, 3, 12), [0, 255, 0, 255], "bottom left");
        assert_eq!(pixel(&pixels, 16, 12, 12), [255, 0, 0, 255], "bottom right");
        assert_eq!(pixel(&pixels, 16, 12, 3), [0, 0, 255, 255], "top right");
        for object in objects.into_iter().chain([ps, vb, view, texture]) {
            release(object);
        }
    }
}

#[test]
fn passes_after_many_draws_keep_their_order() {
    // Enough draws that the commands go to the GPU part way through, before
    // the next pass, with a dynamic buffer renamed on both sides.
    let gfx = Gfx::new();
    unsafe {
        let (a, a_view) = gfx.target(8, 8, RGBA8);
        let (b, b_view) = gfx.target(8, 8, RGBA8);
        let red = [1.0f32, 0.0, 0.0, 1.0];
        let green = [0.0f32, 1.0, 0.0, 1.0];
        let blue = [0.0f32, 0.0, 1.0, 1.0];
        let objects = gfx.geometry(gfx.context, &quad(-1.0, 1.0, 1.0, -1.0, 0.5, red));
        let vb = gfx.buffer(
            &[0u8; 6 * size_of::<Vertex>()],
            BIND_VERTEX_BUFFER,
            USAGE_DYNAMIC,
            CPU_WRITE,
        );
        let stride = size_of::<Vertex>() as u32;
        let offset = 0u32;
        call!(gfx.context, CTX_IA_SET_VERTEX_BUFFERS, 0u32 => u32, 1u32 => u32, &vb => *const P, &stride => *const u32, &offset => *const u32; ());
        let ps = gfx.shader(DEV_CREATE_PIXEL_SHADER, &color_shader());
        call!(gfx.context, CTX_PS_SET_SHADER, ps => P, null::<P>() => *const P, 0u32 => u32; ());
        gfx.viewport(gfx.context, 8, 8);
        let write = |vertices: &[Vertex]| {
            let mut mapped = MappedSubresource {
                pData: null_mut(),
                RowPitch: 0,
                DepthPitch: 0,
            };
            assert_eq!(
                call!(gfx.context, CTX_MAP, vb => P, 0u32 => u32, MAP_WRITE_DISCARD => u32, 0u32 => u32, &mut mapped => *mut MappedSubresource; i32),
                0
            );
            std::ptr::copy_nonoverlapping(vertices.as_ptr(), mapped.pData.cast(), vertices.len());
            call!(gfx.context, CTX_UNMAP, vb => P, 0u32 => u32; ());
        };
        let target = |view: P| {
            call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &view => *const P, null_mut::<c_void>() => P; ());
        };
        // A red, many times over, then green on its left half.
        target(a_view);
        for _ in 0..300 {
            write(&quad(-1.0, 1.0, 1.0, -1.0, 0.5, red));
            call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        }
        write(&quad(-1.0, 1.0, 0.0, -1.0, 0.5, green));
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        // B blue, then A again with its right half blue.
        target(b_view);
        write(&quad(-1.0, 1.0, 1.0, -1.0, 0.5, blue));
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        target(a_view);
        write(&quad(0.0, 1.0, 1.0, 0.0, 0.5, blue));
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        let pixels = gfx.read(a, 8, 8, RGBA8, 4);
        assert_eq!(pixel(&pixels, 8, 2, 6), [0, 255, 0, 255], "A's bottom left");
        assert_eq!(
            pixel(&pixels, 8, 6, 6),
            [255, 0, 0, 255],
            "A's bottom right"
        );
        assert_eq!(pixel(&pixels, 8, 6, 2), [0, 0, 255, 255], "A's top right");
        let pixels = gfx.read(b, 8, 8, RGBA8, 4);
        assert_eq!(pixel(&pixels, 8, 2, 6), [0, 0, 255, 255], "B");
        for object in objects.into_iter().chain([ps, vb, a_view, a, b_view, b]) {
            release(object);
        }
    }
}

/// A geometry shader's draw that starts a pass after many draws, where the
/// commands go to the GPU, still draws.
#[test]
fn geometry_draws_after_many_draws_draw() {
    let gfx = Gfx::new();
    unsafe {
        let (a, a_view) = gfx.target(8, 8, RGBA8);
        let (b, b_view) = gfx.target(8, 8, RGBA8);
        gfx.viewport(gfx.context, 8, 8);
        let mut vertices = vec![Vertex {
            position: [9.0; 4],
            color: [0.0; 4],
        }];
        vertices.extend(quad(-1.0, 1.0, 1.0, -1.0, 0.5, [0.0, 0.0, 1.0, 1.0]));
        let mut objects = gfx.geometry_with(gfx.context, &vertices, &staged_vertex_shader());
        let indices: [u16; 6] = [0, 1, 2, 3, 4, 5];
        let ib = gfx.buffer(bytes_of(&indices), BIND_INDEX_BUFFER, USAGE_DEFAULT, 0);
        call!(gfx.context, CTX_IA_SET_INDEX_BUFFER, ib => P, R16_UINT => u32, 0u32 => u32; ());
        let ps = gfx.shader(DEV_CREATE_PIXEL_SHADER, &color_shader());
        call!(gfx.context, CTX_PS_SET_SHADER, ps => P, null::<P>() => *const P, 0u32 => u32; ());
        // Blue into A many times over.
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &a_view => *const P, null_mut::<c_void>() => P; ());
        for _ in 0..300 {
            call!(gfx.context, CTX_DRAW_INDEXED, 6u32 => u32, 0u32 => u32, 1i32 => i32; ());
        }
        // Then the first triangle in red into B, a few times, through the
        // geometry shader.
        let code = first_triangle_in_red();
        let gs = gfx.shader(DEV_CREATE_GEOMETRY_SHADER, code.as_bytes());
        call!(gfx.context, CTX_GS_SET_SHADER, gs => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &b_view => *const P, null_mut::<c_void>() => P; ());
        for _ in 0..3 {
            call!(gfx.context, CTX_DRAW_INDEXED, 6u32 => u32, 0u32 => u32, 1i32 => i32; ());
        }
        let pixels = gfx.read(a, 8, 8, RGBA8, 4);
        assert_eq!(pixel(&pixels, 8, 6, 6), [0, 0, 255, 255], "A");
        let pixels = gfx.read(b, 8, 8, RGBA8, 4);
        assert_eq!(
            pixel(&pixels, 8, 1, 1),
            [255, 0, 0, 255],
            "B's first triangle"
        );
        assert_eq!(pixel(&pixels, 8, 6, 6), [0, 0, 0, 0], "B's second");
        objects.extend([ib, gs, ps, a_view, a, b_view, b]);
        for object in objects {
            release(object);
        }
    }
}

#[test]
fn polled_readbacks_see_the_newest_copy() {
    const DO_NOT_WAIT: u32 = 0x100000;
    const WAS_STILL_DRAWING: i32 = 0x887A000A_u32 as i32;
    let gfx = Gfx::new();
    unsafe {
        let (texture, view) = gfx.target(8, 8, RGBA8);
        let staging = gfx.texture(tex_desc(8, 8, RGBA8, 0, USAGE_STAGING, CPU_READ), &[]);
        // Each copy, then maps that don't wait until one works, which must
        // see that copy and not the one before.
        for (i, color) in [
            [1.0f32, 0.0, 0.0, 1.0],
            [0.0, 1.0, 0.0, 1.0],
            [0.0, 0.0, 1.0, 1.0],
        ]
        .iter()
        .enumerate()
        {
            call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, view => P, color => *const [f32; 4]; ());
            call!(gfx.context, CTX_COPY_RESOURCE, staging => P, texture => P; ());
            let mut mapped = MappedSubresource {
                pData: null_mut(),
                RowPitch: 0,
                DepthPitch: 0,
            };
            let flags = if i == 2 { 0 } else { DO_NOT_WAIT };
            let start = std::time::Instant::now();
            loop {
                let result = call!(gfx.context, CTX_MAP, staging => P, 0u32 => u32, MAP_READ => u32, flags => u32, &mut mapped => *mut MappedSubresource; i32);
                if result == 0 {
                    break;
                }
                assert_eq!(result, WAS_STILL_DRAWING);
                assert!(start.elapsed().as_secs() < 5, "the copy never finished");
            }
            let first = std::slice::from_raw_parts(mapped.pData.cast::<u8>(), 4);
            let want: Vec<u8> = color.iter().map(|c| (c * 255.0) as u8).collect();
            assert_eq!(first, &want[..], "copy {i}");
            call!(gfx.context, CTX_UNMAP, staging => P, 0u32 => u32; ());
        }
        for object in [staging, view, texture] {
            release(object);
        }
    }
}

#[test]
fn indexed_draws_depth_test_blend_and_scissor() {
    let gfx = Gfx::new();
    unsafe {
        let (texture, view) = gfx.target(16, 16, RGBA8);
        let depth = gfx.texture(
            tex_desc(
                16,
                16,
                D24_UNORM_S8_UINT,
                BIND_DEPTH_STENCIL,
                USAGE_DEFAULT,
                0,
            ),
            &[],
        );
        let mut dsv = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_DSV, depth => P, null::<c_void>() => *const c_void, &mut dsv => *mut P; i32),
            0
        );
        // A near green quad on the left, then a far red one over everything.
        let near = quad(-1.0, 1.0, 0.0, -1.0, 0.2, [0.0, 1.0, 0.0, 1.0]);
        let far = quad(-1.0, 1.0, 1.0, -1.0, 0.8, [1.0, 0.0, 0.0, 1.0]);
        let corners = |q: &[Vertex]| [q[0], q[1], q[2], q[5]];
        let vertices: Vec<Vertex> = [corners(&near), corners(&far)].concat();
        let objects = gfx.geometry(gfx.context, &vertices);
        let indices: [u16; 12] = [0, 1, 2, 2, 1, 3, 0, 1, 2, 2, 1, 3];
        let ib = gfx.buffer(bytes_of(&indices), BIND_INDEX_BUFFER, USAGE_DEFAULT, 0);
        call!(gfx.context, CTX_IA_SET_INDEX_BUFFER, ib => P, R16_UINT => u32, 0u32 => u32; ());
        let ps = gfx.shader(DEV_CREATE_PIXEL_SHADER, &tint_shader());
        let cb = gfx.buffer(
            bytes_of(&[1.0f32; 4]),
            BIND_CONSTANT_BUFFER,
            USAGE_DEFAULT,
            0,
        );
        call!(gfx.context, CTX_PS_SET_SHADER, ps => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_PS_SET_CONSTANT_BUFFERS, 0u32 => u32, 1u32 => u32, &cb => *const P; ());
        let rs_desc = RasterizerDesc {
            FillMode: 3,
            CullMode: 1,
            DepthClipEnable: 1,
            ScissorEnable: 1,
            ..RasterizerDesc::default()
        };
        let mut rs = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_RASTERIZER_STATE, &rs_desc => *const RasterizerDesc, &mut rs => *mut P; i32),
            0
        );
        call!(gfx.context, CTX_RS_SET_STATE, rs => P; ());
        // Leave the bottom row of pixels out.
        let scissor = Rect {
            left: 0,
            top: 0,
            right: 16,
            bottom: 15,
        };
        call!(gfx.context, CTX_RS_SET_SCISSOR_RECTS, 1u32 => u32, &scissor => *const Rect; ());
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &view => *const P, dsv => P; ());
        gfx.viewport(gfx.context, 16, 16);
        let blue = [0.0f32, 0.0, 1.0, 1.0];
        call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, view => P, &blue => *const [f32; 4]; ());
        call!(gfx.context, CTX_CLEAR_DEPTH_STENCIL_VIEW, dsv => P, 1u32 => u32, 1.0f32 => f32, 0u8 => u8; ());
        call!(gfx.context, CTX_DRAW_INDEXED, 6u32 => u32, 0u32 => u32, 0i32 => i32; ());
        call!(gfx.context, CTX_DRAW_INDEXED, 6u32 => u32, 6u32 => u32, 4i32 => i32; ());
        let pixels = gfx.read(texture, 16, 16, RGBA8, 4);
        assert_eq!(
            pixel(&pixels, 16, 4, 8),
            [0, 255, 0, 255],
            "the near quad stays in front"
        );
        assert_eq!(
            pixel(&pixels, 16, 12, 8),
            [255, 0, 0, 255],
            "the far quad fills the rest"
        );
        assert_eq!(
            pixel(&pixels, 16, 12, 15),
            [0, 0, 255, 255],
            "the scissor keeps the clear"
        );

        // Additive blending adds red to the green.
        let mut blend_desc = BlendDesc::default();
        blend_desc.RenderTarget[0] = RenderTargetBlendDesc {
            BlendEnable: 1,
            SrcBlend: 2,
            DestBlend: 2,
            BlendOp: 1,
            SrcBlendAlpha: 2,
            DestBlendAlpha: 2,
            BlendOpAlpha: 1,
            RenderTargetWriteMask: 0xf,
        };
        let mut blend = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_BLEND_STATE, &blend_desc => *const BlendDesc, &mut blend => *mut P; i32),
            0
        );
        let ds_desc = DepthStencilDesc {
            DepthEnable: 0,
            DepthWriteMask: 0,
            DepthFunc: 8,
            ..DepthStencilDesc::default()
        };
        let mut ds = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_DEPTH_STENCIL_STATE, &ds_desc => *const DepthStencilDesc, &mut ds => *mut P; i32),
            0
        );
        call!(gfx.context, CTX_OM_SET_BLEND_STATE, blend => P, null::<[f32; 4]>() => *const [f32; 4], u32::MAX => u32; ());
        call!(gfx.context, CTX_OM_SET_DEPTH_STENCIL_STATE, ds => P, 0u32 => u32; ());
        call!(gfx.context, CTX_DRAW_INDEXED, 6u32 => u32, 6u32 => u32, 4i32 => i32; ());
        let pixels = gfx.read(texture, 16, 16, RGBA8, 4);
        assert_eq!(pixel(&pixels, 16, 4, 8), [255, 255, 0, 255]);
        for object in objects
            .into_iter()
            .chain([ib, ps, cb, rs, blend, ds, dsv, depth, view, texture])
        {
            release(object);
        }
    }
}

/// Scaleform's text: 20-byte vertices of a color, a texture coordinate and
/// an "SV_Position" that's a plain input, at a buffer offset that isn't a
/// multiple of the stride, drawing glyph coverage from an R8 atlas.
#[test]
fn draws_text_vertices_from_an_r8_atlas() {
    let gfx = Gfx::new();
    unsafe {
        let (texture, view) = gfx.target(16, 16, RGBA8);
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &view => *const P, null_mut::<c_void>() => P; ());
        gfx.viewport(gfx.context, 16, 16);
        let black = [0.0f32, 0.0, 0.0, 1.0];
        call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, view => P, &black => *const [f32; 4]; ());
        let vs_code = "vertex vs_text\nCOLOR 0 0\nTEXCOORD 0 1\nSV_Position 0 2\n---\n\
             #include <metal_stdlib>\nusing namespace metal;\n\
             struct Out { float4 position [[position]]; float4 uv [[user(TEXCOORD0)]]; float4 color [[user(COLOR0)]]; };\n\
             struct In { float4 color [[attribute(0)]]; float4 uv [[attribute(1)]]; float4 position [[attribute(2)]]; };\n\
             vertex Out vs_text(In input [[stage_in]]) { Out o; o.position = input.position; o.uv = input.uv; o.color = input.color; return o; }\n"
            .as_bytes()
            .to_vec();
        let ps_code = "pixel ps_text\n---\n#include <metal_stdlib>\nusing namespace metal;\n\
             struct Out { float4 position [[position]]; float4 uv [[user(TEXCOORD0)]]; float4 color [[user(COLOR0)]]; };\n\
             fragment float4 ps_text(Out input [[stage_in]], texture2d<float> atlas [[texture(0)]], sampler s [[sampler(0)]]) {\n\
             return float4(input.color.rgb, atlas.sample(s, input.uv.xy).r * input.color.a); }\n"
            .as_bytes()
            .to_vec();
        let vs = gfx.shader(DEV_CREATE_VERTEX_SHADER, &vs_code);
        let ps = gfx.shader(DEV_CREATE_PIXEL_SHADER, &ps_code);
        let element = |name: &std::ffi::CStr, format: u32, offset: u32| InputElementDesc {
            SemanticName: name.as_ptr(),
            SemanticIndex: 0,
            Format: format,
            InputSlot: 0,
            AlignedByteOffset: offset,
            InputSlotClass: 0,
            InstanceDataStepRate: 0,
        };
        let elements = [
            element(c"COLOR", RGBA8, 0),
            element(c"TEXCOORD", R32G32_FLOAT, 4),
            element(c"SV_POSITION", R32G32_FLOAT, 12),
        ];
        let mut layout = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_INPUT_LAYOUT, elements.as_ptr() => *const InputElementDesc, 3u32 => u32,
                vs_code.as_ptr() => *const u8, vs_code.len() => usize, &mut layout => *mut P; i32),
            0
        );
        // 16 bytes of something else first, then the left half's quad,
        // whose texture coordinate is inside the atlas's covered texel.
        let mut bytes = vec![0xc6u8; 16];
        for (x, y) in [(-1.0f32, 1.0f32), (0.0, 1.0), (-1.0, -1.0), (0.0, -1.0)] {
            bytes.extend_from_slice(&[255, 255, 255, 255]);
            for f in [0.25f32, 0.5, x, y] {
                bytes.extend_from_slice(&f.to_le_bytes());
            }
        }
        let vb = gfx.buffer(&bytes, BIND_VERTEX_BUFFER, USAGE_DEFAULT, 0);
        let indices: [u16; 6] = [0, 1, 2, 2, 1, 3];
        let ib = gfx.buffer(bytes_of(&indices), BIND_INDEX_BUFFER, USAGE_DEFAULT, 0);
        // A 2x1 atlas: covered on the left, empty on the right.
        let atlas_bytes = [255u8, 0];
        let init = SubresourceData {
            pSysMem: atlas_bytes.as_ptr().cast(),
            SysMemPitch: 2,
            SysMemSlicePitch: 0,
        };
        let atlas = gfx.texture(
            tex_desc(2, 1, R8_UNORM, BIND_SHADER_RESOURCE, USAGE_DEFAULT, 0),
            &[init],
        );
        let mut srv = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_SRV, atlas => P, null::<c_void>() => *const c_void, &mut srv => *mut P; i32),
            0
        );
        let (stride, offset) = (20u32, 16u32);
        call!(gfx.context, CTX_VS_SET_SHADER, vs => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_PS_SET_SHADER, ps => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_PS_SET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &srv => *const P; ());
        call!(gfx.context, CTX_IA_SET_INPUT_LAYOUT, layout => P; ());
        call!(gfx.context, CTX_IA_SET_VERTEX_BUFFERS, 0u32 => u32, 1u32 => u32, &vb => *const P, &stride => *const u32, &offset => *const u32; ());
        call!(gfx.context, CTX_IA_SET_INDEX_BUFFER, ib => P, R16_UINT => u32, 0u32 => u32; ());
        call!(gfx.context, CTX_IA_SET_PRIMITIVE_TOPOLOGY, TRIANGLE_LIST => u32; ());
        call!(gfx.context, CTX_DRAW_INDEXED, 6u32 => u32, 0u32 => u32, 0i32 => i32; ());
        let pixels = gfx.read(texture, 16, 16, RGBA8, 4);
        assert_eq!(
            pixel(&pixels, 16, 4, 8),
            [255, 255, 255, 255],
            "the glyph's quad"
        );
        assert_eq!(pixel(&pixels, 16, 12, 8), [0, 0, 0, 255], "beside it");
        for object in [srv, atlas, ib, vb, layout, ps, vs, view, texture] {
            release(object);
        }
    }
}

/// Scaleform clips with the stencil: it zeroes the stencil under the clip's
/// bounds, adds one where the clip's shape is, then draws where the stencil
/// is at least one, all without clearing the stencil first.
#[test]
fn stencil_masks_clip_drawing() {
    let gfx = Gfx::new();
    unsafe {
        let (texture, view) = gfx.target(16, 16, RGBA8);
        let depth = gfx.texture(
            tex_desc(
                16,
                16,
                D24_UNORM_S8_UINT,
                BIND_DEPTH_STENCIL,
                USAGE_DEFAULT,
                0,
            ),
            &[],
        );
        let mut dsv = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_DSV, depth => P, null::<c_void>() => *const c_void, &mut dsv => *mut P; i32),
            0
        );
        let red = [1.0, 0.0, 0.0, 1.0];
        let vertices: Vec<Vertex> = [
            quad(-1.0, 1.0, 1.0, -1.0, 0.0, red),
            quad(-1.0, 1.0, 0.0, -1.0, 0.0, red),
        ]
        .concat();
        let objects = gfx.geometry(gfx.context, &vertices);
        let ps = gfx.shader(DEV_CREATE_PIXEL_SHADER, &color_shader());
        call!(gfx.context, CTX_PS_SET_SHADER, ps => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &view => *const P, dsv => P; ());
        gfx.viewport(gfx.context, 16, 16);
        let blue = [0.0f32, 0.0, 1.0, 1.0];
        call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, view => P, &blue => *const [f32; 4]; ());
        // Leftovers in the stencil, which the masks must not depend on.
        call!(gfx.context, CTX_CLEAR_DEPTH_STENCIL_VIEW, dsv => P, 3u32 => u32, 1.0f32 => f32, 0x55u8 => u8; ());
        let state = |func: u32, pass: u32| {
            let face = StencilOpDesc {
                StencilFailOp: 1,
                StencilDepthFailOp: 1,
                StencilPassOp: pass,
                StencilFunc: func,
            };
            let desc = DepthStencilDesc {
                DepthEnable: 0,
                DepthWriteMask: 0,
                DepthFunc: 8,
                StencilEnable: 1,
                StencilReadMask: 0xff,
                StencilWriteMask: 0xff,
                FrontFace: face,
                BackFace: face,
            };
            let mut ds = null_mut();
            assert_eq!(
                call!(gfx.device, DEV_CREATE_DEPTH_STENCIL_STATE, &desc => *const DepthStencilDesc, &mut ds => *mut P; i32),
                0
            );
            ds
        };
        // Masks write no color.
        let mut blend_desc = BlendDesc::default();
        blend_desc.RenderTarget[0] = RenderTargetBlendDesc {
            SrcBlend: 2,
            DestBlend: 1,
            BlendOp: 1,
            SrcBlendAlpha: 2,
            DestBlendAlpha: 1,
            BlendOpAlpha: 1,
            ..RenderTargetBlendDesc::default()
        };
        let mut no_color = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_BLEND_STATE, &blend_desc => *const BlendDesc, &mut no_color => *mut P; i32),
            0
        );
        let (zero, increment, inside) = (state(8, 3), state(3, 7), state(4, 1));
        call!(gfx.context, CTX_OM_SET_BLEND_STATE, no_color => P, null::<[f32; 4]>() => *const [f32; 4], u32::MAX => u32; ());
        call!(gfx.context, CTX_OM_SET_DEPTH_STENCIL_STATE, zero => P, 0u32 => u32; ());
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        call!(gfx.context, CTX_OM_SET_DEPTH_STENCIL_STATE, increment => P, 0u32 => u32; ());
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 6u32 => u32; ());
        call!(gfx.context, CTX_OM_SET_BLEND_STATE, null_mut::<c_void>() => P, null::<[f32; 4]>() => *const [f32; 4], u32::MAX => u32; ());
        call!(gfx.context, CTX_OM_SET_DEPTH_STENCIL_STATE, inside => P, 1u32 => u32; ());
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        let pixels = gfx.read(texture, 16, 16, RGBA8, 4);
        assert_eq!(
            pixel(&pixels, 16, 4, 8),
            [255, 0, 0, 255],
            "inside the mask"
        );
        assert_eq!(
            pixel(&pixels, 16, 12, 8),
            [0, 0, 255, 255],
            "outside the mask"
        );
        for object in objects.into_iter().chain([
            ps, no_color, zero, increment, inside, dsv, depth, view, texture,
        ]) {
            release(object);
        }
    }
}

#[test]
fn samples_textures_and_makes_mipmaps() {
    let gfx = Gfx::new();
    unsafe {
        // A 4x4 texture: left half red, right half blue, with 3 mip levels.
        let mut data = [0u8; 4 * 4 * 4];
        for y in 0..4 {
            for x in 0..4 {
                let color = if x < 2 {
                    [255, 0, 0, 255]
                } else {
                    [0, 0, 255, 255]
                };
                data[(y * 4 + x) * 4..(y * 4 + x) * 4 + 4].copy_from_slice(&color);
            }
        }
        let mut desc = tex_desc(
            4,
            4,
            RGBA8,
            BIND_SHADER_RESOURCE | BIND_RENDER_TARGET,
            USAGE_DEFAULT,
            0,
        );
        desc.MipLevels = 0;
        desc.MiscFlags = 1;
        let init: Vec<SubresourceData> = (0..3)
            .map(|_| SubresourceData {
                pSysMem: data.as_ptr().cast(),
                SysMemPitch: 16,
                SysMemSlicePitch: 0,
            })
            .collect();
        let image = gfx.texture(desc, &init);
        let mut got = Texture2DDesc::default();
        call!(image, RESOURCE_GET_DESC, &mut got => *mut Texture2DDesc; ());
        assert_eq!(got.MipLevels, 3);
        let mut srv = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_SRV, image => P, null::<c_void>() => *const c_void, &mut srv => *mut P; i32),
            0
        );
        let mut resource = null_mut();
        call!(srv, VIEW_GET_RESOURCE, &mut resource => *mut P; ());
        assert_eq!(resource, image);
        release(resource);
        call!(gfx.context, CTX_GENERATE_MIPS, srv => P; ());
        let smallest = gfx.read_sub(image, 2, 1, 1, RGBA8, 4, 3);
        assert!(
            (smallest[0] as i32 - 128).abs() <= 2 && (smallest[2] as i32 - 128).abs() <= 2,
            "{smallest:?}"
        );

        let sampler_desc = SamplerDesc {
            Filter: 0,
            AddressU: 3,
            AddressV: 3,
            AddressW: 3,
            MaxAnisotropy: 1,
            ComparisonFunc: 1,
            MaxLOD: 0.0,
            ..SamplerDesc::default()
        };
        let mut sampler = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_SAMPLER_STATE, &sampler_desc => *const SamplerDesc, &mut sampler => *mut P; i32),
            0
        );
        let (texture, view) = gfx.target(8, 8, RGBA8);
        // Each quad samples the texture at the coordinate in its color.
        let mut vertices = quad(-1.0, 1.0, 0.0, -1.0, 0.0, [0.1, 0.5, 0.0, 1.0]);
        vertices.extend(quad(0.0, 1.0, 1.0, -1.0, 0.0, [0.9, 0.5, 0.0, 1.0]));
        let objects = gfx.geometry(gfx.context, &vertices);
        let ps = gfx.shader(DEV_CREATE_PIXEL_SHADER, &texture_shader());
        call!(gfx.context, CTX_PS_SET_SHADER, ps => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_PS_SET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &srv => *const P; ());
        call!(gfx.context, CTX_PS_SET_SAMPLERS, 0u32 => u32, 1u32 => u32, &sampler => *const P; ());
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &view => *const P, null_mut::<c_void>() => P; ());
        gfx.viewport(gfx.context, 8, 8);
        call!(gfx.context, CTX_DRAW, 12u32 => u32, 0u32 => u32; ());
        let pixels = gfx.read(texture, 8, 8, RGBA8, 4);
        assert_eq!(pixel(&pixels, 8, 1, 4), [255, 0, 0, 255]);
        assert_eq!(pixel(&pixels, 8, 6, 4), [0, 0, 255, 255]);
        for object in objects
            .into_iter()
            .chain([ps, sampler, srv, view, texture, image])
        {
            release(object);
        }
    }
}

#[test]
fn samplers_add_their_mip_bias() {
    // Metal's samplers have a bias from macOS 26. Before that it's ignored,
    // even where Metal already answers to setLodBias:.
    #[repr(C)]
    struct Version(isize, isize, isize);
    let has_bias: bool = unsafe {
        let info: Id = send!(objc::class("NSProcessInfo"), "processInfo");
        send!(info, "isOperatingSystemAtLeastVersion:", Version(26, 0, 0) => Version; bool)
    };
    if !has_bias {
        return;
    }
    let gfx = Gfx::new();
    unsafe {
        // A 4x4 texture whose mips are red, green and blue.
        let colors = [[255u8, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]];
        let mips: Vec<Vec<[u8; 4]>> = (0..3).map(|i| vec![colors[i]; 16 >> (2 * i)]).collect();
        let init: Vec<SubresourceData> = mips
            .iter()
            .enumerate()
            .map(|(i, data)| SubresourceData {
                pSysMem: data.as_ptr().cast(),
                SysMemPitch: (16 >> i) as u32,
                SysMemSlicePitch: 0,
            })
            .collect();
        let mut desc = tex_desc(4, 4, RGBA8, BIND_SHADER_RESOURCE, USAGE_DEFAULT, 0);
        desc.MipLevels = 3;
        let image = gfx.texture(desc, &init);
        let srv = srv_of(&gfx, image, None);
        // Samples a texel for each pixel of a 4x4 target, so mip 0 without
        // the bias.
        let shader = format!(
            "pixel ps_biased\n---\n{COMMON}\
             fragment float4 ps_biased(Out input [[stage_in]], texture2d<float> image [[texture(0)]], sampler s [[sampler(0)]]) {{\n\
             return image.sample(s, input.position.xy / 4.0); }}\n"
        );
        let ps = gfx.shader(DEV_CREATE_PIXEL_SHADER, shader.as_bytes());
        let (texture, view) = gfx.target(4, 4, RGBA8);
        let objects = gfx.geometry(gfx.context, &quad(-1.0, 1.0, 1.0, -1.0, 0.0, [1.0; 4]));
        call!(gfx.context, CTX_PS_SET_SHADER, ps => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_PS_SET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &srv => *const P; ());
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &view => *const P, null_mut::<c_void>() => P; ());
        gfx.viewport(gfx.context, 4, 4);
        for (bias, color) in [(0.0, colors[0]), (1.0, colors[1])] {
            let sampler_desc = SamplerDesc {
                Filter: 0,
                AddressU: 3,
                AddressV: 3,
                AddressW: 3,
                MipLODBias: bias,
                MaxAnisotropy: 1,
                ComparisonFunc: 1,
                MaxLOD: f32::MAX,
                ..SamplerDesc::default()
            };
            let mut sampler = null_mut();
            assert_eq!(
                call!(gfx.device, DEV_CREATE_SAMPLER_STATE, &sampler_desc => *const SamplerDesc, &mut sampler => *mut P; i32),
                0
            );
            call!(gfx.context, CTX_PS_SET_SAMPLERS, 0u32 => u32, 1u32 => u32, &sampler => *const P; ());
            call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
            let pixels = gfx.read(texture, 4, 4, RGBA8, 4);
            assert_eq!(pixel(&pixels, 4, 1, 1), color, "bias {bias}");
            release(sampler);
        }
        for object in objects.into_iter().chain([ps, srv, view, texture, image]) {
            release(object);
        }
    }
}

#[test]
fn predication_turns_off_draws_and_clears() {
    let gfx = Gfx::new();
    unsafe {
        let (texture, view) = gfx.target(8, 8, RGBA8);
        let objects = gfx.geometry(gfx.context, &quad(-1.0, 1.0, 1.0, -1.0, 0.0, [1.0; 4]));
        let ps = gfx.shader(DEV_CREATE_PIXEL_SHADER, &color_shader());
        call!(gfx.context, CTX_PS_SET_SHADER, ps => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &view => *const P, null_mut::<c_void>() => P; ());
        gfx.viewport(gfx.context, 8, 8);
        let predicate = || {
            let desc = [5u32, 0];
            let mut query = null_mut();
            assert_eq!(
                call!(gfx.device, DEV_CREATE_PREDICATE, &desc => *const [u32; 2], &mut query => *mut P; i32),
                0
            );
            query
        };
        let clear = |color: [f32; 4]| {
            call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, view => P, &color => *const [f32; 4]; ());
        };
        // Copies are predicated too, so this reads with predication off.
        let read = || {
            call!(gfx.context, CTX_SET_PREDICATION, null_mut::<c_void>() => P, 0i32 => i32; ());
            pixel(&gfx.read(texture, 8, 8, RGBA8, 4), 8, 4, 4)
        };
        let predicated = |predicate: P, value: i32| {
            call!(gfx.context, CTX_SET_PREDICATION, predicate => P, value => i32; ());
        };
        let (red, green, blue) = (
            [1.0, 0.0, 0.0, 1.0],
            [0.0, 1.0, 0.0, 1.0],
            [0.0, 0.0, 1.0, 1.0],
        );
        // Nothing drawn, so this one's answer is false.
        let nothing = predicate();
        call!(gfx.context, CTX_BEGIN, nothing => P; ());
        call!(gfx.context, CTX_END, nothing => P; ());
        // A white quad drawn, so true.
        let drawn = predicate();
        call!(gfx.context, CTX_BEGIN, drawn => P; ());
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        call!(gfx.context, CTX_END, drawn => P; ());
        clear(blue);

        // Calls are turned off while the answer is the value given.
        predicated(nothing, 0);
        clear(red);
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        assert_eq!(read(), [0, 0, 255, 255], "a false predicate set with false");
        predicated(drawn, 1);
        clear(red);
        assert_eq!(read(), [0, 0, 255, 255], "a true predicate set with true");
        predicated(nothing, 1);
        clear(green);
        assert_eq!(read(), [0, 255, 0, 255], "a false predicate set with true");
        predicated(drawn, 0);
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        assert_eq!(read(), [255; 4], "a true predicate set with false");
        clear(red);
        assert_eq!(read(), [255, 0, 0, 255], "no predicate");
        for object in objects
            .into_iter()
            .chain([nothing, drawn, ps, view, texture])
        {
            release(object);
        }
    }
}

#[test]
fn queries_answer_after_the_gpu_finishes() {
    let gfx = Gfx::new();
    unsafe {
        let (texture, view) = gfx.target(8, 8, RGBA8);
        let objects = gfx.geometry(gfx.context, &quad(-1.0, 1.0, 0.0, 0.0, 0.0, [1.0; 4]));
        let ps = gfx.shader(DEV_CREATE_PIXEL_SHADER, &tint_shader());
        let cb = gfx.buffer(
            bytes_of(&[1.0f32; 4]),
            BIND_CONSTANT_BUFFER,
            USAGE_DEFAULT,
            0,
        );
        call!(gfx.context, CTX_PS_SET_SHADER, ps => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_PS_SET_CONSTANT_BUFFERS, 0u32 => u32, 1u32 => u32, &cb => *const P; ());
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &view => *const P, null_mut::<c_void>() => P; ());
        gfx.viewport(gfx.context, 8, 8);

        let make = |ty: u32| {
            let desc = [ty, 0u32];
            let mut query = null_mut();
            assert_eq!(
                call!(gfx.device, DEV_CREATE_QUERY, &desc => *const [u32; 2], &mut query => *mut P; i32),
                0
            );
            query
        };
        let occlusion = make(1);
        let event = make(0);
        call!(gfx.context, CTX_BEGIN, occlusion => P; ());
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        call!(gfx.context, CTX_END, occlusion => P; ());
        call!(gfx.context, CTX_END, event => P; ());
        let mut done = 0u32;
        let mut tries = 0;
        while call!(gfx.context, CTX_GET_DATA, event => P, (&mut done as *mut u32).cast::<c_void>() => P, 4u32 => u32, 0u32 => u32; i32)
            != 0
        {
            tries += 1;
            assert!(tries < 100_000, "the event never finished");
            std::thread::yield_now();
        }
        assert_eq!(done, 1);
        let mut samples = 0u64;
        while call!(gfx.context, CTX_GET_DATA, occlusion => P, (&mut samples as *mut u64).cast::<c_void>() => P, 8u32 => u32, 0u32 => u32; i32)
            != 0
        {
            std::thread::yield_now();
        }
        // The quad covers a quarter of the 64 pixels.
        assert_eq!(samples, 16);
        call!(gfx.context, CTX_FLUSH; ());
        for object in objects
            .into_iter()
            .chain([occlusion, event, ps, cb, view, texture])
        {
            release(object);
        }
    }
}

/// Queries a command list ends answer however often the list runs.
#[test]
fn queries_in_command_lists_answer() {
    let gfx = Gfx::new();
    unsafe {
        let mut deferred = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_DEFERRED_CONTEXT, 0u32 => u32, &mut deferred => *mut P; i32),
            0
        );
        let desc = [0u32, 0u32];
        let mut event = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_QUERY, &desc => *const [u32; 2], &mut event => *mut P; i32),
            0
        );
        call!(deferred, CTX_END, event => P; ());
        let mut list = null_mut();
        assert_eq!(
            call!(deferred, CTX_FINISH_COMMAND_LIST, 0i32 => i32, &mut list => *mut P; i32),
            0
        );
        let answers = || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let mut done = 0u32;
            while call!(gfx.context, CTX_GET_DATA, event => P, (&mut done as *mut u32).cast::<c_void>() => P, 4u32 => u32, 0u32 => u32; i32)
                != 0
            {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the event never finished"
                );
                std::thread::yield_now();
            }
            assert_eq!(done, 1);
        };
        for _ in 0..2 {
            call!(gfx.context, CTX_EXECUTE_COMMAND_LIST, list => P, 0i32 => i32; ());
            answers();
        }
        // And again from the immediate context.
        call!(gfx.context, CTX_END, event => P; ());
        answers();
        for object in [list, event, deferred] {
            release(object);
        }
    }
}

#[test]
fn deferred_contexts_replay_their_commands() {
    let gfx = Gfx::new();
    unsafe {
        let mut deferred = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_DEFERRED_CONTEXT, 0u32 => u32, &mut deferred => *mut P; i32),
            0
        );
        assert_eq!(call!(deferred, CTX_GET_TYPE; u32), 1);
        let (texture, view) = gfx.target(8, 8, RGBA8);
        let objects = gfx.geometry(deferred, &quad(-1.0, 1.0, 0.0, -1.0, 0.0, [1.0; 4]));
        let ps = gfx.shader(DEV_CREATE_PIXEL_SHADER, &tint_shader());
        let cb = gfx.buffer(&[0u8; 16], BIND_CONSTANT_BUFFER, USAGE_DYNAMIC, CPU_WRITE);
        call!(deferred, CTX_PS_SET_SHADER, ps => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(deferred, CTX_PS_SET_CONSTANT_BUFFERS, 0u32 => u32, 1u32 => u32, &cb => *const P; ());
        call!(deferred, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &view => *const P, null_mut::<c_void>() => P; ());
        gfx.viewport(deferred, 8, 8);
        let black = [0.0f32, 0.0, 0.0, 1.0];
        call!(deferred, CTX_CLEAR_RENDER_TARGET_VIEW, view => P, &black => *const [f32; 4]; ());
        let mut mapped = MappedSubresource {
            pData: null_mut(),
            RowPitch: 0,
            DepthPitch: 0,
        };
        assert_eq!(
            call!(deferred, CTX_MAP, cb => P, 0u32 => u32, MAP_WRITE_DISCARD => u32, 0u32 => u32, &mut mapped => *mut MappedSubresource; i32),
            0
        );
        std::ptr::copy_nonoverlapping(
            [0.0f32, 0.0, 1.0, 1.0].as_ptr(),
            mapped.pData.cast::<f32>(),
            4,
        );
        call!(deferred, CTX_UNMAP, cb => P, 0u32 => u32; ());
        call!(deferred, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        let mut list = null_mut();
        assert_eq!(
            call!(deferred, CTX_FINISH_COMMAND_LIST, 0i32 => i32, &mut list => *mut P; i32),
            0
        );
        // Nothing happened yet.
        let pixels = gfx.read(texture, 8, 8, RGBA8, 4);
        assert_eq!(pixel(&pixels, 8, 2, 2), [0, 0, 0, 0]);
        call!(gfx.context, CTX_EXECUTE_COMMAND_LIST, list => P, 0i32 => i32; ());
        let pixels = gfx.read(texture, 8, 8, RGBA8, 4);
        assert_eq!(pixel(&pixels, 8, 2, 2), [0, 0, 255, 255]);
        assert_eq!(pixel(&pixels, 8, 6, 2), [0, 0, 0, 255]);
        // Running it again draws again.
        call!(gfx.context, CTX_EXECUTE_COMMAND_LIST, list => P, 0i32 => i32; ());
        // Without keeping the context's state, it ends with none bound.
        let mut targets = [null_mut(); 1];
        let mut dsv = null_mut();
        call!(gfx.context, CTX_OM_GET_RENDER_TARGETS, 1u32 => u32, targets.as_mut_ptr() => *mut P, &mut dsv => *mut P; ());
        assert!(targets[0].is_null() && dsv.is_null());
        for object in objects
            .into_iter()
            .chain([list, ps, cb, view, texture, deferred])
        {
            release(object);
        }
    }
}

/// A deferred UpdateSubresource with a box reads its source from the
/// pointer given, as Direct3D does when the driver has command lists.
#[test]
fn deferred_updates_read_from_the_source_given() {
    let gfx = Gfx::new();
    unsafe {
        let mut deferred = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_DEFERRED_CONTEXT, 0u32 => u32, &mut deferred => *mut P; i32),
            0
        );
        let buffer = gfx.buffer(&[0u8; 16], BIND_VERTEX_BUFFER, USAGE_DEFAULT, 0);
        let patch = [1u8, 2, 3, 4];
        let region = Box3 {
            left: 8,
            top: 0,
            front: 0,
            right: 12,
            bottom: 1,
            back: 1,
        };
        call!(deferred, CTX_UPDATE_SUBRESOURCE, buffer => P, 0u32 => u32, &region => *const Box3, patch.as_ptr() => *const u8, 0u32 => u32, 0u32 => u32; ());
        let mut list = null_mut();
        assert_eq!(
            call!(deferred, CTX_FINISH_COMMAND_LIST, 0i32 => i32, &mut list => *mut P; i32),
            0
        );
        call!(gfx.context, CTX_EXECUTE_COMMAND_LIST, list => P, 0i32 => i32; ());
        let staging = gfx.buffer(&[0u8; 16], 0, USAGE_STAGING, CPU_READ);
        call!(gfx.context, CTX_COPY_RESOURCE, staging => P, buffer => P; ());
        let mut mapped = MappedSubresource {
            pData: null_mut(),
            RowPitch: 0,
            DepthPitch: 0,
        };
        assert_eq!(
            call!(gfx.context, CTX_MAP, staging => P, 0u32 => u32, MAP_READ => u32, 0u32 => u32, &mut mapped => *mut MappedSubresource; i32),
            0
        );
        let read = std::slice::from_raw_parts(mapped.pData.cast::<u8>(), 16);
        assert_eq!(read, &[0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4, 0, 0, 0, 0]);
        call!(gfx.context, CTX_UNMAP, staging => P, 0u32 => u32; ());
        for object in [staging, list, buffer, deferred] {
            release(object);
        }
    }
}

/// A command list's copy into a staging buffer is there for a map after
/// the list, whether the map waits or polls.
#[test]
fn maps_see_what_a_command_list_copied() {
    const DO_NOT_WAIT: u32 = 0x100000;
    const WAS_STILL_DRAWING: i32 = 0x887A000A_u32 as i32;
    let gfx = Gfx::new();
    unsafe {
        let mut deferred = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_DEFERRED_CONTEXT, 0u32 => u32, &mut deferred => *mut P; i32),
            0
        );
        let staging = gfx.buffer(&[0u8; 8], 0, USAGE_STAGING, CPU_READ);
        for (round, flags) in [(1u8, 0u32), (2, DO_NOT_WAIT)] {
            let source = gfx.buffer(&[round; 8], BIND_VERTEX_BUFFER, USAGE_DEFAULT, 0);
            call!(deferred, CTX_COPY_RESOURCE, staging => P, source => P; ());
            let mut list = null_mut();
            assert_eq!(
                call!(deferred, CTX_FINISH_COMMAND_LIST, 0i32 => i32, &mut list => *mut P; i32),
                0
            );
            call!(gfx.context, CTX_EXECUTE_COMMAND_LIST, list => P, 0i32 => i32; ());
            let mut mapped = MappedSubresource {
                pData: null_mut(),
                RowPitch: 0,
                DepthPitch: 0,
            };
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let result = call!(gfx.context, CTX_MAP, staging => P, 0u32 => u32, MAP_READ => u32, flags => u32, &mut mapped => *mut MappedSubresource; i32);
                if result == 0 {
                    break;
                }
                assert_ne!(flags, 0, "a waiting map works");
                assert_eq!(result, WAS_STILL_DRAWING, "round {round}");
                assert!(std::time::Instant::now() < deadline, "the copy finishes");
            }
            let read = std::slice::from_raw_parts(mapped.pData.cast::<u8>(), 8);
            assert_eq!(read, &[round; 8], "round {round}");
            call!(gfx.context, CTX_UNMAP, staging => P, 0u32 => u32; ());
            release(list);
            release(source);
        }
        release(staging);
        release(deferred);
    }
}

/// A command list's WRITE_DISCARD gives a busy buffer new memory, and a
/// later WRITE_NO_OVERWRITE on the immediate context writes that memory.
#[test]
fn maps_after_a_command_list_discard_write_its_memory() {
    let gfx = Gfx::new();
    unsafe {
        let mut deferred = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_DEFERRED_CONTEXT, 0u32 => u32, &mut deferred => *mut P; i32),
            0
        );
        let vb = gfx.buffer(&[0u8; 32], BIND_VERTEX_BUFFER, USAGE_DYNAMIC, CPU_WRITE);
        let map = |context: P, ty: u32, at: usize, value: u8| {
            let mut mapped = MappedSubresource {
                pData: null_mut(),
                RowPitch: 0,
                DepthPitch: 0,
            };
            assert_eq!(
                call!(context, CTX_MAP, vb => P, 0u32 => u32, ty => u32, 0u32 => u32, &mut mapped => *mut MappedSubresource; i32),
                0
            );
            std::ptr::write_bytes(mapped.pData.cast::<u8>().add(at), value, 16);
            call!(context, CTX_UNMAP, vb => P, 0u32 => u32; ());
        };
        // A copy the GPU hasn't run yet keeps the buffer busy, so the
        // list's discard has to give it new memory.
        let other = gfx.buffer(&[0u8; 32], BIND_VERTEX_BUFFER, USAGE_DEFAULT, 0);
        call!(gfx.context, CTX_COPY_RESOURCE, other => P, vb => P; ());
        map(deferred, MAP_WRITE_DISCARD, 0, 7);
        let mut list = null_mut();
        assert_eq!(
            call!(deferred, CTX_FINISH_COMMAND_LIST, 0i32 => i32, &mut list => *mut P; i32),
            0
        );
        call!(gfx.context, CTX_EXECUTE_COMMAND_LIST, list => P, 0i32 => i32; ());
        map(gfx.context, MAP_WRITE_NO_OVERWRITE, 16, 9);
        let words = gfx.read_buffer(vb, 32);
        assert_eq!(
            words,
            [0x07070707; 4]
                .into_iter()
                .chain([0x09090909; 4])
                .collect::<Vec<_>>()
        );
        for object in [list, other, vb, deferred] {
            release(object);
        }
    }
}

/// Direct3D's floats keep NaN and infinity, and HLSL relies on it: `isnan(x)`
/// is `x != x`, `max` and `min` with a NaN give the other value, and
/// `saturate` of a NaN is 0. Shaders build with Metal's fast math, so
/// shaders.rs writes these in ways it keeps.
#[test]
fn shaders_keep_direct3d_nan_rules() {
    let gfx = Gfx::new();
    unsafe {
        let out = gfx.buffer_desc(
            BufferDesc {
                ByteWidth: 32,
                Usage: USAGE_DEFAULT,
                BindFlags: BIND_UNORDERED_ACCESS,
                CPUAccessFlags: 0,
                MiscFlags: MISC_BUFFER_STRUCTURED,
                StructureByteStride: 4,
            },
            &[0; 32],
        );
        let uav_desc: [u32; 5] = [0, 1, 0, 8, 0];
        let mut uav = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_UAV, out => P, &uav_desc => *const [u32; 5], &mut uav => *mut P; i32),
            0
        );
        // A NaN, infinity, 1 and infinity, from memory so Metal can't fold
        // them.
        let values = gfx.buffer(
            bytes_of(&[0x7fc0_0000u32, 0x7f80_0000, 1.0f32.to_bits(), 0x7f80_0000]),
            BIND_CONSTANT_BUFFER,
            USAGE_DEFAULT,
            0,
        );
        // Written as shaders.rs writes these instructions.
        let code = "compute cs_main 1 1 1\nbuffer Uav 0 29\ncb 0 16\n---\n\
            #include <metal_stdlib>\nusing namespace metal;\n\
            kernel void cs_main(device uint* u0 [[buffer(29)]], constant uint4* cb0 [[buffer(0)]]) {\n\
                float nan = as_type<float>(cb0[0].x), inf = as_type<float>(cb0[0].y), one = as_type<float>(cb0[0].z);\n\
                float made = inf - as_type<float>(cb0[0].w);\n\
                u0[0] = as_type<uint>(precise::fmax(nan, one));\n\
                u0[1] = as_type<uint>(precise::fmin(nan, one));\n\
                u0[2] = as_type<uint>(precise::clamp(nan, float(0.0f), float(1.0f)));\n\
                u0[3] = select(uint(0u), uint(0xffffffffu), ((as_type<uint>(nan) & 0x7fffffffu) > 0x7f800000u));\n\
                u0[4] = select(uint(0u), uint(0xffffffffu), ((as_type<uint>(made) & 0x7fffffffu) > 0x7f800000u));\n\
                u0[5] = select(uint(0u), uint(0xffffffffu), nan < one);\n\
                u0[6] = as_type<uint>(one / made);\n\
                u0[7] = as_type<uint>(inf);\n\
            }\n";
        let cs = gfx.shader(DEV_CREATE_COMPUTE_SHADER, code.as_bytes());
        call!(gfx.context, CTX_CS_SET_SHADER, cs => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_CS_SET_CONSTANT_BUFFERS, 0u32 => u32, 1u32 => u32, &values => *const P; ());
        call!(gfx.context, CTX_CS_SET_UAVS, 0u32 => u32, 1u32 => u32, &uav => *const P, null::<u32>() => *const u32; ());
        call!(gfx.context, CTX_DISPATCH, 1u32 => u32, 1u32 => u32, 1u32 => u32; ());
        let got = gfx.read_buffer(out, 32);
        let one = 1.0f32.to_bits();
        assert_eq!(got[0], one, "max(NaN, 1)");
        assert_eq!(got[1], one, "min(NaN, 1)");
        assert_eq!(got[2], 0, "saturate(NaN)");
        assert_eq!(got[3], u32::MAX, "NaN != NaN");
        assert_eq!(got[4], u32::MAX, "inf - inf is NaN");
        assert_eq!(got[5], 0, "NaN < 1");
        assert!(f32::from_bits(got[6]).is_nan(), "1 / NaN");
        assert_eq!(got[7], 0x7f80_0000, "infinity");
        for object in [cs, values, uav, out] {
            release(object);
        }
    }
}

#[test]
fn compute_shaders_write_and_clear_uavs() {
    let gfx = Gfx::new();
    unsafe {
        let texture = gfx.texture(
            tex_desc(
                8,
                8,
                RGBA8,
                BIND_UNORDERED_ACCESS | BIND_SHADER_RESOURCE,
                USAGE_DEFAULT,
                0,
            ),
            &[],
        );
        let mut uav = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_UAV, texture => P, null::<c_void>() => *const c_void, &mut uav => *mut P; i32),
            0
        );
        let cs = gfx.shader(DEV_CREATE_COMPUTE_SHADER, &compute_shader());
        call!(gfx.context, CTX_CS_SET_SHADER, cs => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_CS_SET_UAVS, 0u32 => u32, 1u32 => u32, &uav => *const P, null::<u32>() => *const u32; ());
        call!(gfx.context, CTX_DISPATCH, 2u32 => u32, 2u32 => u32, 1u32 => u32; ());
        let pixels = gfx.read(texture, 8, 8, RGBA8, 4);
        assert_eq!(pixel(&pixels, 8, 5, 3), [5, 3, 255, 255]);
        let values = [9u32, 8, 7, 6];
        call!(gfx.context, CTX_CLEAR_UAV_UINT, uav => P, &values => *const [u32; 4]; ());
        let pixels = gfx.read(texture, 8, 8, RGBA8, 4);
        assert_eq!(pixel(&pixels, 8, 5, 3), [9, 8, 7, 6]);
        for object in [cs, uav, texture] {
            release(object);
        }
    }
}

#[test]
fn objects_keep_private_data_and_their_device() {
    let gfx = Gfx::new();
    unsafe {
        let buffer = gfx.buffer(&[0u8; 16], BIND_VERTEX_BUFFER, USAGE_DEFAULT, 0);
        let name_guid = guid_of("429b8c22-9188-4b0c-8742-acb0bf85c200");
        let name = b"terrain";
        assert_eq!(
            call!(buffer, CHILD_SET_PRIVATE_DATA, &name_guid => *const [u8; 16], name.len() as u32 => u32, name.as_ptr() => *const u8; i32),
            0
        );
        let mut size = 0u32;
        assert_eq!(
            call!(buffer, CHILD_GET_PRIVATE_DATA, &name_guid => *const [u8; 16], &mut size => *mut u32, null_mut::<u8>() => *mut u8; i32),
            0
        );
        assert_eq!(size, 7);
        let mut read = [0u8; 7];
        assert_eq!(
            call!(buffer, CHILD_GET_PRIVATE_DATA, &name_guid => *const [u8; 16], &mut size => *mut u32, read.as_mut_ptr() => *mut u8; i32),
            0
        );
        assert_eq!(&read, name);
        let mut device = null_mut();
        call!(buffer, CHILD_GET_DEVICE, &mut device => *mut P; ());
        assert_eq!(device, gfx.device);
        release(device);
        let mut texture = null_mut();
        assert_eq!(
            call!(buffer, QUERY_INTERFACE, &IID_D3D11_TEXTURE2D => *const [u8; 16], &mut texture => *mut P; i32),
            0x80004002u32 as i32
        );
        let mut resource = null_mut();
        assert_eq!(
            call!(buffer, QUERY_INTERFACE, &IID_D3D11_RESOURCE => *const [u8; 16], &mut resource => *mut P; i32),
            0
        );
        assert_eq!(call!(resource, ADD_REF; u32), 3);
        release(resource);
        release(resource);
        assert_eq!(release(buffer), 0);
    }
}

static LAYER: OnceLock<usize> = OnceLock::new();

fn test_layer(_window: usize) -> *mut c_void {
    let layer = *LAYER.get().unwrap() as Id;
    // Layer providers give a retained layer.
    unsafe { send!(layer, "retain") }
}

/// The unfinished frames, the encoding thread's and the GPU's together,
/// keep to the maximum frame latency, 3 by default. The encoding thread's
/// own limit is one past that, so the game's wait comes first.
#[test]
fn frames_in_flight_keep_to_the_frame_latency() {
    assert_eq!(frames_in_flight(3), (3, 4));
    assert_eq!(frames_in_flight(1), (1, 2));
    assert_eq!(frames_in_flight(0), (1, 2));
    assert_eq!(frames_in_flight(16), (16, 17));
}

#[test]
fn swap_chains_present_into_a_metal_layer() {
    let gfx = Gfx::new();
    LAYER.get_or_init(|| unsafe {
        let layer: Id = send!(objc::class("CAMetalLayer"), "layer");
        send!(layer, "retain") as usize
    });
    set_layer_provider(test_layer);
    unsafe {
        let mut dxgi = null_mut();
        assert_eq!(
            call!(gfx.device, QUERY_INTERFACE, &IID_DXGI_DEVICE => *const [u8; 16], &mut dxgi => *mut P; i32),
            0
        );
        let mut adapter = null_mut();
        call!(dxgi, DXGI_DEVICE_GET_ADAPTER, &mut adapter => *mut P; i32);
        let mut factory = null_mut();
        assert_eq!(
            call!(adapter, DXGI_GET_PARENT, &IID_DXGI_FACTORY => *const [u8; 16], &mut factory => *mut P; i32),
            0
        );
        let desc = SwapChainDesc {
            BufferDesc: ModeDesc {
                Width: 64,
                Height: 32,
                RefreshNumerator: 60,
                RefreshDenominator: 1,
                Format: RGBA8,
                ScanlineOrdering: 0,
                Scaling: 0,
            },
            SampleCount: 1,
            SampleQuality: 0,
            BufferUsage: 0x20,
            BufferCount: 2,
            OutputWindow: 0x1234,
            Windowed: 1,
            SwapEffect: 0,
            Flags: 0,
        };
        let mut chain = null_mut();
        assert_eq!(
            call!(factory, FACTORY_CREATE_SWAP_CHAIN, gfx.device => P, &desc => *const SwapChainDesc, &mut chain => *mut P; i32),
            0
        );
        let mut back = null_mut();
        assert_eq!(
            call!(chain, SWAP_GET_BUFFER, 0u32 => u32, &IID_D3D11_TEXTURE2D => *const [u8; 16], &mut back => *mut P; i32),
            0
        );
        let mut back_desc = Texture2DDesc::default();
        call!(back, RESOURCE_GET_DESC, &mut back_desc => *mut Texture2DDesc; ());
        assert_eq!(
            (back_desc.Width, back_desc.Height, back_desc.Format),
            (64, 32, RGBA8)
        );
        let mut rtv = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_RTV, back => P, null::<c_void>() => *const c_void, &mut rtv => *mut P; i32),
            0
        );
        for frame in 0..5 {
            let color = [frame as f32 / 5.0, 0.0, 1.0, 1.0];
            call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, rtv => P, &color => *const [f32; 4]; ());
            assert_eq!(call!(chain, SWAP_PRESENT, 1u32 => u32, 0u32 => u32; i32), 0);
        }
        let mut presents = 0u32;
        call!(chain, SWAP_GET_LAST_PRESENT_COUNT, &mut presents => *mut u32; i32);
        assert_eq!(presents, 5);
        let layer = test_layer(0);
        let size: (f64, f64) = {
            let method: unsafe extern "C" fn(Id, Id) -> (f64, f64) =
                std::mem::transmute(objc::objc_msgSend as *const ());
            method(layer, objc::selector("drawableSize"))
        };
        assert_eq!(size, (64.0, 32.0));
        let mut device = null_mut();
        assert_eq!(
            call!(chain, SWAP_GET_DEVICE, &IID_D3D11_DEVICE => *const [u8; 16], &mut device => *mut P; i32),
            0
        );
        assert_eq!(device, gfx.device);
        release(device);

        // Resizing makes a new back buffer, once the game has let go of
        // the old one and its views, unbound them, and let go of command
        // lists that use them.
        const INVALID_CALL: i32 = 0x887A0001_u32 as i32;
        let resize = || call!(chain, SWAP_RESIZE_BUFFERS, 0u32 => u32, 128u32 => u32, 96u32 => u32, 0u32 => u32, 0u32 => u32; i32);
        release(back);
        assert_eq!(resize(), INVALID_CALL, "the game holds a view");
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &rtv => *const P, null_mut::<c_void>() => P; ());
        let mut deferred = null_mut();
        call!(gfx.device, DEV_CREATE_DEFERRED_CONTEXT, 0u32 => u32, &mut deferred => *mut P; i32);
        let black = [0.0f32, 0.0, 0.0, 1.0];
        call!(deferred, CTX_CLEAR_RENDER_TARGET_VIEW, rtv => P, &black => *const [f32; 4]; ());
        let mut list = null_mut();
        call!(deferred, CTX_FINISH_COMMAND_LIST, 0i32 => i32, &mut list => *mut P; i32);
        release(deferred);
        let mut again = null_mut();
        call!(rtv, VIEW_GET_RESOURCE, &mut again => *mut P; ());
        release(rtv);
        assert_eq!(resize(), INVALID_CALL, "the game holds the buffer");
        back = again;
        release(back);
        assert_eq!(resize(), INVALID_CALL, "its view is bound");
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 0u32 => u32, null::<P>() => *const P, null_mut::<c_void>() => P; ());
        assert_eq!(resize(), INVALID_CALL, "a command list uses it");
        release(list);
        assert_eq!(
            call!(chain, SWAP_RESIZE_BUFFERS, 0u32 => u32, 128u32 => u32, 96u32 => u32, 0u32 => u32, 0u32 => u32; i32),
            0
        );
        let mut new_desc = SwapChainDesc::default();
        call!(chain, SWAP_GET_DESC, &mut new_desc => *mut SwapChainDesc; i32);
        assert_eq!(
            (
                new_desc.BufferDesc.Width,
                new_desc.BufferDesc.Height,
                new_desc.BufferCount
            ),
            (128, 96, 2)
        );
        assert_eq!(
            call!(chain, SWAP_GET_BUFFER, 0u32 => u32, &IID_D3D11_TEXTURE2D => *const [u8; 16], &mut back => *mut P; i32),
            0
        );
        call!(back, RESOURCE_GET_DESC, &mut back_desc => *mut Texture2DDesc; ());
        assert_eq!((back_desc.Width, back_desc.Height), (128, 96));
        assert_eq!(call!(chain, SWAP_PRESENT, 0u32 => u32, 0u32 => u32; i32), 0);

        // Pixels show as on a desktop that isn't HDR, whatever the format,
        // and changing it sets the layer again.
        let shown = || {
            let space = send!(layer, "colorspace");
            let name = CGColorSpaceCopyName(space);
            let text = objc::to_string(name).unwrap_or_default();
            send!(name, "release"; ());
            (
                send!(layer, "pixelFormat"; u64),
                text,
                send!(layer, "wantsExtendedDynamicRangeContent"; bool),
            )
        };
        assert_eq!(shown(), (80, "kCGColorSpaceSRGB".into(), false));
        send!(layer, "setWantsExtendedDynamicRangeContent:", true => bool; ());
        for (format, shows) in [
            (10u32, (115, "kCGColorSpaceLinearSRGB")),
            (87, (80, "kCGColorSpaceSRGB")),
        ] {
            release(back);
            assert_eq!(
                call!(chain, SWAP_RESIZE_BUFFERS, 0u32 => u32, 128u32 => u32, 96u32 => u32, format => u32, 0u32 => u32; i32),
                0
            );
            call!(chain, SWAP_GET_BUFFER, 0u32 => u32, &IID_D3D11_TEXTURE2D => *const [u8; 16], &mut back => *mut P; i32);
            assert_eq!(call!(chain, SWAP_PRESENT, 0u32 => u32, 0u32 => u32; i32), 0);
            assert_eq!(shown(), (shows.0, shows.1.into(), false), "format {format}");
        }

        // Frames scaled up by a whole number keep sharp pixels, as Windows
        // shows them; others are smoothed.
        let set_bounds: unsafe extern "C" fn(Id, Id, [f64; 4]) =
            std::mem::transmute(objc::objc_msgSend as *const ());
        send!(layer, "setContentsScale:", 2.0f64 => f64; ());
        for (points, filter) in [
            ((64.0, 48.0), "nearest"),
            ((128.0, 96.0), "nearest"),
            ((100.0, 75.0), "linear"),
        ] {
            set_bounds(
                layer,
                objc::selector("setBounds:"),
                [0.0, 0.0, points.0, points.1],
            );
            assert_eq!(call!(chain, SWAP_PRESENT, 0u32 => u32, 0u32 => u32; i32), 0);
            let shown = objc::to_string(send!(layer, "magnificationFilter"));
            assert_eq!(shown.as_deref(), Some(filter), "{points:?} points");
        }
        for object in [back, chain, factory, adapter, dxgi] {
            release(object);
        }
    }
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGColorSpaceCopyName(space: Id) -> Id;
}

/// What swap chains asked of their windows, by window.
static TARGETS: Mutex<Vec<(usize, WindowTarget)>> = Mutex::new(Vec::new());
/// A swap chain to switch back to windowed while its window goes full
/// screen, as a game's window procedure might, and what that call gave.
static INTERRUPT: AtomicUsize = AtomicUsize::new(0);
static INTERRUPTED: AtomicI32 = AtomicI32::new(0);

/// What the next change of a window runs, as a game's window procedure
/// would, by window.
type DuringChange = (usize, Box<dyn FnOnce() + Send>);
static DURING_CHANGE: Mutex<Vec<DuringChange>> = Mutex::new(Vec::new());

fn during_change(window: usize, work: impl FnOnce() + Send + 'static) {
    DURING_CHANGE.lock().unwrap().push((window, Box::new(work)));
}

fn record_target(window: usize, target: WindowTarget) {
    TARGETS.lock().unwrap().push((window, target));
    let during = {
        let mut during = DURING_CHANGE.lock().unwrap();
        let i = during.iter().position(|&(of, _)| of == window);
        i.map(|i| during.remove(i).1)
    };
    if let Some(during) = during {
        during();
    }
    let chain = INTERRUPT.swap(0, Ordering::SeqCst) as P;
    if !chain.is_null() {
        let code = unsafe {
            call!(chain, SWAP_SET_FULLSCREEN_STATE, 0i32 => i32, null_mut::<c_void>() => P; i32)
        };
        INTERRUPTED.store(code, Ordering::SeqCst);
    }
}

fn targets_of(window: usize) -> Vec<WindowTarget> {
    let targets = TARGETS.lock().unwrap();
    targets
        .iter()
        .filter(|&&(of, _)| of == window)
        .map(|&(_, target)| target)
        .collect()
}

/// A swap chain for a window that isn't there, which the test handler
/// stands in for, with the factory, adapter and DXGI device it came from.
unsafe fn target_swap_chain(gfx: &Gfx, window: usize, windowed: bool, flags: u32) -> [P; 4] {
    unsafe { swap_chain_with_effect(gfx, window, windowed, flags, 0) }
}

/// The same with a swap effect: 3 and 4 are the flip model.
unsafe fn swap_chain_with_effect(
    gfx: &Gfx,
    window: usize,
    windowed: bool,
    flags: u32,
    effect: u32,
) -> [P; 4] {
    set_target_handler(record_target);
    unsafe {
        let mut dxgi = null_mut();
        call!(gfx.device, QUERY_INTERFACE, &IID_DXGI_DEVICE => *const [u8; 16], &mut dxgi => *mut P; i32);
        let mut adapter = null_mut();
        call!(dxgi, DXGI_DEVICE_GET_ADAPTER, &mut adapter => *mut P; i32);
        let mut factory = null_mut();
        call!(adapter, DXGI_GET_PARENT, &IID_DXGI_FACTORY => *const [u8; 16], &mut factory => *mut P; i32);
        let desc = SwapChainDesc {
            BufferDesc: ModeDesc {
                Width: 64,
                Height: 32,
                Format: RGBA8,
                ..ModeDesc::default()
            },
            SampleCount: 1,
            BufferUsage: 0x20,
            BufferCount: 2,
            OutputWindow: window,
            Windowed: windowed as i32,
            SwapEffect: effect,
            Flags: flags,
            ..SwapChainDesc::default()
        };
        let mut chain = null_mut();
        assert_eq!(
            call!(factory, FACTORY_CREATE_SWAP_CHAIN, gfx.device => P, &desc => *const SwapChainDesc, &mut chain => *mut P; i32),
            0
        );
        [chain, factory, adapter, dxgi]
    }
}

#[test]
fn resize_buffers_waits_only_for_what_still_uses_the_back_buffer() {
    const INVALID_CALL: i32 = 0x887A0001_u32 as i32;
    let gfx = Gfx::new();
    unsafe {
        let back_rtv = |chain: P| {
            let mut back = null_mut();
            call!(chain, SWAP_GET_BUFFER, 0u32 => u32, &IID_D3D11_TEXTURE2D => *const [u8; 16], &mut back => *mut P; i32);
            let mut rtv = null_mut();
            call!(gfx.device, DEV_CREATE_RTV, back => P, null::<c_void>() => *const c_void, &mut rtv => *mut P; i32);
            release(back);
            rtv
        };
        let resize = |chain: P| call!(chain, SWAP_RESIZE_BUFFERS, 0u32 => u32, 128u32 => u32, 96u32 => u32, 0u32 => u32, 0u32 => u32; i32);
        let set_target = |context: P, rtv: P| {
            let count = (!rtv.is_null()) as u32;
            call!(context, CTX_OM_SET_RENDER_TARGETS, count => u32, &rtv => *const P, null_mut::<c_void>() => P; ());
        };
        let black = [0.0f32, 0.0, 0.0, 1.0];

        // A deferred context that keeps its bindings after
        // FinishCommandList only uses the back buffer while it binds it.
        let objects = target_swap_chain(&gfx, 0x7010, true, 0);
        let chain = objects[0];
        let rtv = back_rtv(chain);
        let mut deferred = null_mut();
        call!(gfx.device, DEV_CREATE_DEFERRED_CONTEXT, 0u32 => u32, &mut deferred => *mut P; i32);
        set_target(deferred, rtv);
        call!(deferred, CTX_CLEAR_RENDER_TARGET_VIEW, rtv => P, &black => *const [f32; 4]; ());
        let mut list = null_mut();
        call!(deferred, CTX_FINISH_COMMAND_LIST, 1i32 => i32, &mut list => *mut P; i32);
        release(list);
        release(rtv);
        assert_eq!(resize(chain), INVALID_CALL, "the deferred context binds it");
        set_target(deferred, null_mut());
        call!(deferred, CTX_FINISH_COMMAND_LIST, 1i32 => i32, &mut list => *mut P; i32);
        release(list);
        assert_eq!(resize(chain), 0, "nothing uses it");
        release(deferred);
        objects.into_iter().for_each(|object| _ = release(object));

        // A binding the context keeps doesn't go into its next list, which
        // starts with nothing bound.
        let objects = target_swap_chain(&gfx, 0x7013, true, 0);
        let chain = objects[0];
        let rtv = back_rtv(chain);
        call!(gfx.device, DEV_CREATE_DEFERRED_CONTEXT, 0u32 => u32, &mut deferred => *mut P; i32);
        set_target(deferred, rtv);
        call!(deferred, CTX_FINISH_COMMAND_LIST, 1i32 => i32, &mut list => *mut P; i32);
        release(list);
        let mut next = null_mut();
        call!(deferred, CTX_FINISH_COMMAND_LIST, 1i32 => i32, &mut next => *mut P; i32);
        release(deferred);
        release(rtv);
        assert_eq!(resize(chain), 0, "the next list doesn't use it");
        release(next);
        objects.into_iter().for_each(|object| _ = release(object));

        // A flip model swap chain's Present unbinds it, as on Windows.
        let objects = swap_chain_with_effect(&gfx, 0x7011, true, 0, 4);
        let chain = objects[0];
        let rtv = back_rtv(chain);
        set_target(gfx.context, rtv);
        call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, rtv => P, &black => *const [f32; 4]; ());
        release(rtv);
        assert_eq!(resize(chain), INVALID_CALL, "bound until Present");
        // One with DXGI_PRESENT_DO_NOT_SEQUENCE leaves it bound.
        const DO_NOT_SEQUENCE: u32 = 2;
        assert_eq!(
            call!(chain, SWAP_PRESENT, 0u32 => u32, DO_NOT_SEQUENCE => u32; i32),
            0
        );
        assert_eq!(resize(chain), INVALID_CALL, "still bound");
        assert_eq!(call!(chain, SWAP_PRESENT, 0u32 => u32, 0u32 => u32; i32), 0);
        let mut bound = null_mut();
        call!(gfx.context, CTX_OM_GET_RENDER_TARGETS, 1u32 => u32, &mut bound => *mut P, null_mut::<P>() => *mut P; ());
        assert!(bound.is_null(), "Present unbound it");
        assert_eq!(resize(chain), 0, "unbound by Present");
        let rtv = back_rtv(chain);
        set_target(gfx.context, rtv);
        release(rtv);
        assert_eq!(resize(chain), INVALID_CALL, "bound again");
        set_target(gfx.context, null_mut());
        assert_eq!(resize(chain), 0);
        objects.into_iter().for_each(|object| _ = release(object));
    }
}

unsafe fn is_full_screen(chain: P) -> bool {
    let mut on = 0i32;
    unsafe {
        call!(chain, SWAP_GET_FULLSCREEN_STATE, &mut on => *mut i32, null_mut::<P>() => *mut P; i32);
    }
    on != 0
}

unsafe fn set_full_screen(chain: P, on: bool) -> i32 {
    unsafe {
        call!(chain, SWAP_SET_FULLSCREEN_STATE, on as i32 => i32, null_mut::<c_void>() => P; i32)
    }
}

unsafe fn resize_target(chain: P, width: u32, height: u32) -> i32 {
    let mode = ModeDesc {
        Width: width,
        Height: height,
        ..ModeDesc::default()
    };
    unsafe { call!(chain, SWAP_RESIZE_TARGET, &mode => *const ModeDesc; i32) }
}

#[test]
fn full_screen_changes_wait_for_each_other() {
    let gfx = Gfx::new();
    let window = 0x7001;
    unsafe {
        let objects = target_swap_chain(&gfx, window, true, 2);
        let chain = objects[0];
        // Leaving full screen while the window is still going full screen
        // waits, as DXGI does, so the window and DXGI agree afterwards.
        INTERRUPT.store(chain as usize, Ordering::SeqCst);
        assert_eq!(set_full_screen(chain, true), 0);
        assert_eq!(
            INTERRUPTED.load(Ordering::SeqCst),
            DXGI_STATUS_MODE_CHANGE_IN_PROGRESS
        );
        assert!(is_full_screen(chain));
        assert_eq!(
            targets_of(window),
            [WindowTarget::FullScreen(Some((64, 32)))]
        );
        // Once that's done, it can leave.
        assert_eq!(set_full_screen(chain, false), 0);
        assert!(!is_full_screen(chain));
        assert_eq!(targets_of(window).last(), Some(&WindowTarget::Windowed));
        for object in objects {
            release(object);
        }
    }
}

#[test]
fn only_mode_switching_swap_chains_change_the_display_mode() {
    let gfx = Gfx::new();
    unsafe {
        // Without DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH, the display keeps
        // its mode.
        let window = 0x7002;
        let objects = target_swap_chain(&gfx, window, true, 0);
        assert_eq!(set_full_screen(objects[0], true), 0);
        assert_eq!(resize_target(objects[0], 640, 480), 0);
        assert_eq!(
            targets_of(window),
            [
                WindowTarget::FullScreen(None),
                WindowTarget::FullScreen(None)
            ]
        );
        objects.into_iter().for_each(|object| _ = release(object));
        let window = 0x7003;
        let objects = target_swap_chain(&gfx, window, false, 0);
        assert_eq!(targets_of(window), [WindowTarget::FullScreen(None)]);
        objects.into_iter().for_each(|object| _ = release(object));
        // With it, full screen takes the buffers' size, and ResizeTarget the
        // size it's given.
        let window = 0x7004;
        let objects = target_swap_chain(&gfx, window, true, 2);
        assert_eq!(set_full_screen(objects[0], true), 0);
        assert_eq!(resize_target(objects[0], 640, 480), 0);
        assert_eq!(
            targets_of(window),
            [
                WindowTarget::FullScreen(Some((64, 32))),
                WindowTarget::FullScreen(Some((640, 480)))
            ]
        );
        objects.into_iter().for_each(|object| _ = release(object));
    }
}

#[test]
fn windowed_resize_target_resizes_the_window() {
    let gfx = Gfx::new();
    let window = 0x7005;
    unsafe {
        let objects = target_swap_chain(&gfx, window, true, 0);
        assert_eq!(resize_target(objects[0], 800, 600), 0);
        assert_eq!(targets_of(window), [WindowTarget::Resize(800, 600)]);
        objects.into_iter().for_each(|object| _ = release(object));
    }
}

/// The test windows that are minimised.
static MINIMIZED: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// The test windows that DXGI is taking out of full screen.
static LEAVING: Mutex<Vec<usize>> = Mutex::new(Vec::new());

fn test_window_leaving(hwnd: usize) -> bool {
    LEAVING.lock().unwrap().contains(&hwnd)
}

fn test_window_minimized(hwnd: usize) -> bool {
    MINIMIZED.lock().unwrap().contains(&hwnd)
}

fn minimize(hwnd: usize, on: bool) {
    let mut minimized = MINIMIZED.lock().unwrap();
    minimized.retain(|&window| window != hwnd);
    if on {
        minimized.push(hwnd);
    }
}

#[test]
fn swap_chains_go_windowed_and_occluded_when_the_game_loses_the_focus() {
    let gfx = Gfx::new();
    let window = 0x7006;
    set_minimized_check(test_window_minimized);
    unsafe {
        let objects = target_swap_chain(&gfx, window, true, 0);
        let chain = objects[0];
        assert_eq!(set_full_screen(chain, true), 0);
        assert!(is_full_screen(chain));
        // On Windows, DXGI leaves full screen by itself and minimises the
        // window, and the game finds out from GetFullscreenState.
        minimize(window, true);
        left_full_screen(window);
        assert!(!is_full_screen(chain));
        let mut desc = SwapChainDesc::default();
        call!(chain, SWAP_GET_DESC, &mut desc => *mut SwapChainDesc; i32);
        assert_eq!(desc.Windowed, 1);
        // Frames for a minimised window aren't shown, and Present says so.
        for flags in [0u32, 1] {
            assert_eq!(
                call!(chain, SWAP_PRESENT, 0u32 => u32, flags => u32; i32),
                DXGI_STATUS_OCCLUDED
            );
        }
        minimize(window, false);
        assert_eq!(call!(chain, SWAP_PRESENT, 0u32 => u32, 1u32 => u32; i32), 0);
        // The game goes back to full screen when it's back.
        assert_eq!(set_full_screen(chain, true), 0);
        assert!(is_full_screen(chain));

        // A game that never asks, and comes back, is put back in full
        // screen by its next frame: it never knew it had left. It may not
        // have shown a frame while away.
        minimize(window, true);
        left_full_screen(window);
        minimize(window, false);
        let before = targets_of(window).len();
        call!(chain, SWAP_PRESENT, 0u32 => u32, 0u32 => u32; i32);
        let targets = targets_of(window);
        assert_eq!(targets.len(), before + 1);
        assert!(matches!(targets.last(), Some(WindowTarget::FullScreen(_))));
        assert!(is_full_screen(chain));
        objects.into_iter().for_each(|object| _ = release(object));
    }
}

#[test]
fn swap_chains_come_back_to_full_screen_in_the_mode_the_game_picked() {
    let gfx = Gfx::new();
    let window = 0x7007;
    set_minimized_check(test_window_minimized);
    unsafe {
        let objects = target_swap_chain(&gfx, window, true, 2);
        let chain = objects[0];
        assert_eq!(set_full_screen(chain, true), 0);
        assert_eq!(resize_target(chain, 640, 480), 0);
        let presents = || {
            let mut count = 0u32;
            call!(chain, SWAP_GET_LAST_PRESENT_COUNT, &mut count => *mut u32; i32);
            count
        };
        // Frames while minimised count as presents, and don't bring the
        // window back.
        minimize(window, true);
        left_full_screen(window);
        let before = targets_of(window).len();
        let count = presents();
        for _ in 0..5 {
            assert_eq!(
                call!(chain, SWAP_PRESENT, 0u32 => u32, 0u32 => u32; i32),
                DXGI_STATUS_OCCLUDED
            );
        }
        assert_eq!(presents(), count + 5);
        assert_eq!(targets_of(window).len(), before);
        // Back, it goes to the display mode ResizeTarget picked.
        minimize(window, false);
        assert_eq!(call!(chain, SWAP_PRESENT, 0u32 => u32, 0u32 => u32; i32), 0);
        assert_eq!(
            targets_of(window).last(),
            Some(&WindowTarget::FullScreen(Some((640, 480))))
        );
        objects.into_iter().for_each(|object| _ = release(object));
    }
}

/// The game can't go back to full screen from its window procedure while
/// DXGI takes the window out, as for the WM_SIZE of putting it back: it
/// hears that a change is in progress, and the window stays left.
#[test]
fn swap_chains_wait_for_dxgi_to_leave_full_screen() {
    let gfx = Gfx::new();
    let window = 0x7015;
    set_minimized_check(test_window_minimized);
    set_leaving_check(test_window_leaving);
    unsafe {
        let objects = target_swap_chain(&gfx, window, true, 0);
        let chain = objects[0];
        assert_eq!(set_full_screen(chain, true), 0);
        LEAVING.lock().unwrap().push(window);
        left_full_screen(window);
        let before = targets_of(window).len();
        assert_eq!(
            set_full_screen(chain, true),
            DXGI_STATUS_MODE_CHANGE_IN_PROGRESS
        );
        assert_eq!(
            resize_target(chain, 640, 480),
            DXGI_STATUS_MODE_CHANGE_IN_PROGRESS
        );
        assert_eq!(targets_of(window).len(), before, "the window didn't change");
        LEAVING.lock().unwrap().retain(|&w| w != window);
        minimize(window, true);
        assert!(!is_full_screen(chain), "it left");
        minimize(window, false);
        objects.into_iter().for_each(|object| _ = release(object));
    }
}

/// A frame that brings nothing back doesn't hold up the game's own window
/// changes from another thread.
#[test]
fn frames_dont_hold_up_window_changes() {
    let gfx = Gfx::new();
    let window = 0x7016;
    set_minimized_check(test_window_minimized);
    unsafe {
        let objects = target_swap_chain(&gfx, window, true, 0);
        let chain = objects[0];
        assert_eq!(set_full_screen(chain, true), 0);
        let at = chain as usize;
        let done = Arc::new(AtomicBool::new(false));
        let stop = done.clone();
        let presenter = thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                call!(at as P, SWAP_PRESENT, 0u32 => u32, 0u32 => u32; i32);
            }
        });
        let start = Instant::now();
        let mut refused = 0;
        while start.elapsed() < Duration::from_millis(500) {
            if set_full_screen(chain, true) != 0 {
                refused += 1;
            }
        }
        done.store(true, Ordering::Relaxed);
        presenter.join().unwrap();
        assert_eq!(
            refused, 0,
            "SetFullscreenState heard a change was in progress"
        );
        objects.into_iter().for_each(|object| _ = release(object));
    }
}

/// A frame shown while another call changes the window can't bring it back
/// to full screen, so the next frame does.
#[test]
fn swap_chains_come_back_after_a_window_change() {
    let gfx = Gfx::new();
    let window = 0x7014;
    set_minimized_check(test_window_minimized);
    unsafe {
        let objects = target_swap_chain(&gfx, window, true, 0);
        let chain = objects[0];
        assert_eq!(set_full_screen(chain, true), 0);
        // DXGI leaves full screen while the game resizes it, and the game's
        // window procedure shows a frame.
        let at = chain as usize;
        during_change(window, move || {
            left_full_screen(window);
            let code = call!(at as P, SWAP_PRESENT, 0u32 => u32, 0u32 => u32; i32);
            assert_eq!(code, 0);
        });
        assert_eq!(resize_target(chain, 640, 480), 0);
        let before = targets_of(window).len();
        assert_eq!(call!(chain, SWAP_PRESENT, 0u32 => u32, 0u32 => u32; i32), 0);
        let targets = targets_of(window);
        assert_eq!(targets.len(), before + 1, "{targets:?}");
        assert!(matches!(targets.last(), Some(WindowTarget::FullScreen(_))));
        assert!(is_full_screen(chain));
        objects.into_iter().for_each(|object| _ = release(object));
    }
}

/// With a frame latency of 1, a Present returns once the frame before is
/// done on the GPU, and not before, with or without the encoding thread.
/// The thread is chosen as a context is made, so each way runs in its own
/// process.
#[test]
fn present_keeps_to_the_frame_latency() {
    const CHILD: &str = "JUSTONMAC_TEST_PACING";
    if let Ok(threaded) = std::env::var(CHILD) {
        unsafe { pace_gated_frames(&threaded) };
        return;
    }
    for threaded in ["1", "0"] {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "present_keeps_to_the_frame_latency",
                "--exact",
                "--nocapture",
            ])
            .env(CHILD, threaded)
            .env("JUSTONMAC_D3D11_THREAD", threaded)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "with JUSTONMAC_D3D11_THREAD={threaded}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

unsafe fn pace_gated_frames(threaded: &str) {
    // A Present that waits for the wrong frame never returns.
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(20));
        eprintln!("a Present waited for a frame the GPU was held from");
        std::process::exit(3);
    });
    let gfx = Gfx::new();
    unsafe {
        assert_eq!(d3d11::has_encoding_thread(gfx.context), threaded == "1");
        // A Present's wait for the frame before opens that frame's gate.
        static WAITED_FOR: Mutex<Option<d3d11::GpuGate>> = Mutex::new(None);
        static OPENED: AtomicBool = AtomicBool::new(false);
        d3d11::when_frames_wait(|| {
            if let Some(gate) = WAITED_FOR.lock().unwrap().take() {
                OPENED.store(true, Ordering::SeqCst);
                gate.open();
            }
        });
        let mut dxgi = null_mut();
        call!(gfx.device, QUERY_INTERFACE, &IID_DXGI_DEVICE1 => *const [u8; 16], &mut dxgi => *mut P; i32);
        assert_eq!(
            call!(dxgi, DXGI_DEVICE_SET_MAXIMUM_FRAME_LATENCY, 1u32 => u32; i32),
            0
        );
        let objects = target_swap_chain(&gfx, 0x7012, true, 0);
        let chain = objects[0];
        let size = 64;
        let (target, rtv) = gfx.target(size, size, RGBA8);
        let mut geometry = gfx.geometry(gfx.context, &quad(-1.0, 1.0, 1.0, -1.0, 0.5, [1.0; 4]));
        let ps = gfx.shader(DEV_CREATE_PIXEL_SHADER, &color_shader());
        call!(gfx.context, CTX_PS_SET_SHADER, ps => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &rtv => *const P, null_mut::<c_void>() => P; ());
        gfx.viewport(gfx.context, size, size);
        let event = || {
            let desc = [0u32, 0];
            let mut query = null_mut();
            call!(gfx.device, DEV_CREATE_QUERY, &desc => *const [u32; 2], &mut query => *mut P; i32);
            query
        };
        const DONOTFLUSH: u32 = 1;
        let done = |query: P| {
            let mut done = 0u32;
            call!(gfx.context, CTX_GET_DATA, query => P, (&mut done as *mut u32).cast::<c_void>() => P, 4u32 => u32, DONOTFLUSH => u32; i32)
                == 0
        };
        let mut last: Option<(P, d3d11::GpuGate)> = None;
        for frame in 0..6 {
            // The GPU holds each frame until its gate opens.
            let gate = d3d11::hold_gpu(gfx.context);
            call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
            let ended = event();
            call!(gfx.context, CTX_END, ended => P; ());
            // Present waits for the frame before, whose gate its wait
            // opens, and not for this one, whose gate stays shut.
            OPENED.store(false, Ordering::SeqCst);
            let before = last.take().map(|(query, gate)| {
                *WAITED_FOR.lock().unwrap() = Some(gate);
                query
            });
            assert_eq!(call!(chain, SWAP_PRESENT, 0u32 => u32, 0u32 => u32; i32), 0);
            if let Some(before) = before {
                assert!(
                    OPENED.load(Ordering::SeqCst),
                    "Present {frame} didn't wait for frame {}, threaded {threaded}",
                    frame - 1
                );
                assert!(
                    done(before),
                    "Present {frame} returned before frame {} was done on the GPU, threaded {threaded}",
                    frame - 1
                );
                release(before);
            }
            last = Some((ended, gate));
        }
        let (ended, gate) = last.unwrap();
        gate.open();
        // Gets the last frame done before letting go.
        let _ = gfx.read(target, 1, 1, RGBA8, 4);
        geometry.extend([ps, rtv, target, ended, dxgi]);
        geometry.into_iter().for_each(|object| _ = release(object));
        objects.into_iter().for_each(|object| _ = release(object));
    }
}

#[test]
fn each_swap_chain_counts_its_own_frame_rate() {
    let start = Instant::now();
    let at = |tenths: u64| start + Duration::from_millis(tenths * 100);
    // A swap chain made while another has been presenting for a while
    // starts its own count, so neither sees the other's frames.
    let mut first = FrameRate::default();
    for tenth in 0..50 {
        assert_eq!(first.present(at(tenth)), None);
    }
    let mut second = FrameRate::default();
    for tenth in 50..100 {
        assert_eq!(first.present(at(tenth)), None);
        assert_eq!(second.present(at(tenth)), None);
    }
    assert_eq!(first.present(at(100)), Some(10.0));
    for tenth in 100..150 {
        assert_eq!(second.present(at(tenth)), None);
    }
    assert_eq!(second.present(at(150)), Some(10.0));
    // And then counts again from there.
    assert_eq!(second.present(at(200)), None);
    assert_eq!(second.present(at(250)), Some(0.2));
}

#[test]
fn small_back_buffers_are_scaled_up_to_the_layer() {
    // A back buffer smaller than the layer is drawn at the layer's size.
    assert_eq!(
        drawable_size((2016, 1310), Some((3024, 1964))),
        (3024, 1964)
    );
    // One the same size or larger, or with no layer, keeps its own.
    assert_eq!(
        drawable_size((3024, 1964), Some((3024, 1964))),
        (3024, 1964)
    );
    assert_eq!(
        drawable_size((3024, 1964), Some((2704, 1756))),
        (3024, 1964)
    );
    assert_eq!(drawable_size((1280, 720), None), (1280, 720));
    // So does one that's only smaller one way.
    assert_eq!(
        drawable_size((3000, 1000), Some((2704, 1756))),
        (3000, 1000)
    );
    // One that's only larger one way is scaled up that way.
    assert_eq!(
        drawable_size((3024, 1000), Some((3024, 1964))),
        (3024, 1964)
    );
    // MetalFX scales sRGB and other colors as they're shown, but not floats,
    // which can be outside 0 to 1.
    assert!(metalfx_scales(81));
    assert!(metalfx_scales(80));
    assert!(!metalfx_scales(115));
}

#[link(name = "Metal", kind = "framework")]
unsafe extern "C" {
    fn MTLCreateSystemDefaultDevice() -> Id;
}

/// Draws a row of gray values through the present shader's sharpening, and
/// gives what it drew.
fn sharpen_row(row: &[u8], sharpness: f32) -> Vec<u8> {
    objc::autoreleasepool(|| unsafe {
        let device = MTLCreateSystemDefaultDevice();
        assert!(!device.is_null());
        let mut error: Id = null_mut();
        let library = send!(device, "newLibraryWithSource:options:error:",
            objc::string(PRESENT_SHADER) => Id, null_mut::<c_void>() => Id, &mut error => *mut Id);
        assert!(!library.is_null(), "the present shader doesn't compile");
        let function =
            |name: &str| send!(library, "newFunctionWithName:", objc::string(name) => Id);
        let desc = send!(objc::class("MTLRenderPipelineDescriptor"), "new");
        send!(desc, "setVertexFunction:", function("present_vertex") => Id; ());
        send!(desc, "setFragmentFunction:", function("present_sharpen") => Id; ());
        let color =
            send!(send!(desc, "colorAttachments"), "objectAtIndexedSubscript:", 0usize => usize);
        send!(color, "setPixelFormat:", 70u64 => u64; ());
        let pipeline = send!(device, "newRenderPipelineStateWithDescriptor:error:", desc => Id, &mut error => *mut Id);
        assert!(!pipeline.is_null());
        let texture = |usage: u64| {
            let desc = send!(objc::class("MTLTextureDescriptor"), "texture2DDescriptorWithPixelFormat:width:height:mipmapped:",
                70u64 => u64, row.len() => usize, 1usize => usize, false => bool);
            send!(desc, "setUsage:", usage => u64; ());
            send!(device, "newTextureWithDescriptor:", desc => Id)
        };
        // Shader read, and render target.
        let (image, target) = (texture(1), texture(4));
        let pixels: Vec<u8> = row.iter().flat_map(|&v| [v, v, v, 255]).collect();
        #[repr(C)]
        struct Region([usize; 6]);
        let region = Region([0, 0, 0, row.len(), 1, 1]);
        send!(image, "replaceRegion:mipmapLevel:withBytes:bytesPerRow:", region => Region, 0usize => usize,
            pixels.as_ptr() => *const u8, pixels.len() => usize; ());
        let queue = send!(device, "newCommandQueue");
        let commands = send!(queue, "commandBuffer");
        let pass = send!(
            objc::class("MTLRenderPassDescriptor"),
            "renderPassDescriptor"
        );
        let attachment =
            send!(send!(pass, "colorAttachments"), "objectAtIndexedSubscript:", 0usize => usize);
        send!(attachment, "setTexture:", target => Id; ());
        send!(attachment, "setStoreAction:", 1u64 => u64; ());
        let encoder = send!(commands, "renderCommandEncoderWithDescriptor:", pass => Id);
        send!(encoder, "setRenderPipelineState:", pipeline => Id; ());
        send!(encoder, "setFragmentTexture:atIndex:", image => Id, 0usize => usize; ());
        send!(encoder, "setFragmentBytes:length:atIndex:", (&raw const sharpness).cast::<c_void>() => *const c_void, 4usize => usize, 0usize => usize; ());
        send!(encoder, "drawPrimitives:vertexStart:vertexCount:", 3u64 => u64, 0usize => usize, 3usize => usize; ());
        send!(encoder, "endEncoding"; ());
        send!(commands, "commit"; ());
        send!(commands, "waitUntilCompleted"; ());
        let mut out = vec![0u8; pixels.len()];
        let region = Region([0, 0, 0, row.len(), 1, 1]);
        send!(target, "getBytes:bytesPerRow:fromRegion:mipmapLevel:", out.as_mut_ptr() => *mut u8,
            out.len() => usize, region => Region, 0usize => usize; ());
        for object in [library, desc, pipeline, image, target, queue] {
            send!(object, "release"; ());
        }
        out.chunks(4).map(|pixel| pixel[0]).collect()
    })
}

#[test]
fn upscaled_pictures_are_sharpened_at_edges() {
    let row = [64, 64, 64, 64, 192, 192, 192, 192];
    let sharp = sharpen_row(&row, 1.0);
    // Flat parts stay as they were.
    assert_eq!((sharp[0], sharp[7]), (64, 192), "{sharp:?}");
    // Each side of the edge moves away from the other.
    assert!(sharp[3] < 64 && sharp[4] > 192, "{sharp:?}");
    // Less sharpness moves them less.
    let soft = sharpen_row(&row, 0.0);
    assert!(soft[3] > sharp[3] && soft[3] < 64, "{soft:?}");
    // And a picture that's already as dark or bright as can be is left alone.
    assert_eq!(sharpen_row(&[0, 0, 255, 255], 1.0), [0, 0, 255, 255]);
}

#[test]
fn gpu_times_add_up_each_frame() {
    let mut times = GpuTimes::default();
    // Frame n takes 1 ms in each of its two command buffers, except one slow
    // frame of 20 ms. Each frame starts 50 ms after the last.
    for frame in 0..600u64 {
        let end = frame * 2 + 1;
        let at = frame as f64 * 0.05;
        times.frame_ends(end);
        times.ran(at, at + 0.001);
        assert_eq!(times.done(end - 1), None);
        let last = if frame == 7 { 0.019 } else { 0.001 };
        // The second overlaps the first by half a millisecond, which counts
        // once.
        times.ran(at + 0.0005, at + 0.001 + last);
        let summary = times.done(end);
        if frame < 599 {
            assert_eq!(summary, None);
        } else {
            let (average, slowest) = summary.unwrap();
            assert!((average - (599.0 * 2.0 + 20.0) / 600.0).abs() < 1e-6);
            // The slowest 6 frames: the slow one and five of 2 ms.
            assert!((slowest - 30.0 / 6.0).abs() < 1e-6);
        }
    }
}

#[test]
fn structured_buffers_have_sizes_counters_and_offsets() {
    let gfx = Gfx::new();
    unsafe {
        let values: Vec<u32> = (10..18).collect();
        let structured = |bind| BufferDesc {
            ByteWidth: 32,
            Usage: USAGE_DEFAULT,
            BindFlags: bind,
            CPUAccessFlags: 0,
            MiscFlags: MISC_BUFFER_STRUCTURED,
            StructureByteStride: 4,
        };
        let input = gfx.buffer_desc(structured(BIND_SHADER_RESOURCE), bytes_of(&values));
        let output = gfx.buffer_desc(structured(BIND_UNORDERED_ACCESS), &[0; 32]);
        let counts = gfx.buffer(&[0; 16], 0, USAGE_DEFAULT, 0);
        // The view starts two elements in and covers four.
        let srv_desc: [u32; 6] = [0, 1, 2, 4, 0, 0];
        let mut srv = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_SRV, input => P, &srv_desc => *const [u32; 6], &mut srv => *mut P; i32),
            0
        );
        let uav_desc: [u32; 5] = [0, 1, 0, 8, UAV_FLAG_COUNTER];
        let mut uav = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_UAV, output => P, &uav_desc => *const [u32; 5], &mut uav => *mut P; i32),
            0
        );
        // A constant buffer smaller than the shader reads: the rest is zeros.
        let cb = gfx.buffer(
            bytes_of(&[100u32, 0, 0, 0]),
            BIND_CONSTANT_BUFFER,
            USAGE_DEFAULT,
            0,
        );
        let code = "compute cs_main 8 1 1\nbuffer Resource 0 30\nbuffer Uav 0 29\nbuffer Counter 0 28\nbuffer Sizes 27\ncb 0 32\n---\n\
            #include <metal_stdlib>\nusing namespace metal;\n\
            kernel void cs_main(const device uint* t0 [[buffer(30)]], device uint* u0 [[buffer(29)]], device atomic_uint* c0 [[buffer(28)]],\n\
                constant uint* sizes [[buffer(27)]], constant uint4* cb0 [[buffer(0)]], uint id [[thread_position_in_grid]]) {\n\
                atomic_fetch_add_explicit(c0, 1u, memory_order_relaxed);\n\
                if (id < sizes[0] / 4u) u0[id] = t0[id] + cb0[0].x + cb0[1].x;\n\
                if (id == 7u) u0[7] = sizes[128];\n\
            }\n";
        let cs = gfx.shader(DEV_CREATE_COMPUTE_SHADER, code.as_bytes());
        call!(gfx.context, CTX_CS_SET_SHADER, cs => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_CS_SET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &srv => *const P; ());
        call!(gfx.context, CTX_CS_SET_CONSTANT_BUFFERS, 0u32 => u32, 1u32 => u32, &cb => *const P; ());
        let initial = 5u32;
        call!(gfx.context, CTX_CS_SET_UAVS, 0u32 => u32, 1u32 => u32, &uav => *const P, &initial => *const u32; ());
        call!(gfx.context, CTX_DISPATCH, 1u32 => u32, 1u32 => u32, 1u32 => u32; ());
        call!(gfx.context, CTX_COPY_STRUCTURE_COUNT, counts => P, 4u32 => u32, uav => P; ());
        assert_eq!(
            gfx.read_buffer(output, 32),
            [112, 113, 114, 115, 0, 0, 0, 32]
        );
        assert_eq!(gfx.read_buffer(counts, 16), [0, 13, 0, 0]);
        // Binding again with -1 keeps the count.
        let keep = u32::MAX;
        call!(gfx.context, CTX_CS_SET_UAVS, 0u32 => u32, 1u32 => u32, &uav => *const P, &keep => *const u32; ());
        call!(gfx.context, CTX_DISPATCH, 1u32 => u32, 1u32 => u32, 1u32 => u32; ());
        call!(gfx.context, CTX_COPY_STRUCTURE_COUNT, counts => P, 0u32 => u32, uav => P; ());
        assert_eq!(gfx.read_buffer(counts, 16), [21, 13, 0, 0]);
        for object in [cs, cb, uav, srv, counts, output, input] {
            release(object);
        }
    }
}

/// A geometry shader that sends on only the first triangle, in red.
fn first_triangle_in_red() -> String {
    format!(
        "geometry gs_main\noutputs 2\nextra gs_draw\ngeometry 3 3 3 1\nbuffer Params 30\nbuffer Indices 29\nbuffer StageIn 28\n\
         buffer StageOut 27\nbuffer Counts 26\n---\n{COMMON}{STAGE_PARAMS}\
         kernel void gs_main(uint2 id [[thread_position_in_grid]], constant StageParams& params [[buffer(30)]],\n\
             const device uchar* indices [[buffer(29)]], const device uint4* stage_in [[buffer(28)]],\n\
             device uint4* stage_out [[buffer(27)]], device uint* counts [[buffer(26)]]) {{\n\
             if (id.x >= params.count || id.y >= params.instances) return;\n\
             uint thread_index = id.y * params.count + id.x, written = 0u;\n\
             if (id.x == 0u) {{\n\
                 for (uint k = 0u; k < 3u; k++) {{\n\
                     uint slot = id.y * params.vertices + d3d_vertex(params, indices, id.x * 3u + k);\n\
                     stage_out[(thread_index * 3u + k) * 2u] = stage_in[slot * params.input_stride];\n\
                     stage_out[(thread_index * 3u + k) * 2u + 1u] = as_type<uint4>(float4(1, 0, 0, 1));\n\
                 }}\n\
                 written = 3u;\n\
             }}\n\
             counts[thread_index] = written;\n\
         }}\n\
         vertex Out gs_draw(uint vid [[vertex_id]], const device uint4* stage_out [[buffer(27)]], const device uint* counts [[buffer(26)]]) {{\n\
             Out o; bool used = vid % 3u < counts[vid / 3u];\n\
             o.position = used ? as_type<float4>(stage_out[vid * 2u]) : float4(2, 2, 2, 1);\n\
             o.color = as_type<float4>(stage_out[vid * 2u + 1u]); return o;\n\
         }}\n"
    )
}

#[test]
fn geometry_shaders_draw_what_they_emit() {
    let gfx = Gfx::new();
    unsafe {
        let (texture, rtv) = gfx.target(8, 8, RGBA8);
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &rtv => *const P, null_mut::<c_void>() => P; ());
        gfx.viewport(gfx.context, 8, 8);
        // A vertex the base vertex skips, then a quad of two triangles.
        let mut vertices = vec![Vertex {
            position: [9.0; 4],
            color: [0.0; 4],
        }];
        vertices.extend(quad(-1.0, 1.0, 1.0, -1.0, 0.5, [0.0, 0.0, 1.0, 1.0]));
        let mut objects = gfx.geometry_with(gfx.context, &vertices, &staged_vertex_shader());
        let indices: [u16; 6] = [0, 1, 2, 3, 4, 5];
        let ib = gfx.buffer(bytes_of(&indices), BIND_INDEX_BUFFER, USAGE_DEFAULT, 0);
        call!(gfx.context, CTX_IA_SET_INDEX_BUFFER, ib => P, R16_UINT => u32, 0u32 => u32; ());
        // Only the first triangle comes out, in red.
        let code = first_triangle_in_red();
        let gs = gfx.shader(DEV_CREATE_GEOMETRY_SHADER, code.as_bytes());
        let ps = gfx.shader(DEV_CREATE_PIXEL_SHADER, &color_shader());
        call!(gfx.context, CTX_GS_SET_SHADER, gs => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_PS_SET_SHADER, ps => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_DRAW_INDEXED, 6u32 => u32, 0u32 => u32, 1i32 => i32; ());
        let pixels = gfx.read(texture, 8, 8, RGBA8, 4);
        assert_eq!(pixel(&pixels, 8, 1, 1), [255, 0, 0, 255]);
        assert_eq!(pixel(&pixels, 8, 6, 6), [0, 0, 0, 0]);
        // The same draw with its arguments in a buffer.
        let black = [0.0f32; 4];
        call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, rtv => P, &black => *const [f32; 4]; ());
        let arguments: [u32; 6] = [0, 6, 1, 0, 1, 0];
        let args = gfx.buffer_desc(
            BufferDesc {
                ByteWidth: 24,
                Usage: USAGE_DEFAULT,
                BindFlags: 0,
                CPUAccessFlags: 0,
                MiscFlags: 0x10, // DRAWINDIRECT_ARGS
                StructureByteStride: 0,
            },
            bytes_of(&arguments),
        );
        call!(gfx.context, CTX_DRAW_INDEXED_INSTANCED_INDIRECT, args => P, 4u32 => u32; ());
        let pixels = gfx.read(texture, 8, 8, RGBA8, 4);
        assert_eq!(pixel(&pixels, 8, 1, 1), [255, 0, 0, 255]);
        assert_eq!(pixel(&pixels, 8, 6, 6), [0, 0, 0, 0]);
        // Without the geometry shader, both triangles are drawn as they are.
        call!(gfx.context, CTX_GS_SET_SHADER, null_mut::<c_void>() => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_DRAW_INDEXED, 6u32 => u32, 0u32 => u32, 1i32 => i32; ());
        let pixels = gfx.read(texture, 8, 8, RGBA8, 4);
        assert_eq!(pixel(&pixels, 8, 1, 1), [0, 0, 255, 255]);
        assert_eq!(pixel(&pixels, 8, 6, 6), [0, 0, 255, 255]);
        objects.extend([args, ib, gs, ps, rtv, texture]);
        for object in objects {
            release(object);
        }
    }
}

/// A geometry shader's indexed draw reads its indices on the CPU, so it
/// waits for the GPU to write them, but only for that: once they're
/// written, other GPU work doesn't hold up its draws.
#[test]
fn geometry_draws_in_a_pass_read_vertices_as_they_were_then() {
    let gfx = Gfx::new();
    unsafe {
        let (texture, rtv) = gfx.target(8, 8, RGBA8);
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &rtv => *const P, null_mut::<c_void>() => P; ());
        gfx.viewport(gfx.context, 8, 8);
        let whole = quad(-1.0, 1.0, 1.0, -1.0, 0.5, [0.0, 0.0, 1.0, 1.0]);
        let mut objects = gfx.geometry_with(gfx.context, &whole, &staged_vertex_shader());
        let gs = gfx.shader(
            DEV_CREATE_GEOMETRY_SHADER,
            first_triangle_in_red().as_bytes(),
        );
        let ps = gfx.shader(DEV_CREATE_PIXEL_SHADER, &color_shader());
        call!(gfx.context, CTX_PS_SET_SHADER, ps => P, null::<P>() => *const P, 0u32 => u32; ());
        let set_gs = |gs: P| call!(gfx.context, CTX_GS_SET_SHADER, gs => P, null::<P>() => *const P, 0u32 => u32; ());
        // Blue all over, the geometry shader's red triangle on top, then
        // blue again over the right half, all in one pass.
        let right = gfx.buffer(
            bytes_of(&quad(0.0, 1.0, 1.0, -1.0, 0.5, [0.0, 0.0, 1.0, 1.0])),
            BIND_VERTEX_BUFFER,
            USAGE_DEFAULT,
            0,
        );
        let stride = size_of::<Vertex>() as u32;
        let offset = 0u32;
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        set_gs(gs);
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        set_gs(null_mut());
        call!(gfx.context, CTX_IA_SET_VERTEX_BUFFERS, 0u32 => u32, 1u32 => u32, &right => *const P, &stride => *const u32, &offset => *const u32; ());
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        let pixels = gfx.read(texture, 8, 8, RGBA8, 4);
        assert_eq!(pixel(&pixels, 8, 1, 1), [255, 0, 0, 255], "the triangle");
        assert_eq!(pixel(&pixels, 8, 6, 1), [0, 0, 255, 255], "drawn over it");
        assert_eq!(pixel(&pixels, 8, 1, 6), [0, 0, 255, 255], "drawn before it");

        // The GPU writes the vertices just before a geometry draw, which
        // then reads what it wrote.
        call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, rtv => P, &[0.0f32; 4] => *const [f32; 4]; ());
        let offscreen = vec![
            Vertex {
                position: [9.0, 9.0, 0.5, 1.0],
                color: [0.0; 4],
            };
            6
        ];
        let vb = gfx.buffer(bytes_of(&offscreen), BIND_VERTEX_BUFFER, USAGE_DEFAULT, 0);
        let source = gfx.buffer(bytes_of(&whole), 0, USAGE_DEFAULT, 0);
        // The right half first, so a pass is open.
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        call!(gfx.context, CTX_COPY_RESOURCE, vb => P, source => P; ());
        call!(gfx.context, CTX_IA_SET_VERTEX_BUFFERS, 0u32 => u32, 1u32 => u32, &vb => *const P, &stride => *const u32, &offset => *const u32; ());
        set_gs(gs);
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        set_gs(null_mut());
        let pixels = gfx.read(texture, 8, 8, RGBA8, 4);
        assert_eq!(pixel(&pixels, 8, 1, 1), [255, 0, 0, 255]);
        assert_eq!(pixel(&pixels, 8, 1, 6), [0, 0, 0, 0]);
        objects.extend([texture, rtv, gs, ps, right, vb, source]);
        for object in objects {
            release(object);
        }
    }
}

/// A geometry shader that draws the first triangle in the color of its
/// texture 0's first pixel.
fn first_triangle_in_texture_color() -> String {
    first_triangle_in_red()
        .replace(
            "device uint* counts [[buffer(26)]]) {\n",
            "device uint* counts [[buffer(26)]], texture2d<float> t0 [[texture(0)]]) {\n",
        )
        .replace("float4(1, 0, 0, 1)", "t0.read(uint2(0, 0))")
}

#[test]
fn geometry_draws_see_texture_writes_before_them() {
    let gfx = Gfx::new();
    unsafe {
        let (texture, rtv) = gfx.target(8, 8, RGBA8);
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &rtv => *const P, null_mut::<c_void>() => P; ());
        gfx.viewport(gfx.context, 8, 8);
        let whole = quad(-1.0, 1.0, 1.0, -1.0, 0.5, [0.0, 0.0, 1.0, 1.0]);
        let mut objects = gfx.geometry_with(gfx.context, &whole, &staged_vertex_shader());
        let gs = gfx.shader(
            DEV_CREATE_GEOMETRY_SHADER,
            first_triangle_in_texture_color().as_bytes(),
        );
        let ps = gfx.shader(DEV_CREATE_PIXEL_SHADER, &color_shader());
        call!(gfx.context, CTX_PS_SET_SHADER, ps => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_GS_SET_SHADER, gs => P, null::<P>() => *const P, 0u32 => u32; ());
        // The color the geometry shader reads, green to start with.
        let (color, color_rtv) = gfx.target(1, 1, RGBA8);
        let green = [0.0f32, 1.0, 0.0, 1.0];
        call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, color_rtv => P, &green => *const [f32; 4]; ());
        let mut srv = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_SRV, color => P, null::<c_void>() => *const c_void, &mut srv => *mut P; i32),
            0
        );
        call!(gfx.context, CTX_GS_SET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &srv => *const P; ());
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        // An upload after that draw, then a draw that must see it.
        let red = [255u8, 0, 0, 255];
        call!(gfx.context, CTX_UPDATE_SUBRESOURCE, color => P, 0u32 => u32, null::<Box3>() => *const Box3, red.as_ptr() => *const u8, 4u32 => u32, 4u32 => u32; ());
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        let pixels = gfx.read(texture, 8, 8, RGBA8, 4);
        assert_eq!(pixel(&pixels, 8, 1, 1), red, "the upload");
        // A clear, which waits for a pass, then a draw that must see it.
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        let blue = [0.0f32, 0.0, 1.0, 1.0];
        call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, color_rtv => P, &blue => *const [f32; 4]; ());
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        let pixels = gfx.read(texture, 8, 8, RGBA8, 4);
        assert_eq!(pixel(&pixels, 8, 1, 1), [0, 0, 255, 255], "the clear");
        assert_eq!(pixel(&pixels, 8, 6, 6), [0, 0, 0, 0]);
        objects.extend([texture, rtv, gs, ps, color, color_rtv, srv]);
        for object in objects {
            release(object);
        }
    }
}

#[test]
fn geometry_draws_wait_only_for_writes_to_their_indices() {
    let gfx = Gfx::new();
    unsafe {
        let (texture, rtv) = gfx.target(8, 8, RGBA8);
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &rtv => *const P, null_mut::<c_void>() => P; ());
        gfx.viewport(gfx.context, 8, 8);
        let mut vertices = vec![Vertex {
            position: [9.0; 4],
            color: [0.0; 4],
        }];
        vertices.extend(quad(-1.0, 1.0, 1.0, -1.0, 0.5, [0.0, 0.0, 1.0, 1.0]));
        let mut objects = gfx.geometry_with(gfx.context, &vertices, &staged_vertex_shader());
        // The GPU copies the indices into the index buffer.
        let indices: [u16; 6] = [0, 1, 2, 3, 4, 5];
        let source = gfx.buffer(bytes_of(&indices), 0, USAGE_DEFAULT, 0);
        let ib = gfx.buffer(&[0; 12], BIND_INDEX_BUFFER, USAGE_DEFAULT, 0);
        call!(gfx.context, CTX_COPY_RESOURCE, ib => P, source => P; ());
        call!(gfx.context, CTX_IA_SET_INDEX_BUFFER, ib => P, R16_UINT => u32, 0u32 => u32; ());
        let gs = gfx.shader(
            DEV_CREATE_GEOMETRY_SHADER,
            first_triangle_in_red().as_bytes(),
        );
        let ps = gfx.shader(DEV_CREATE_PIXEL_SHADER, &color_shader());
        call!(gfx.context, CTX_GS_SET_SHADER, gs => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_PS_SET_SHADER, ps => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_DRAW_INDEXED, 6u32 => u32, 0u32 => u32, 1i32 => i32; ());
        let pixels = gfx.read(texture, 8, 8, RGBA8, 4);
        assert_eq!(pixel(&pixels, 8, 1, 1), [255, 0, 0, 255]);
        assert_eq!(pixel(&pixels, 8, 6, 6), [0, 0, 0, 0]);

        // A slow dispatch that doesn't touch the indices.
        let busy = gfx.buffer_desc(
            BufferDesc {
                ByteWidth: 16,
                Usage: USAGE_DEFAULT,
                BindFlags: BIND_UNORDERED_ACCESS,
                CPUAccessFlags: 0,
                MiscFlags: MISC_BUFFER_STRUCTURED,
                StructureByteStride: 4,
            },
            &[0; 16],
        );
        let uav_desc: [u32; 5] = [0, 1, 0, 4, 0];
        let mut uav = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_UAV, busy => P, &uav_desc => *const [u32; 5], &mut uav => *mut P; i32),
            0
        );
        let rounds = gfx.buffer(
            bytes_of(&[BUSY_ROUNDS, 1, 0, 0]),
            BIND_CONSTANT_BUFFER,
            USAGE_DEFAULT,
            0,
        );
        let code = "compute cs_main 1 1 1\nbuffer Uav 0 29\ncb 0 16\n---\n\
            #include <metal_stdlib>\nusing namespace metal;\n\
            kernel void cs_main(device uint* u0 [[buffer(29)]], constant uint4* cb0 [[buffer(0)]]) {\n\
                uint x = cb0[0].y;\n\
                for (uint i = 0u; i < cb0[0].x; i++) x = x * 1664525u + 1013904223u;\n\
                u0[0] = x;\n\
            }\n";
        let cs = gfx.shader(DEV_CREATE_COMPUTE_SHADER, code.as_bytes());
        call!(gfx.context, CTX_CS_SET_SHADER, cs => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_CS_SET_CONSTANT_BUFFERS, 0u32 => u32, 1u32 => u32, &rounds => *const P; ());
        call!(gfx.context, CTX_CS_SET_UAVS, 0u32 => u32, 1u32 => u32, &uav => *const P, null::<u32>() => *const u32; ());
        call!(gfx.context, CTX_DISPATCH, 1u32 => u32, 1u32 => u32, 1u32 => u32; ());
        // Two draws, so the second finds the indices used by work that
        // hasn't run: they're only read, so neither draw waits for it.
        let start = std::time::Instant::now();
        for _ in 0..2 {
            call!(gfx.context, CTX_DRAW_INDEXED, 6u32 => u32, 0u32 => u32, 1i32 => i32; ());
        }
        caught_up(&gfx);
        let drawn = start.elapsed();
        gfx.read_buffer(busy, 4);
        let done = start.elapsed();
        assert!(
            drawn * 4 < done,
            "the draws took {drawn:?}, waiting for a dispatch that finished after {done:?}"
        );
        // But a GPU write to the indices behind the slow dispatch is waited for.
        call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, rtv => P, &[0.0f32; 4] => *const [f32; 4]; ());
        call!(gfx.context, CTX_DISPATCH, 1u32 => u32, 1u32 => u32, 1u32 => u32; ());
        let second_first: [u16; 6] = [3, 4, 5, 0, 1, 2];
        let source2 = gfx.buffer(bytes_of(&second_first), 0, USAGE_DEFAULT, 0);
        call!(gfx.context, CTX_COPY_RESOURCE, ib => P, source2 => P; ());
        let start = std::time::Instant::now();
        call!(gfx.context, CTX_DRAW_INDEXED, 6u32 => u32, 0u32 => u32, 1i32 => i32; ());
        caught_up(&gfx);
        let drawn = start.elapsed();
        gfx.read_buffer(busy, 4);
        let done = start.elapsed();
        assert!(
            drawn * 2 > done,
            "the draw took {drawn:?}, not waiting for indices written after {done:?}"
        );
        let pixels = gfx.read(texture, 8, 8, RGBA8, 4);
        assert_eq!(pixel(&pixels, 8, 1, 1), [0, 0, 0, 0]);
        assert_eq!(pixel(&pixels, 8, 6, 6), [255, 0, 0, 255]);
        objects.extend([
            cs, rounds, uav, busy, gs, ps, ib, source, source2, rtv, texture,
        ]);
        for object in objects {
            release(object);
        }
    }
}

/// A staged draw's vertex and geometry shaders can run before the rest of
/// the command buffer, but not when that part writes what they read.
#[test]
fn staged_draws_read_what_the_gpu_wrote_before_them() {
    let gfx = Gfx::new();
    unsafe {
        let (texture, rtv) = gfx.target(8, 8, RGBA8);
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &rtv => *const P, null_mut::<c_void>() => P; ());
        gfx.viewport(gfx.context, 8, 8);
        // The first triangle covers the top left, then the bottom right.
        let vertices = quad(-1.0, 1.0, 1.0, -1.0, 0.5, [0.0, 0.0, 1.0, 1.0]);
        let turned = quad(1.0, -1.0, -1.0, 1.0, 0.5, [0.0, 0.0, 1.0, 1.0]);
        let mut objects = gfx.geometry_with(gfx.context, &vertices, &staged_vertex_shader());
        let vb = objects[2];
        let source = gfx.buffer(bytes_of(&turned), 0, USAGE_DEFAULT, 0);
        let gs = gfx.shader(
            DEV_CREATE_GEOMETRY_SHADER,
            first_triangle_in_red().as_bytes(),
        );
        let ps = gfx.shader(DEV_CREATE_PIXEL_SHADER, &color_shader());
        call!(gfx.context, CTX_GS_SET_SHADER, gs => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_PS_SET_SHADER, ps => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        // The GPU copies new vertices in, after the draw used the old ones.
        call!(gfx.context, CTX_COPY_RESOURCE, vb => P, source => P; ());
        call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, rtv => P, &[0.0f32; 4] => *const [f32; 4]; ());
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        let pixels = gfx.read(texture, 8, 8, RGBA8, 4);
        assert_eq!(pixel(&pixels, 8, 1, 1), [0, 0, 0, 0]);
        assert_eq!(pixel(&pixels, 8, 6, 6), [255, 0, 0, 255]);
        objects.extend([gs, ps, source, rtv, texture]);
        for object in objects {
            release(object);
        }
    }
}

/// Waits until the context's encoding thread has run every call so far,
/// but not for the GPU. Mapping a texture the CPU can't map fails, after
/// waiting for the thread like any map it can't answer straight away.
unsafe fn caught_up(gfx: &Gfx) {
    unsafe {
        let texture = gfx.texture(
            tex_desc(4, 4, RGBA8, BIND_SHADER_RESOURCE, USAGE_DEFAULT, 0),
            &[],
        );
        let mut mapped = MappedSubresource {
            pData: null_mut(),
            RowPitch: 0,
            DepthPitch: 0,
        };
        let result = call!(gfx.context, CTX_MAP, texture => P, 0u32 => u32, MAP_READ => u32, 0u32 => u32, &mut mapped => *mut MappedSubresource; i32);
        assert_ne!(result, 0);
        release(texture);
    }
}

/// How many rounds the slow dispatch above runs: long enough that waiting
/// for it shows.
const BUSY_ROUNDS: u32 = 1 << 24;

#[test]
fn hull_and_domain_shaders_tessellate_patches() {
    let gfx = Gfx::new();
    unsafe {
        let (texture, rtv) = gfx.target(8, 8, RGBA8);
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &rtv => *const P, null_mut::<c_void>() => P; ());
        gfx.viewport(gfx.context, 8, 8);
        // The quad's first triangle, as a patch of three control points.
        let vertices = quad(-1.0, 1.0, 1.0, -1.0, 0.5, [0.0, 0.0, 1.0, 1.0]);
        let mut objects = gfx.geometry_with(gfx.context, &vertices[..3], &staged_vertex_shader());
        call!(gfx.context, CTX_IA_SET_PRIMITIVE_TOPOLOGY, PATCH_LIST_3 => u32; ());
        let hull = format!(
            "hull hs_main\noutputs 1\ntessellation 2 1 3 3 3 64 1\nbuffer Params 30\nbuffer Indices 29\nbuffer StageIn 28\n\
             buffer StageOut 27\nbuffer Patches 26\nbuffer TessFactors 25\n---\n{COMMON}{STAGE_PARAMS}\
             kernel void hs_main(uint2 id [[thread_position_in_grid]], constant StageParams& params [[buffer(30)]],\n\
                 const device uchar* indices [[buffer(29)]], const device uint4* stage_in [[buffer(28)]],\n\
                 device uint4* stage_out [[buffer(27)]], device uint4* patches [[buffer(26)]], device half* factors [[buffer(25)]]) {{\n\
                 if (id.x >= params.count || id.y >= params.instances) return;\n\
                 uint patch = id.y * params.count + id.x;\n\
                 for (uint k = 0u; k < 3u; k++) {{\n\
                     uint slot = id.y * params.vertices + d3d_vertex(params, indices, id.x * 3u + k);\n\
                     stage_out[patch * 3u + k] = stage_in[slot * params.input_stride];\n\
                 }}\n\
                 patches[patch] = as_type<uint4>(float4(0, 1, 0, 1));\n\
                 for (uint i = 0u; i < 4u; i++) factors[patch * 4u + i] = half(2.0f);\n\
             }}\n"
        );
        let domain = format!(
            "domain ds_main\noutputs 2\ntessellation 2 0 0 3 3 64 1\nbuffer Params 30\nbuffer StageIn 29\nbuffer Patches 28\n---\n{COMMON}{STAGE_PARAMS}\
             [[patch(triangle)]] vertex Out ds_main(uint patch_id [[patch_id]], float3 domain [[position_in_patch]], uint iid [[instance_id]],\n\
                 constant StageParams& params [[buffer(30)]], const device uint4* stage_in [[buffer(29)]],\n\
                 const device uint4* patches [[buffer(28)]]) {{\n\
                 uint patch = iid * params.count + patch_id;\n\
                 Out o; o.position = float4(0);\n\
                 for (uint k = 0u; k < 3u; k++) o.position += domain[k] * as_type<float4>(stage_in[(patch * 3u + k) * params.input_stride]);\n\
                 o.color = as_type<float4>(patches[patch * params.patch_stride]); return o;\n\
             }}\n"
        );
        let hs = gfx.shader(DEV_CREATE_HULL_SHADER, hull.as_bytes());
        let ds = gfx.shader(DEV_CREATE_DOMAIN_SHADER, domain.as_bytes());
        let ps = gfx.shader(DEV_CREATE_PIXEL_SHADER, &color_shader());
        call!(gfx.context, CTX_HS_SET_SHADER, hs => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_DS_SET_SHADER, ds => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_PS_SET_SHADER, ps => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_DRAW, 3u32 => u32, 0u32 => u32; ());
        let pixels = gfx.read(texture, 8, 8, RGBA8, 4);
        assert_eq!(pixel(&pixels, 8, 1, 1), [0, 255, 0, 255]);
        assert_eq!(pixel(&pixels, 8, 6, 6), [0, 0, 0, 0]);
        objects.extend([hs, ds, ps, rtv, texture]);
        for object in objects {
            release(object);
        }
    }
}

/// Reads POSITION and COLOR as `vertex_shader` does, and also TEXCOORD0 and
/// TEXCOORD1, which the input layout doesn't have. Direct3D gives those
/// zeros, so the color comes out unchanged.
fn extra_inputs_shader() -> Vec<u8> {
    format!(
        "vertex vs_extra\nPOSITION 0 0\nCOLOR 0 1\nTEXCOORD 0 2\nTEXCOORD 1 3\n---\n{COMMON}\
         struct In {{ float4 position [[attribute(0)]]; float4 color [[attribute(1)]]; float4 uv [[attribute(2)]]; uint4 id [[attribute(3)]]; }};\n\
         vertex Out vs_extra(In input [[stage_in]]) {{ Out o; o.position = input.position; o.color = input.color + input.uv + float4(input.id); return o; }}\n"
    )
    .into_bytes()
}

/// Clears an 8x8 target to black, draws a quad over it in `color` and
/// returns the middle pixel.
fn draw_quad(gfx: &Gfx, vs_code: &[u8], names: [&std::ffi::CStr; 2], ps_code: &[u8]) -> [u8; 4] {
    unsafe {
        let (texture, view) = gfx.target(8, 8, RGBA8);
        let vertices = quad(-1.0, 1.0, 1.0, -1.0, 0.5, [0.0, 1.0, 0.0, 1.0]);
        let objects = gfx.geometry_named(gfx.context, &vertices, vs_code, names);
        let ps = gfx.shader(DEV_CREATE_PIXEL_SHADER, ps_code);
        call!(gfx.context, CTX_PS_SET_SHADER, ps => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &view => *const P, null_mut::<c_void>() => P; ());
        gfx.viewport(gfx.context, 8, 8);
        let black = [0.0f32, 0.0, 0.0, 1.0];
        call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, view => P, &black => *const [f32; 4]; ());
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        let pixels = gfx.read(texture, 8, 8, RGBA8, 4);
        for object in objects.into_iter().chain([ps, view, texture]) {
            release(object);
        }
        pixel(&pixels, 8, 4, 4)
    }
}

const GREEN: [u8; 4] = [0, 255, 0, 255];

#[test]
fn vertex_inputs_the_layout_lacks_read_zeros() {
    let gfx = Gfx::new();
    let names = [c"POSITION", c"COLOR"];
    let drawn = draw_quad(&gfx, &extra_inputs_shader(), names, &color_shader());
    assert_eq!(drawn, GREEN);
}

#[test]
fn vertex_inputs_named_like_system_values_read_the_layout() {
    // Some of the game's shaders read a plain input named SV_Position.
    let code = format!(
        "vertex vs_sv\nCOLOR 0 0\nCOLOR 1 1\nSV_Position 0 2\n---\n{COMMON}\
         struct In {{ float4 color [[attribute(0)]]; float4 more [[attribute(1)]]; float4 position [[attribute(2)]]; }};\n\
         vertex Out vs_sv(In input [[stage_in]]) {{ Out o; o.position = input.position; o.color = input.color + input.more; return o; }}\n"
    )
    .into_bytes();
    let gfx = Gfx::new();
    let drawn = draw_quad(&gfx, &code, [c"SV_POSITION", c"COLOR"], &color_shader());
    assert_eq!(drawn, GREEN);
}

/// A pixel shader that draws the vertex color, with `tag` in its source so
/// it's a shader no other test makes.
fn tagged_shader(tag: &str) -> Vec<u8> {
    format!(
        "pixel ps_color\n---\n// {tag} {}\n{COMMON}fragment float4 ps_color(Out input [[stage_in]]) {{ return input.color; }}\n",
        std::process::id()
    )
    .into_bytes()
}

/// The files in the test cache that hold `text`.
fn cached_files_with(text: &[u8]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut folders = vec![test_cache().clone()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                folders.push(path);
            } else if std::fs::read(&path)
                .is_ok_and(|data| data.windows(text.len()).any(|w| w == text))
            {
                found.push(path);
            }
        }
    }
    found
}

#[test]
fn shader_translations_are_kept_on_disk() {
    let names = [c"POSITION", c"COLOR"];
    let tag = format!("kept on disk {:?}", std::time::SystemTime::now());
    let code = tagged_shader(&tag);
    // The first device translates it and writes the translation.
    let first = Gfx::new();
    assert_eq!(draw_quad(&first, &vertex_shader(), names, &code), GREEN);
    assert_eq!(translations(&code), 1);
    let files = cached_files_with(tag.as_bytes());
    assert_eq!(files.len(), 1, "{files:?}");
    // A new device, as on the next start, reads it back.
    let second = Gfx::new();
    assert_eq!(draw_quad(&second, &vertex_shader(), names, &code), GREEN);
    assert_eq!(translations(&code), 1);
    // A damaged file is translated again, and replaced.
    let data = std::fs::read(&files[0]).unwrap();
    std::fs::write(&files[0], &data[..data.len() / 2]).unwrap();
    let third = Gfx::new();
    assert_eq!(draw_quad(&third, &vertex_shader(), names, &code), GREEN);
    assert_eq!(translations(&code), 2);
    assert_eq!(std::fs::read(&files[0]).unwrap(), data);
}

#[test]
fn many_shaders_compile_in_the_background() {
    // Creating them only queues them. Each draw waits for its own, or
    // compiles it if no background thread has started it.
    let gfx = Gfx::new();
    let tag = format!("background {:?}", std::time::SystemTime::now());
    let shaders: Vec<Vec<u8>> = (0..48)
        .map(|i| tagged_shader(&format!("{tag} {i}")))
        .collect();
    let made: Vec<P> = shaders
        .iter()
        .map(|code| gfx.shader(DEV_CREATE_PIXEL_SHADER, code))
        .collect();
    for code in shaders.iter().rev() {
        let drawn = draw_quad(&gfx, &vertex_shader(), [c"POSITION", c"COLOR"], code);
        assert_eq!(drawn, GREEN);
        assert_eq!(translations(code), 1);
    }
    for shader in made {
        release(shader);
    }
}

#[test]
fn staged_shaders_draw_from_their_kept_translations() {
    // The second time, each device reads every shader's translation from
    // disk, with its tessellation and geometry settings.
    for _ in 0..2 {
        geometry_shaders_draw_what_they_emit();
        hull_and_domain_shaders_tessellate_patches();
    }
    let staged = staged_vertex_shader();
    assert!(translations(&staged) >= 1);
    assert!(!cached_files_with(b"vs_buffer").is_empty());
}

fn srv_of(gfx: &Gfx, resource: P, desc: Option<&[u32; 6]>) -> P {
    let mut view = null_mut();
    let desc = desc.map_or(null(), |d| d as *const [u32; 6]);
    let result = unsafe {
        call!(gfx.device, DEV_CREATE_SRV, resource => P, desc => *const [u32; 6], &mut view => *mut P; i32)
    };
    assert_eq!(result, 0, "CreateShaderResourceView");
    view
}

#[test]
fn empty_and_inverted_boxes_change_nothing() {
    let gfx = Gfx::new();
    unsafe {
        let red = [[255u8, 0, 0, 255]; 16];
        let blue = [[0u8, 0, 255, 255]; 16];
        let init = |data: &[[u8; 4]; 16]| SubresourceData {
            pSysMem: data.as_ptr().cast(),
            SysMemPitch: 16,
            SysMemSlicePitch: 0,
        };
        let texture = gfx.texture(
            tex_desc(4, 4, RGBA8, BIND_SHADER_RESOURCE, USAGE_DEFAULT, 0),
            &[init(&red)],
        );
        let staging = gfx.texture(
            tex_desc(4, 4, RGBA8, 0, USAGE_STAGING, CPU_READ | CPU_WRITE),
            &[init(&red)],
        );
        let boxes = [
            // Empty in depth only: Direct3D writes nothing, not one slice.
            Box3 {
                left: 0,
                top: 0,
                front: 0,
                right: 4,
                bottom: 4,
                back: 0,
            },
            Box3 {
                left: 3,
                top: 0,
                front: 0,
                right: 1,
                bottom: 4,
                back: 1,
            },
            Box3 {
                left: 0,
                top: 3,
                front: 0,
                right: 4,
                bottom: 1,
                back: 1,
            },
        ];
        let mut deferred = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_DEFERRED_CONTEXT, 0u32 => u32, &mut deferred => *mut P; i32),
            0
        );
        for region in &boxes {
            for target in [texture, staging] {
                for context in [gfx.context, deferred] {
                    call!(context, CTX_UPDATE_SUBRESOURCE, target => P, 0u32 => u32, region => *const Box3,
                        blue.as_ptr() => *const [u8; 4], 16u32 => u32, 64u32 => u32; ());
                }
            }
            call!(gfx.context, CTX_COPY_SUBRESOURCE_REGION, texture => P, 0u32 => u32, 0u32 => u32, 0u32 => u32, 0u32 => u32,
                staging => P, 0u32 => u32, region => *const Box3; ());
            call!(gfx.context, CTX_COPY_SUBRESOURCE_REGION, staging => P, 0u32 => u32, 0u32 => u32, 0u32 => u32, 0u32 => u32,
                texture => P, 0u32 => u32, region => *const Box3; ());
        }
        let mut list = null_mut();
        assert_eq!(
            call!(deferred, CTX_FINISH_COMMAND_LIST, 0i32 => i32, &mut list => *mut P; i32),
            0
        );
        call!(gfx.context, CTX_EXECUTE_COMMAND_LIST, list => P, 0i32 => i32; ());
        for target in [texture, staging] {
            let pixels = gfx.read(target, 4, 4, RGBA8, 4);
            assert!(
                pixels.chunks(4).all(|p| p == [255, 0, 0, 255]),
                "{pixels:?}"
            );
        }
        // A copy that runs past the destination's edge is cut there.
        let source = gfx.texture(
            tex_desc(4, 4, RGBA8, BIND_SHADER_RESOURCE, USAGE_DEFAULT, 0),
            &[init(&blue)],
        );
        call!(gfx.context, CTX_COPY_SUBRESOURCE_REGION, texture => P, 0u32 => u32, 2u32 => u32, 3u32 => u32, 0u32 => u32,
            source => P, 0u32 => u32, null::<Box3>() => *const Box3; ());
        call!(gfx.context, CTX_COPY_SUBRESOURCE_REGION, staging => P, 0u32 => u32, 3u32 => u32, 2u32 => u32, 0u32 => u32,
            source => P, 0u32 => u32, null::<Box3>() => *const Box3; ());
        let pixels = gfx.read(texture, 4, 4, RGBA8, 4);
        assert_eq!(pixel(&pixels, 4, 3, 3), [0, 0, 255, 255]);
        assert_eq!(pixel(&pixels, 4, 1, 3), [255, 0, 0, 255]);
        assert_eq!(pixel(&pixels, 4, 3, 2), [255, 0, 0, 255]);
        let pixels = gfx.read(staging, 4, 4, RGBA8, 4);
        assert_eq!(pixel(&pixels, 4, 3, 3), [0, 0, 255, 255]);
        assert_eq!(pixel(&pixels, 4, 2, 3), [255, 0, 0, 255]);
        for object in [list, deferred, source, staging, texture] {
            release(object);
        }
    }
}

/// A COM object that, when released, sets private data on the object
/// holding it, as an object that keeps a name on its owner might.
#[repr(C)]
struct Renamer {
    vtbl: *const [usize; 3],
    holder: P,
    refs: std::sync::atomic::AtomicU32,
}

const FREED_GUID: &str = "1b6b5cf0-31c2-4c5b-9b69-7f1d0f6d0a01";

unsafe extern "win64" fn renamer_query(_this: P, _iid: *const c_void, out: *mut P) -> i32 {
    unsafe { *out = null_mut() };
    0x80004002u32 as i32
}

unsafe extern "win64" fn renamer_add_ref(this: *mut Renamer) -> u32 {
    unsafe {
        (*this)
            .refs
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1
    }
}

unsafe extern "win64" fn renamer_release(this: *mut Renamer) -> u32 {
    unsafe {
        let left = (*this)
            .refs
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed)
            - 1;
        let guid = guid_of(FREED_GUID);
        let name = b"freed";
        let result = call!((*this).holder, CHILD_SET_PRIVATE_DATA, &guid => *const [u8; 16], 5u32 => u32, name.as_ptr() => *const u8; i32);
        assert_eq!(result, 0);
        left
    }
}

#[test]
fn released_private_interfaces_can_set_private_data() {
    let gfx = Gfx::new();
    let buffer = gfx.buffer(&[0u8; 16], BIND_VERTEX_BUFFER, USAGE_DEFAULT, 0) as usize;
    let (done, finished) = std::sync::mpsc::channel();
    // Locking the private data again from Release used to hang or crash,
    // so this runs on a thread of its own.
    std::thread::spawn(move || unsafe {
        let buffer = buffer as P;
        let vtbl: &'static [usize; 3] = Box::leak(Box::new([
            renamer_query as *const () as usize,
            renamer_add_ref as *const () as usize,
            renamer_release as *const () as usize,
        ]));
        let renamer: &'static Renamer = Box::leak(Box::new(Renamer {
            vtbl,
            holder: buffer,
            refs: 1.into(),
        }));
        let object = renamer as *const Renamer as P;
        let guid = guid_of("6a3b9e3e-4f86-4a4e-9a4b-0b7b6c0b1e02");
        call!(buffer, CHILD_SET_PRIVATE_DATA_INTERFACE, &guid => *const [u8; 16], object => P; i32);
        call!(buffer, CHILD_SET_PRIVATE_DATA_INTERFACE, &guid => *const [u8; 16], null_mut::<c_void>() => P; i32);
        let mut name = [0u8; 5];
        let mut size = 5u32;
        let freed = guid_of(FREED_GUID);
        let result = call!(buffer, CHILD_GET_PRIVATE_DATA, &freed => *const [u8; 16], &mut size => *mut u32, name.as_mut_ptr() => *mut u8; i32);
        done.send((
            result,
            name,
            renamer.refs.load(std::sync::atomic::Ordering::Relaxed),
        ))
        .unwrap();
    });
    let (result, name, refs) = finished
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("SetPrivateData from Release didn't finish");
    assert_eq!((result, &name, refs), (0, b"freed", 1));
    release(buffer as P);
}

/// Like [`renamer_add_ref`], and sets private data on the holder too.
unsafe extern "win64" fn naming_add_ref(this: *mut Renamer) -> u32 {
    unsafe {
        let guid = guid_of(FREED_GUID);
        let name = b"added";
        let result = call!((*this).holder, CHILD_SET_PRIVATE_DATA, &guid => *const [u8; 16], 5u32 => u32, name.as_ptr() => *const u8; i32);
        assert_eq!(result, 0);
        renamer_add_ref(this)
    }
}

#[test]
fn private_interfaces_add_ref_while_their_holder_is_unlocked() {
    let gfx = Gfx::new();
    let buffer = gfx.buffer(&[0u8; 16], BIND_VERTEX_BUFFER, USAGE_DEFAULT, 0) as usize;
    let (done, finished) = std::sync::mpsc::channel();
    // GetPrivateData used to call AddRef with the private data locked, so
    // this runs on a thread of its own in case it hangs.
    std::thread::spawn(move || unsafe {
        let buffer = buffer as P;
        let vtbl: &'static [usize; 3] = Box::leak(Box::new([
            renamer_query as *const () as usize,
            naming_add_ref as *const () as usize,
            renamer_release as *const () as usize,
        ]));
        let renamer: &'static Renamer = Box::leak(Box::new(Renamer {
            vtbl,
            holder: buffer,
            refs: 1.into(),
        }));
        let object = renamer as *const Renamer as P;
        let guid = guid_of("6a3b9e3e-4f86-4a4e-9a4b-0b7b6c0b1e03");
        call!(buffer, CHILD_SET_PRIVATE_DATA_INTERFACE, &guid => *const [u8; 16], object => P; i32);
        let mut read: P = null_mut();
        let mut size = size_of::<P>() as u32;
        let result = call!(buffer, CHILD_GET_PRIVATE_DATA, &guid => *const [u8; 16], &mut size => *mut u32, &mut read => *mut P; i32);
        let refs = renamer.refs.load(std::sync::atomic::Ordering::Relaxed);
        done.send((result, read as usize, object as usize, refs))
            .unwrap();
    });
    let (result, read, object, refs) = finished
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("GetPrivateData of an interface whose AddRef sets private data didn't finish");
    // Ours, the buffer's and the one GetPrivateData gave.
    assert_eq!((result, read, refs), (0, object, 3));
    release(buffer as P);
}

#[test]
fn draws_read_textures_cleared_while_another_pass_is_open() {
    let gfx = Gfx::new();
    unsafe {
        let (a, a_rtv) = gfx.target(8, 8, RGBA8);
        let (b, b_rtv) = gfx.target(8, 8, RGBA8);
        let b_srv = srv_of(&gfx, b, None);
        let blue = [0.0f32, 0.0, 1.0, 1.0];
        call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, b_rtv => P, &blue => *const [f32; 4]; ());
        // The vertex color is where texture_shader samples.
        let vertices = quad(-1.0, 1.0, 1.0, -1.0, 0.5, [0.5, 0.5, 0.0, 1.0]);
        let objects = gfx.geometry(gfx.context, &vertices);
        let color = gfx.shader(DEV_CREATE_PIXEL_SHADER, &color_shader());
        let sample = gfx.shader(DEV_CREATE_PIXEL_SHADER, &texture_shader());
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &a_rtv => *const P, null_mut::<c_void>() => P; ());
        gfx.viewport(gfx.context, 8, 8);
        call!(gfx.context, CTX_PS_SET_SHADER, color => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        // A's pass is open, and B's clear waits for a pass of B's.
        let red = [1.0f32, 0.0, 0.0, 1.0];
        call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, b_rtv => P, &red => *const [f32; 4]; ());
        call!(gfx.context, CTX_PS_SET_SHADER, sample => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_PS_SET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &b_srv => *const P; ());
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        let pixels = gfx.read(a, 8, 8, RGBA8, 4);
        assert_eq!(pixel(&pixels, 8, 4, 4), [255, 0, 0, 255]);
        for object in objects
            .into_iter()
            .chain([sample, color, b_srv, b_rtv, b, a_rtv, a])
        {
            release(object);
        }
    }
}

fn spot(width: u32, samples: u32, resource: usize, bytes: Option<u32>) -> ClearSpot {
    ClearSpot {
        size: [width, width, samples, 1],
        resource,
        bytes,
    }
}

#[test]
fn clears_of_alike_targets_share_a_pass() {
    let color = |texture| spot(8, 1, texture, Some(4));
    let depth = |texture| spot(8, 1, texture, None);
    assert_eq!(
        clear_groups(&[color(1), color(2), depth(3), color(4)]),
        [vec![0, 1, 2, 3]]
    );
    // A pass has one depth target.
    assert_eq!(clear_groups(&[depth(1), depth(2)]), [vec![0], vec![1]]);
    // Its targets are alike in size and layers.
    let mut layered = color(3);
    layered.size[3] = 6;
    assert_eq!(
        clear_groups(&[color(1), spot(4, 1, 2, Some(4)), layered, color(4)]),
        [vec![0, 3], vec![1], vec![2]]
    );
    // Never one resource twice, as through views of two formats, which
    // would overlap.
    assert_eq!(clear_groups(&[color(1), color(1)]), [vec![0], vec![1]]);
    // A clear runs after the earlier clears of its resource, as Direct3D's
    // do, so a later view's clear wins where they overlap.
    let small = |resource| spot(4, 1, resource, Some(4));
    assert_eq!(
        clear_groups(&[small(2), color(1), small(1)]),
        [vec![0], vec![1], vec![2]]
    );
    assert_eq!(
        clear_groups(&[color(1), small(2), small(1)]),
        [vec![0], vec![1, 2]]
    );
    // Eight color slots, and what fits in tile memory.
    let many: Vec<_> = (0..9).map(|i| spot(8, 1, i, Some(1))).collect();
    assert_eq!(clear_groups(&many), [(0..8).collect::<Vec<_>>(), vec![8]]);
    let wide: Vec<_> = (0..5).map(|i| spot(8, 1, i, Some(8))).collect();
    assert_eq!(clear_groups(&wide), [vec![0, 1, 2, 3], vec![4]]);
    // Multisampled targets are cleared alone.
    assert_eq!(
        clear_groups(&[spot(8, 4, 1, Some(4)), spot(8, 4, 2, Some(4))]),
        [vec![0], vec![1]]
    );
}

#[test]
fn clears_that_share_a_pass_each_clear_their_target() {
    let gfx = Gfx::new();
    unsafe {
        let colors = [
            [1.0f32, 0.0, 0.0, 1.0],
            [0.0, 1.0, 0.0, 1.0],
            [0.0, 0.0, 1.0, 1.0],
        ];
        let targets: Vec<(P, P)> = (0..3).map(|_| gfx.target(8, 8, RGBA8)).collect();
        let (small, small_rtv) = gfx.target(4, 4, RGBA8);
        let depth = gfx.texture(
            tex_desc(8, 8, D32_FLOAT, BIND_DEPTH_STENCIL, USAGE_DEFAULT, 0),
            &[],
        );
        let mut dsv = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_DSV, depth => P, null::<c_void>() => *const c_void, &mut dsv => *mut P; i32),
            0
        );
        for ((_, rtv), color) in targets.iter().zip(&colors) {
            call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, *rtv => P, color => *const [f32; 4]; ());
        }
        let white = [1.0f32; 4];
        call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, small_rtv => P, &white => *const [f32; 4]; ());
        call!(gfx.context, CTX_CLEAR_DEPTH_STENCIL_VIEW, dsv => P, 1u32 => u32, 0.25f32 => f32, 0u8 => u8; ());
        // A draw of nothing, which starts no pass, and leaves them waiting.
        let objects = gfx.geometry(gfx.context, &quad(-1.0, 1.0, 1.0, -1.0, 0.5, white));
        let ps = gfx.shader(DEV_CREATE_PIXEL_SHADER, &color_shader());
        call!(gfx.context, CTX_PS_SET_SHADER, ps => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &targets[0].1 => *const P, null_mut::<c_void>() => P; ());
        gfx.viewport(gfx.context, 8, 8);
        call!(gfx.context, CTX_DRAW, 0u32 => u32, 0u32 => u32; ());
        for ((texture, _), color) in targets.iter().zip(&colors) {
            let pixels = gfx.read(*texture, 8, 8, RGBA8, 4);
            let want = color.map(|c| (c * 255.0) as u8);
            assert_eq!(pixel(&pixels, 8, 4, 4), want);
        }
        let pixels = gfx.read(small, 4, 4, RGBA8, 4);
        assert_eq!(pixel(&pixels, 4, 2, 2), [255; 4]);
        let pixels = gfx.read(depth, 8, 8, D32_FLOAT, 4);
        let value = f32::from_le_bytes([pixels[0], pixels[1], pixels[2], pixels[3]]);
        assert_eq!(value, 0.25);
        for object in objects
            .into_iter()
            .chain([ps, dsv, depth, small_rtv, small])
            .chain(targets.iter().flat_map(|&(t, v)| [v, t]))
        {
            release(object);
        }
    }
}

#[test]
fn clears_through_overlapping_views_run_in_order() {
    let gfx = Gfx::new();
    unsafe {
        let mut desc = tex_desc(8, 8, RGBA8, BIND_RENDER_TARGET, USAGE_DEFAULT, 0);
        desc.ArraySize = 2;
        let texture = gfx.texture(desc, &[]);
        // A 2D array view of `count` slices from `first`.
        let view = |first: u32, count: u32| {
            let desc: [u32; 6] = [RGBA8, 5, 0, first, count, 0];
            let mut rtv = null_mut();
            assert_eq!(
                call!(gfx.device, DEV_CREATE_RTV, texture => P, &desc => *const [u32; 6], &mut rtv => *mut P; i32),
                0
            );
            rtv
        };
        let (both, first) = (view(0, 2), view(0, 1));
        let (other, other_rtv) = gfx.target(8, 8, RGBA8);
        let red = [1.0f32, 0.0, 0.0, 1.0];
        let green = [0.0f32, 1.0, 0.0, 1.0];
        let blue = [0.0f32, 0.0, 1.0, 1.0];
        // The first slice's clear is alike the other target's, but it has
        // to wait for the clear of both slices.
        call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, other_rtv => P, &green => *const [f32; 4]; ());
        call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, both => P, &red => *const [f32; 4]; ());
        call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, first => P, &blue => *const [f32; 4]; ());
        let slice = |sub: u32| gfx.read_sub(texture, sub, 8, 8, RGBA8, 4, 1);
        assert_eq!(pixel(&slice(0), 8, 4, 4), [0, 0, 255, 255]);
        assert_eq!(pixel(&slice(1), 8, 4, 4), [255, 0, 0, 255]);
        assert_eq!(
            pixel(&gfx.read(other, 8, 8, RGBA8, 4), 8, 4, 4),
            [0, 255, 0, 255]
        );
        for object in [other_rtv, other, first, both, texture] {
            release(object);
        }
    }
}

/// An 8 by 8 RGBA8 texture of two slices, with views of both and of the
/// first.
unsafe fn two_slices(gfx: &Gfx) -> (P, P, P) {
    let mut desc = tex_desc(8, 8, RGBA8, BIND_RENDER_TARGET, USAGE_DEFAULT, 0);
    desc.ArraySize = 2;
    let texture = gfx.texture(desc, &[]);
    let view = |first: u32, count: u32| {
        let desc: [u32; 6] = [RGBA8, 5, 0, first, count, 0];
        let mut rtv = null_mut();
        assert_eq!(
            unsafe {
                call!(gfx.device, DEV_CREATE_RTV, texture => P, &desc => *const [u32; 6], &mut rtv => *mut P; i32)
            },
            0
        );
        rtv
    };
    (texture, view(0, 2), view(0, 1))
}

/// A draw's own target cleared before another view of its resource keeps
/// that order, and a clear through another view of what an open pass draws
/// into comes before the pass's later draws.
#[test]
fn clears_through_other_views_of_a_pass_keep_their_order() {
    let gfx = Gfx::new();
    unsafe {
        let red = [1.0f32, 0.0, 0.0, 1.0];
        let green = [0.0f32, 1.0, 0.0, 1.0];
        let blue = [0.0f32, 0.0, 1.0, 1.0];
        // A corner pixel, then the middle.
        let mut vertices = quad(-1.0, 1.0, -0.75, 0.75, 0.5, green);
        vertices.extend(quad(-0.5, 0.5, 0.5, -0.5, 0.5, green));
        let mut objects = gfx.geometry(gfx.context, &vertices);
        let ps = gfx.shader(DEV_CREATE_PIXEL_SHADER, &color_shader());
        call!(gfx.context, CTX_PS_SET_SHADER, ps => P, null::<P>() => *const P, 0u32 => u32; ());
        gfx.viewport(gfx.context, 8, 8);
        let clear = |view: P, color: &[f32; 4]| {
            call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, view => P, color => *const [f32; 4]; ());
        };
        let middle = |texture: P| pixel(&gfx.read_sub(texture, 0, 8, 8, RGBA8, 4, 1), 8, 4, 4);

        let (texture, both, first) = two_slices(&gfx);
        clear(first, &blue);
        clear(both, &red);
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &first => *const P, null_mut::<c_void>() => P; ());
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        assert_eq!(
            middle(texture),
            [255, 0, 0, 255],
            "the later clear of both slices"
        );
        objects.extend([texture, both, first]);

        let (texture, both, first) = two_slices(&gfx);
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &first => *const P, null_mut::<c_void>() => P; ());
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        clear(both, &red);
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 6u32 => u32; ());
        assert_eq!(
            middle(texture),
            [0, 255, 0, 255],
            "the draw after the clear"
        );
        objects.extend([texture, both, first, ps]);
        objects.into_iter().for_each(|object| _ = release(object));
    }
}

/// A clear through another view of what an open pass draws into comes
/// before the pass's later draws, after a geometry shader's draw too, which
/// runs its shaders in other command buffers. This one's vertex shader can't
/// write its vertices to a buffer, so it draws nothing in the pass.
#[test]
fn clears_after_geometry_draws_keep_their_order() {
    let gfx = Gfx::new();
    unsafe {
        let red = [1.0f32, 0.0, 0.0, 1.0];
        let green = [0.0f32, 1.0, 0.0, 1.0];
        let mut vertices = quad(-1.0, 1.0, -0.75, 0.75, 0.5, green);
        vertices.extend(quad(-0.5, 0.5, 0.5, -0.5, 0.5, green));
        let mut objects = gfx.geometry(gfx.context, &vertices);
        let gs = gfx.shader(
            DEV_CREATE_GEOMETRY_SHADER,
            first_triangle_in_red().as_bytes(),
        );
        let ps = gfx.shader(DEV_CREATE_PIXEL_SHADER, &color_shader());
        call!(gfx.context, CTX_PS_SET_SHADER, ps => P, null::<P>() => *const P, 0u32 => u32; ());
        let set_gs = |gs: P| call!(gfx.context, CTX_GS_SET_SHADER, gs => P, null::<P>() => *const P, 0u32 => u32; ());
        gfx.viewport(gfx.context, 8, 8);
        let (texture, both, first) = two_slices(&gfx);
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &first => *const P, null_mut::<c_void>() => P; ());
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        set_gs(gs);
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        set_gs(null_mut());
        call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, both => P, &red => *const [f32; 4]; ());
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 6u32 => u32; ());
        let pixels = gfx.read_sub(texture, 0, 8, 8, RGBA8, 4, 1);
        assert_eq!(pixel(&pixels, 8, 4, 4), [0, 255, 0, 255], "the draw after");
        assert_eq!(pixel(&pixels, 8, 0, 0), [255, 0, 0, 255], "the clear after");
        objects.extend([texture, both, first, gs, ps]);
        objects.into_iter().for_each(|object| _ = release(object));
    }
}

/// A depth value kept from an earlier clear of a target doesn't move past
/// a clear of the same texture through another view.
#[test]
fn kept_depth_stays_before_clears_through_other_views() {
    const DEPTH: u32 = 1;
    const STENCIL: u32 = 2;
    let gfx = Gfx::new();
    unsafe {
        let mut desc = tex_desc(
            4,
            4,
            D24_UNORM_S8_UINT,
            BIND_DEPTH_STENCIL,
            USAGE_DEFAULT,
            0,
        );
        desc.ArraySize = 2;
        let texture = gfx.texture(desc, &[]);
        let view = |first: u32, count: u32| {
            let desc: [u32; 6] = [D24_UNORM_S8_UINT, 4, 0, 0, first, count];
            let mut dsv = null_mut();
            assert_eq!(
                call!(gfx.device, DEV_CREATE_DSV, texture => P, &desc => *const [u32; 6], &mut dsv => *mut P; i32),
                0
            );
            dsv
        };
        let (first, both) = (view(0, 1), view(0, 2));
        let clear = |dsv: P, flags: u32, depth: f32, stencil: u8| {
            call!(gfx.context, CTX_CLEAR_DEPTH_STENCIL_VIEW, dsv => P, flags => u32, depth => f32, stencil => u8; ());
        };
        clear(first, DEPTH, 1.0, 0);
        clear(both, DEPTH, 0.5, 0);
        clear(first, STENCIL, 0.0, 7);
        let pixels = gfx.read_sub(texture, 0, 4, 4, D24_UNORM_S8_UINT, 4, 1);
        let value = u32::from_le_bytes([pixels[0], pixels[1], pixels[2], pixels[3]]);
        let depth = (value & 0xffffff) as f32 / 16777215.0;
        // Staging copies don't bring the stencil back, so only the depth
        // says.
        assert!((depth - 0.5).abs() < 1e-3, "depth {depth}");
        for object in [first, both, texture] {
            release(object);
        }
    }
}

#[test]
fn clears_wait_for_a_pass_that_draws_into_them() {
    let gfx = Gfx::new();
    unsafe {
        let (a, a_rtv) = gfx.target(8, 8, RGBA8);
        let (b, b_rtv) = gfx.target(8, 8, RGBA8);
        let (c, c_rtv) = gfx.target(8, 8, RGBA8);
        let (d, d_rtv) = gfx.target(8, 8, RGBA8);
        let b_srv = srv_of(&gfx, b, None);
        let red = [1.0f32, 0.0, 0.0, 1.0];
        let green = [0.0f32, 1.0, 0.0, 1.0];
        let blue = [0.0f32, 0.0, 1.0, 1.0];
        call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, b_rtv => P, &blue => *const [f32; 4]; ());
        call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, c_rtv => P, &green => *const [f32; 4]; ());
        let target = |view: P| {
            call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &view => *const P, null_mut::<c_void>() => P; ());
        };
        let color = gfx.shader(DEV_CREATE_PIXEL_SHADER, &color_shader());
        let sample = gfx.shader(DEV_CREATE_PIXEL_SHADER, &texture_shader());
        gfx.viewport(gfx.context, 8, 8);
        // A red, while B's and C's clears wait.
        let mut objects = gfx.geometry(gfx.context, &quad(-1.0, 1.0, 1.0, -1.0, 0.5, red));
        call!(gfx.context, CTX_PS_SET_SHADER, color => P, null::<P>() => *const P, 0u32 => u32; ());
        target(a_rtv);
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        // D's pass reads B, so B's clear runs first. The vertex color is
        // where texture_shader samples.
        let uv = [0.5, 0.5, 0.0, 1.0];
        objects.extend(gfx.geometry(gfx.context, &quad(-1.0, 1.0, 1.0, -1.0, 0.5, uv)));
        call!(gfx.context, CTX_PS_SET_SHADER, sample => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_PS_SET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &b_srv => *const P; ());
        target(d_rtv);
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        // C's left half red, over its clear.
        objects.extend(gfx.geometry(gfx.context, &quad(-1.0, 1.0, 0.0, -1.0, 0.5, red)));
        call!(gfx.context, CTX_PS_SET_SHADER, color => P, null::<P>() => *const P, 0u32 => u32; ());
        target(c_rtv);
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        let pixels = gfx.read(a, 8, 8, RGBA8, 4);
        assert_eq!(pixel(&pixels, 8, 4, 4), [255, 0, 0, 255], "A");
        let pixels = gfx.read(d, 8, 8, RGBA8, 4);
        assert_eq!(pixel(&pixels, 8, 4, 4), [0, 0, 255, 255], "D, from B");
        let pixels = gfx.read(c, 8, 8, RGBA8, 4);
        assert_eq!(pixel(&pixels, 8, 2, 4), [255, 0, 0, 255], "C's left");
        assert_eq!(pixel(&pixels, 8, 6, 4), [0, 255, 0, 255], "C's right");
        let pixels = gfx.read(b, 8, 8, RGBA8, 4);
        assert_eq!(pixel(&pixels, 8, 4, 4), [0, 0, 255, 255], "B");
        for object in objects
            .into_iter()
            .chain([sample, color, b_srv, a_rtv, a, b_rtv, b, c_rtv, c, d_rtv, d])
        {
            release(object);
        }
    }
}

#[test]
fn binding_a_view_for_writing_unbinds_it_for_reading() {
    let gfx = Gfx::new();
    unsafe {
        let ps_srv = |context: P| {
            let mut out = null_mut();
            call!(context, CTX_PS_GET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &mut out => *mut P; ());
            if !out.is_null() {
                release(out);
            }
            out
        };
        let (texture, rtv) = gfx.target(4, 4, RGBA8);
        let srv = srv_of(&gfx, texture, None);
        call!(gfx.context, CTX_PS_SET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &srv => *const P; ());
        assert_eq!(ps_srv(gfx.context), srv);
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &rtv => *const P, null_mut::<c_void>() => P; ());
        assert!(
            ps_srv(gfx.context).is_null(),
            "binding the target unbinds its view"
        );
        call!(gfx.context, CTX_PS_SET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &srv => *const P; ());
        assert!(
            ps_srv(gfx.context).is_null(),
            "a bound target can't be read"
        );
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 0u32 => u32, null::<P>() => *const P, null_mut::<c_void>() => P; ());
        call!(gfx.context, CTX_PS_SET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &srv => *const P; ());
        assert_eq!(ps_srv(gfx.context), srv);

        // Read-only depth can be read while it's bound.
        let bind = BIND_DEPTH_STENCIL | BIND_SHADER_RESOURCE;
        let depth = gfx.texture(tex_desc(4, 4, R24G8_TYPELESS, bind, USAGE_DEFAULT, 0), &[]);
        let depth_srv = srv_of(&gfx, depth, Some(&[46, 4, 0, 1, 0, 0]));
        let mut read_only = null_mut();
        let dsv_desc: [u32; 6] = [D24_UNORM_S8_UINT, 3, 1, 0, 0, 0];
        assert_eq!(
            call!(gfx.device, DEV_CREATE_DSV, depth => P, &dsv_desc => *const [u32; 6], &mut read_only => *mut P; i32),
            0
        );
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 0u32 => u32, null::<P>() => *const P, read_only => P; ());
        call!(gfx.context, CTX_PS_SET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &depth_srv => *const P; ());
        assert_eq!(ps_srv(gfx.context), depth_srv);
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 0u32 => u32, null::<P>() => *const P, null_mut::<c_void>() => P; ());

        // The same for compute shaders and their UAVs.
        let storage = gfx.texture(
            tex_desc(
                4,
                4,
                RGBA8,
                BIND_UNORDERED_ACCESS | BIND_SHADER_RESOURCE,
                USAGE_DEFAULT,
                0,
            ),
            &[],
        );
        let storage_srv = srv_of(&gfx, storage, None);
        let mut uav = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_UAV, storage => P, null::<c_void>() => *const c_void, &mut uav => *mut P; i32),
            0
        );
        call!(gfx.context, CTX_CS_SET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &storage_srv => *const P; ());
        call!(gfx.context, CTX_CS_SET_UAVS, 0u32 => u32, 1u32 => u32, &uav => *const P, null::<u32>() => *const u32; ());
        let mut out = null_mut();
        call!(gfx.context, CTX_CS_GET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &mut out => *mut P; ());
        assert!(
            out.is_null(),
            "binding the UAV unbinds the compute shader's view"
        );
        // And across the two: a compute shader's UAV with a pixel shader's
        // view, and a render target with a compute shader's view, in
        // either order.
        call!(gfx.context, CTX_PS_SET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &storage_srv => *const P; ());
        assert!(
            ps_srv(gfx.context).is_null(),
            "a compute shader's UAV can't be read by a pixel shader"
        );
        let none: P = null_mut();
        call!(gfx.context, CTX_CS_SET_UAVS, 0u32 => u32, 1u32 => u32, &none => *const P, null::<u32>() => *const u32; ());
        call!(gfx.context, CTX_PS_SET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &storage_srv => *const P; ());
        call!(gfx.context, CTX_CS_SET_UAVS, 0u32 => u32, 1u32 => u32, &uav => *const P, null::<u32>() => *const u32; ());
        assert!(
            ps_srv(gfx.context).is_null(),
            "binding a compute shader's UAV unbinds the pixel shader's view"
        );
        call!(gfx.context, CTX_CS_SET_UAVS, 0u32 => u32, 1u32 => u32, &none => *const P, null::<u32>() => *const u32; ());
        let cs_srv = |context: P| {
            let mut out = null_mut();
            call!(context, CTX_CS_GET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &mut out => *mut P; ());
            if !out.is_null() {
                release(out);
            }
            out
        };
        call!(gfx.context, CTX_CS_SET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &srv => *const P; ());
        assert_eq!(cs_srv(gfx.context), srv);
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &rtv => *const P, null_mut::<c_void>() => P; ());
        assert!(
            cs_srv(gfx.context).is_null(),
            "binding the target unbinds the compute shader's view"
        );
        call!(gfx.context, CTX_CS_SET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &srv => *const P; ());
        assert!(
            cs_srv(gfx.context).is_null(),
            "a bound target can't be read by a compute shader"
        );
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 0u32 => u32, null::<P>() => *const P, null_mut::<c_void>() => P; ());
        call!(gfx.context, CTX_CS_SET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &none => *const P; ());
        call!(gfx.context, CTX_PS_SET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &none => *const P; ());
        for object in [
            uav,
            storage_srv,
            storage,
            read_only,
            depth_srv,
            depth,
            srv,
            rtv,
            texture,
        ] {
            release(object);
        }
    }
}

#[test]
fn typed_buffer_views_start_where_metal_cant() {
    let gfx = Gfx::new();
    unsafe {
        let values: Vec<f32> = (0..16).map(|i| i as f32).collect();
        let input = gfx.buffer(bytes_of(&values), BIND_SHADER_RESOURCE, USAGE_DEFAULT, 0);
        let output = gfx.buffer_desc(
            BufferDesc {
                ByteWidth: 16,
                Usage: USAGE_DEFAULT,
                BindFlags: BIND_UNORDERED_ACCESS,
                CPUAccessFlags: 0,
                MiscFlags: MISC_BUFFER_STRUCTURED,
                StructureByteStride: 4,
            },
            &[0; 16],
        );
        // Element 5 is 20 bytes in, which Metal can't start a texture at.
        let srv = srv_of(&gfx, input, Some(&[R32_FLOAT, 1, 5, 3, 0, 0]));
        let uav_desc: [u32; 5] = [0, 1, 0, 4, 0];
        let mut uav = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_UAV, output => P, &uav_desc => *const [u32; 5], &mut uav => *mut P; i32),
            0
        );
        // As shaders.rs translates `ld` and `bufinfo` on a typed buffer.
        let code = "compute cs_main 1 1 1\nbuffer Uav 0 29\nbuffer Sizes 28\n---\n\
            #include <metal_stdlib>\nusing namespace metal;\n\
            kernel void cs_main(texture_buffer<float> t0 [[texture(0)]], device uint* u0 [[buffer(29)]],\n\
                constant uint* sizes [[buffer(28)]]) {\n\
                u0[0] = uint(t0.read(0u + sizes[0]).x);\n\
                u0[1] = uint(t0.read(2u + sizes[0]).x);\n\
                u0[2] = t0.get_width() - sizes[0];\n\
                u0[3] = 99u;\n\
            }\n";
        let cs = gfx.shader(DEV_CREATE_COMPUTE_SHADER, code.as_bytes());
        call!(gfx.context, CTX_CS_SET_SHADER, cs => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_CS_SET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &srv => *const P; ());
        call!(gfx.context, CTX_CS_SET_UAVS, 0u32 => u32, 1u32 => u32, &uav => *const P, null::<u32>() => *const u32; ());
        call!(gfx.context, CTX_DISPATCH, 1u32 => u32, 1u32 => u32, 1u32 => u32; ());
        assert_eq!(gfx.read_buffer(output, 16), [5, 7, 3, 99]);
        for object in [cs, uav, srv, output, input] {
            release(object);
        }
    }
}

#[test]
fn the_immediate_context_lives_as_long_as_its_device() {
    let gfx = Gfx::new();
    unsafe {
        let mut context = null_mut();
        call!(gfx.device, DEV_GET_IMMEDIATE_CONTEXT, &mut context => *mut P; ());
        let mut same = null_mut();
        assert_eq!(
            call!(context, QUERY_INTERFACE, &IID_IUNKNOWN => *const [u8; 16], &mut same => *mut P; i32),
            0
        );
        assert_eq!(same, context);
        release(same);
        release(context);
        // The game lets go of the device first, and the context keeps it.
        assert_eq!(release(gfx.device), 1);
        let mut device = null_mut();
        call!(gfx.context, CHILD_GET_DEVICE, &mut device => *mut P; ());
        assert_eq!(device, gfx.device);
        release(device);
        assert_eq!(release(gfx.context), 0, "the device is freed");
    }
}

/// A COM object that only counts its references.
#[repr(C)]
struct Counted {
    vtbl: *const [usize; 3],
    refs: std::sync::atomic::AtomicU32,
}

unsafe extern "win64" fn counted_add_ref(this: *mut Counted) -> u32 {
    unsafe {
        (*this)
            .refs
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1
    }
}

unsafe extern "win64" fn counted_release(this: *mut Counted) -> u32 {
    unsafe {
        (*this)
            .refs
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed)
            - 1
    }
}

/// A [`Counted`] the device keeps as private data, so its count says
/// whether the device was freed.
fn watch_device(device: P) -> &'static Counted {
    const DEV_SET_PRIVATE_DATA_INTERFACE: usize = 36;
    let vtbl: &'static [usize; 3] = Box::leak(Box::new([
        renamer_query as *const () as usize,
        counted_add_ref as *const () as usize,
        counted_release as *const () as usize,
    ]));
    let watch: &'static Counted = Box::leak(Box::new(Counted {
        vtbl,
        refs: 1.into(),
    }));
    let guid = guid_of("0c1b8f2e-7d1a-4f0e-9a52-3b5d7e9f1a04");
    let result = unsafe {
        call!(device, DEV_SET_PRIVATE_DATA_INTERFACE, &guid => *const [u8; 16], watch as *const Counted as P => P; i32)
    };
    assert_eq!(result, 0);
    watch
}

/// A COM object that lets go of a device and its context when it's freed.
#[repr(C)]
struct DeviceHolder {
    vtbl: *const [usize; 3],
    refs: std::sync::atomic::AtomicU32,
    device: P,
    context: P,
}

unsafe extern "win64" fn holder_release(this: *mut DeviceHolder) -> u32 {
    unsafe {
        let left = (*this)
            .refs
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed)
            - 1;
        if left == 0 {
            release((*this).context);
            release((*this).device);
        }
        left
    }
}

/// The encoding thread can let go of the last reference to an object whose
/// private data lets go of the device, and so runs the device's teardown.
#[test]
fn the_encoding_thread_can_free_the_device() {
    let gfx = Gfx::new();
    let refs = |watch: &Counted| watch.refs.load(std::sync::atomic::Ordering::Relaxed);
    unsafe {
        let watch = watch_device(gfx.device);
        let (texture, rtv) = gfx.target(4, 4, RGBA8);
        let vtbl: &'static [usize; 3] = Box::leak(Box::new([
            renamer_query as *const () as usize,
            counted_add_ref as *const () as usize,
            holder_release as *const () as usize,
        ]));
        let holder: &'static DeviceHolder = Box::leak(Box::new(DeviceHolder {
            vtbl,
            refs: 1.into(),
            device: gfx.device,
            context: gfx.context,
        }));
        let guid = guid_of("0c1b8f2e-7d1a-4f0e-9a52-3b5d7e9f1a05");
        let object = holder as *const DeviceHolder as P;
        call!(texture, CHILD_SET_PRIVATE_DATA_INTERFACE, &guid => *const [u8; 16], object => P; i32);
        // Only the texture holds the holder, and only what's bound holds
        // the texture.
        release(object);
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &rtv => *const P, null_mut::<c_void>() => P; ());
        release(rtv);
        release(texture);
        // Unbinding it frees it on the encoding thread. The holder, the
        // game's object, is released on the game's thread at its next
        // Flush or Present, which frees the device.
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 0u32 => u32, null::<P>() => *const P, null_mut::<c_void>() => P; ());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while refs(watch) != 1 {
            assert!(std::time::Instant::now() < deadline, "the device is freed");
            std::thread::sleep(std::time::Duration::from_millis(1));
            if refs(watch) != 1 {
                call!(gfx.context, CTX_FLUSH; ());
            }
        }
    }
}

/// Runs test `name` again in a process of its own with
/// `JUSTONMAC_D3D11_THREAD` set to `threaded`, as contexts read it when
/// they're made, and returns true there, where the test runs its body.
fn in_own_process(name: &str, threaded: &str) -> bool {
    const CHILD: &str = "JUSTONMAC_TEST_CHILD";
    if std::env::var(CHILD).is_ok_and(|child| child == name) {
        return true;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([name, "--exact", "--nocapture"])
        .env(CHILD, name)
        .env("JUSTONMAC_D3D11_THREAD", threaded)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "with JUSTONMAC_D3D11_THREAD={threaded}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    false
}

/// What the encoding thread unbinds is let go of once it has nothing more
/// to do, even if the game never calls Present or Flush again.
#[test]
fn the_encoding_thread_lets_go_of_what_it_unbound_when_idle() {
    if !in_own_process(
        "the_encoding_thread_lets_go_of_what_it_unbound_when_idle",
        "1",
    ) {
        return;
    }
    let gfx = Gfx::new();
    assert!(
        unsafe { d3d11::has_encoding_thread(gfx.context) },
        "the encoding thread runs"
    );
    unsafe {
        let (texture, rtv) = gfx.target(4, 4, RGBA8);
        release(rtv);
        let srv = srv_of(&gfx, texture, None);
        // References to the texture, counting the view's.
        let refs = || {
            call!(texture, ADD_REF; u32);
            release(texture)
        };
        let alone = refs() - 1;
        call!(gfx.context, CTX_PS_SET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &srv => *const P; ());
        call!(gfx.context, CTX_FLUSH; ());
        release(srv);
        let none: P = null_mut();
        call!(gfx.context, CTX_PS_SET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &none => *const P; ());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while refs() != alone {
            assert!(
                std::time::Instant::now() < deadline,
                "the view is let go of"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        release(texture);
    }
}

/// The threads that let go of the last reference to a [`Counted`] made by
/// [`foreign_object`].
static FOREIGN_RELEASED_ON: Mutex<Vec<String>> = Mutex::new(Vec::new());

unsafe extern "win64" fn foreign_release(this: *mut Counted) -> u32 {
    let left = unsafe {
        (*this)
            .refs
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed)
    } - 1;
    if left == 0 {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("unnamed").to_string();
        FOREIGN_RELEASED_ON.lock().unwrap().push(name);
    }
    left
}

/// A game's COM object, which notes the thread that frees it.
fn foreign_object() -> &'static Counted {
    let vtbl: &'static [usize; 3] = Box::leak(Box::new([
        renamer_query as *const () as usize,
        counted_add_ref as *const () as usize,
        foreign_release as *const () as usize,
    ]));
    Box::leak(Box::new(Counted {
        vtbl,
        refs: 1.into(),
    }))
}

/// A game's object that the idle encoding thread let go of is released on
/// a game thread, even when the device goes before the game calls Present
/// or Flush again.
#[test]
fn the_idle_encoding_threads_releases_outlive_it() {
    if !in_own_process("the_idle_encoding_threads_releases_outlive_it", "1") {
        return;
    }
    let gfx = Gfx::new();
    assert!(
        unsafe { d3d11::has_encoding_thread(gfx.context) },
        "the encoding thread runs"
    );
    unsafe {
        let (texture, rtv) = gfx.target(4, 4, RGBA8);
        release(rtv);
        let srv = srv_of(&gfx, texture, None);
        let object = foreign_object();
        let guid = guid_of("0c1b8f2e-7d1a-4f0e-9a52-3b5d7e9f1a06");
        call!(texture, CHILD_SET_PRIVATE_DATA_INTERFACE, &guid => *const [u8; 16], object as *const Counted as P => P; i32);
        release(object as *const Counted as P);
        // Only the binding holds the texture, and only the texture holds
        // the object.
        call!(gfx.context, CTX_PS_SET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &srv => *const P; ());
        call!(gfx.context, CTX_FLUSH; ());
        release(srv);
        release(texture);
        let none: P = null_mut();
        call!(gfx.context, CTX_PS_SET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &none => *const P; ());
        // The idle thread frees the texture, and leaves the object for a
        // game thread.
        std::thread::sleep(std::time::Duration::from_millis(400));
        let refs = || object.refs.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(refs(), 1, "the game's thread releases it");
        release(gfx.context);
        release(gfx.device);
        assert_eq!(refs(), 0, "released with the device");
        let here = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_string();
        assert!(
            FOREIGN_RELEASED_ON.lock().unwrap().contains(&here),
            "{:?}",
            FOREIGN_RELEASED_ON.lock().unwrap()
        );
    }
}

#[test]
fn what_is_bound_doesnt_keep_the_device_alive() {
    let refs = |watch: &Counted| watch.refs.load(std::sync::atomic::Ordering::Relaxed);
    unsafe {
        // Everything bound and let go of, then the device and its context.
        let gfx = Gfx::new();
        let watch = watch_device(gfx.device);
        let (texture, rtv) = gfx.target(4, 4, RGBA8);
        let (image, image_rtv) = gfx.target(4, 4, RGBA8);
        let srv = srv_of(&gfx, image, None);
        let objects = gfx.geometry(gfx.context, &quad(-1.0, 1.0, 1.0, -1.0, 0.0, [1.0; 4]));
        let ps = gfx.shader(DEV_CREATE_PIXEL_SHADER, &texture_shader());
        call!(gfx.context, CTX_PS_SET_SHADER, ps => P, null::<P>() => *const P, 0u32 => u32; ());
        call!(gfx.context, CTX_PS_SET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &srv => *const P; ());
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &rtv => *const P, null_mut::<c_void>() => P; ());
        let blue = [0.0f32, 0.0, 1.0, 1.0];
        call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, rtv => P, &blue => *const [f32; 4]; ());
        let all = [ps, srv, image_rtv, image, rtv, texture];
        for object in objects.into_iter().chain(all) {
            release(object);
        }
        assert_eq!(refs(watch), 2, "the device keeps its private data");
        release(gfx.device);
        release(gfx.context);
        assert_eq!(refs(watch), 1, "the device is freed");

        // Again, keeping a texture that was bound.
        let gfx = Gfx::new();
        let watch = watch_device(gfx.device);
        let (texture, rtv) = gfx.target(4, 4, RGBA8);
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &rtv => *const P, null_mut::<c_void>() => P; ());
        release(rtv);
        release(gfx.device);
        release(gfx.context);
        assert_eq!(refs(watch), 2, "the texture keeps the device");
        let mut device = null_mut();
        call!(texture, CHILD_GET_DEVICE, &mut device => *mut P; ());
        assert_eq!(device, gfx.device);
        release(device);
        assert_eq!(release(texture), 0);
        assert_eq!(refs(watch), 1, "the device is freed with the texture");

        // Again with every other kind of binding, an open occlusion query and
        // the context let go of first.
        let gfx = Gfx::new();
        let watch = watch_device(gfx.device);
        let (texture, rtv) = gfx.target(4, 4, RGBA8);
        let depth = gfx.texture(
            tex_desc(4, 4, D32_FLOAT, BIND_DEPTH_STENCIL, USAGE_DEFAULT, 0),
            &[],
        );
        let mut dsv = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_DSV, depth => P, null::<c_void>() => *const c_void, &mut dsv => *mut P; i32),
            0
        );
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &rtv => *const P, dsv => P; ());
        let written = gfx.buffer_desc(
            BufferDesc {
                ByteWidth: 16,
                Usage: USAGE_DEFAULT,
                BindFlags: BIND_UNORDERED_ACCESS,
                CPUAccessFlags: 0,
                MiscFlags: MISC_BUFFER_STRUCTURED,
                StructureByteStride: 4,
            },
            &[0; 16],
        );
        let uav_desc: [u32; 5] = [0, 1, 0, 4, 0];
        let mut uav = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_UAV, written => P, &uav_desc => *const [u32; 5], &mut uav => *mut P; i32),
            0
        );
        call!(gfx.context, CTX_CS_SET_UAVS, 0u32 => u32, 1u32 => u32, &uav => *const P, null::<u32>() => *const u32; ());
        let cb = gfx.buffer(&[0; 16], BIND_CONSTANT_BUFFER, USAGE_DEFAULT, 0);
        call!(gfx.context, CTX_CS_SET_CONSTANT_BUFFERS, 0u32 => u32, 1u32 => u32, &cb => *const P; ());
        call!(gfx.context, CTX_PS_SET_CONSTANT_BUFFERS, 0u32 => u32, 1u32 => u32, &cb => *const P; ());
        let sampler_desc = SamplerDesc {
            AddressU: 3,
            AddressV: 3,
            AddressW: 3,
            MaxAnisotropy: 1,
            ComparisonFunc: 1,
            ..SamplerDesc::default()
        };
        let mut sampler = null_mut();
        assert_eq!(
            call!(gfx.device, DEV_CREATE_SAMPLER_STATE, &sampler_desc => *const SamplerDesc, &mut sampler => *mut P; i32),
            0
        );
        call!(gfx.context, CTX_PS_SET_SAMPLERS, 0u32 => u32, 1u32 => u32, &sampler => *const P; ());
        let query = |create: usize, kind: u32| {
            let desc = [kind, 0u32];
            let mut query = null_mut();
            assert_eq!(
                call!(gfx.device, create, &desc => *const [u32; 2], &mut query => *mut P; i32),
                0
            );
            query
        };
        let occlusion = query(DEV_CREATE_QUERY, 1);
        let predicate = query(DEV_CREATE_PREDICATE, 5);
        call!(gfx.context, CTX_BEGIN, occlusion => P; ());
        call!(gfx.context, CTX_SET_PREDICATION, predicate => P, 0i32 => i32; ());
        let black = [0.0f32; 4];
        call!(gfx.context, CTX_CLEAR_RENDER_TARGET_VIEW, rtv => P, &black => *const [f32; 4]; ());
        for object in [
            predicate, occlusion, sampler, cb, uav, written, dsv, depth, rtv, texture,
        ] {
            release(object);
        }
        release(gfx.context);
        assert_eq!(refs(watch), 2, "the game still holds the device");
        release(gfx.device);
        assert_eq!(refs(watch), 1, "the device is freed");
    }
}

#[test]
fn generate_mips_makes_only_the_views_mips() {
    let gfx = Gfx::new();
    unsafe {
        let colors = [[255u8, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]];
        let mips: Vec<Vec<[u8; 4]>> = (0..3).map(|i| vec![colors[i]; 16 >> (2 * i)]).collect();
        let init: Vec<SubresourceData> = mips
            .iter()
            .enumerate()
            .map(|(i, data)| SubresourceData {
                pSysMem: data.as_ptr().cast(),
                SysMemPitch: (16 >> i) as u32,
                SysMemSlicePitch: 0,
            })
            .collect();
        let mut desc = tex_desc(
            4,
            4,
            RGBA8,
            BIND_RENDER_TARGET | BIND_SHADER_RESOURCE,
            USAGE_DEFAULT,
            0,
        );
        desc.MipLevels = 3;
        desc.MiscFlags = MISC_GENERATE_MIPS;
        let texture = gfx.texture(desc, &init);
        // Mips 1 and 2: mip 2 comes from mip 1, and mip 0 stays red.
        let srv = srv_of(&gfx, texture, Some(&[RGBA8, 4, 1, 2, 0, 0]));
        call!(gfx.context, CTX_GENERATE_MIPS, srv => P; ());
        let read = |sub: u32, size: u32| gfx.read_sub(texture, sub, size, size, RGBA8, 4, 1);
        assert_eq!(pixel(&read(0, 4), 4, 1, 1), colors[0]);
        assert_eq!(pixel(&read(1, 2), 2, 1, 1), colors[1]);
        assert_eq!(pixel(&read(2, 1), 1, 0, 0), colors[1]);
        release(srv);
        release(texture);
    }
}

#[test]
fn generate_mips_averages_in_the_views_format() {
    const RGBA8_TYPELESS: u32 = 27;
    const RGBA8_SRGB: u32 = 29;
    let gfx = Gfx::new();
    unsafe {
        let mip: Vec<[u8; 4]> = vec![[0, 0, 0, 255], [255; 4], [255; 4], [0, 0, 0, 255]];
        let init = [
            SubresourceData {
                pSysMem: mip.as_ptr().cast(),
                SysMemPitch: 8,
                SysMemSlicePitch: 0,
            },
            SubresourceData {
                pSysMem: mip.as_ptr().cast(),
                SysMemPitch: 4,
                SysMemSlicePitch: 0,
            },
        ];
        let mut desc = tex_desc(
            2,
            2,
            RGBA8_TYPELESS,
            BIND_RENDER_TARGET | BIND_SHADER_RESOURCE,
            USAGE_DEFAULT,
            0,
        );
        desc.MipLevels = 2;
        desc.MiscFlags = MISC_GENERATE_MIPS;
        let texture = gfx.texture(desc, &init);
        let srv = srv_of(&gfx, texture, Some(&[RGBA8_SRGB, 4, 0, 2, 0, 0]));
        call!(gfx.context, CTX_GENERATE_MIPS, srv => P; ());
        // Half black and half white is 0.5 in linear light, which is 188 as
        // sRGB. Averaging the bytes would give 128.
        let read = gfx.read_sub(texture, 1, 1, 1, RGBA8_TYPELESS, 4, 2);
        let average = pixel(&read, 1, 0, 0);
        assert!((186..=190).contains(&average[0]), "{average:?}");
        release(srv);
        release(texture);
    }
}

#[test]
fn depth_copies_into_color_textures_as_direct3d_lays_them_out() {
    let gfx = Gfx::new();
    unsafe {
        let cases = [
            (R24G8_TYPELESS, D24_UNORM_S8_UINT, 4),
            (R32G8X24_TYPELESS, D32_FLOAT_S8X24_UINT, 8),
            (R32_TYPELESS, D32_FLOAT, 4),
        ];
        for (typeless, depth_format, bytes) in cases {
            let depth = gfx.texture(
                tex_desc(
                    4,
                    4,
                    typeless,
                    BIND_DEPTH_STENCIL | BIND_SHADER_RESOURCE,
                    USAGE_DEFAULT,
                    0,
                ),
                &[],
            );
            let dsv_desc: [u32; 6] = [depth_format, 3, 0, 0, 0, 0];
            let mut dsv = null_mut();
            assert_eq!(
                call!(gfx.device, DEV_CREATE_DSV, depth => P, &dsv_desc => *const [u32; 6], &mut dsv => *mut P; i32),
                0
            );
            call!(gfx.context, CTX_CLEAR_DEPTH_STENCIL_VIEW, dsv => P, 3u32 => u32, 0.25f32 => f32, 9u8 => u8; ());
            // A plain texture of the same typeless format, which isn't depth.
            let color = gfx.texture(
                tex_desc(4, 4, typeless, BIND_SHADER_RESOURCE, USAGE_DEFAULT, 0),
                &[],
            );
            call!(gfx.context, CTX_COPY_RESOURCE, color => P, depth => P; ());
            let pixels = gfx.read(color, 4, 4, typeless, bytes);
            let word = |i: usize| {
                let at = 5 * bytes + i * 4;
                u32::from_le_bytes([pixels[at], pixels[at + 1], pixels[at + 2], pixels[at + 3]])
            };
            match typeless {
                R24G8_TYPELESS => {
                    assert_eq!(word(0) >> 24, 9, "stencil {:x}", word(0));
                    let unorm = word(0) & 0xffffff;
                    assert!((unorm as f32 / 16777215.0 - 0.25).abs() < 1e-6, "{unorm:x}");
                }
                R32G8X24_TYPELESS => assert_eq!((f32::from_bits(word(0)), word(1)), (0.25, 9)),
                _ => assert_eq!(f32::from_bits(word(0)), 0.25),
            }
            for object in [color, dsv, depth] {
                release(object);
            }
        }
    }
}

#[test]
fn vertex_buffers_move_out_of_the_way_of_shader_buffers() {
    // A shader whose own buffers take the slot vertex buffer 0 usually
    // gets, as one with many raw and structured buffers would.
    let code = format!(
        "vertex vs_busy\nPOSITION 0 0\nCOLOR 0 1\nbuffer Resource 0 16\nbuffer Resource 1 17\n---\n{COMMON}\
         struct In {{ float4 position [[attribute(0)]]; float4 color [[attribute(1)]]; }};\n\
         vertex Out vs_busy(In input [[stage_in]]) {{ Out o; o.position = input.position; o.color = input.color; return o; }}\n"
    )
    .into_bytes();
    let gfx = Gfx::new();
    let drawn = draw_quad(&gfx, &code, [c"POSITION", c"COLOR"], &color_shader());
    assert_eq!(drawn, GREEN);
}

#[test]
fn notes_the_pipelines_it_makes_for_later_starts() {
    // Draws with pipelines, which go in the cache's file of pipelines.
    draws_with_constant_buffers_discarded_between_draws();
    let file = std::fs::read(test_cache().join("pipelines")).unwrap();
    assert!(file.starts_with(b"JOMPIP01"));
    assert!(file.len() > 8, "no pipeline was noted");
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Size3(usize, usize, usize);

/// A Metal texture of one row holding `bytes`.
unsafe fn row_texture(device: Id, pixel: u64, width: usize, bytes: &[u8]) -> Id {
    unsafe {
        let desc = send!(objc::class("MTLTextureDescriptor"), "texture2DDescriptorWithPixelFormat:width:height:mipmapped:",
            pixel => u64, width => usize, 1usize => usize, false => bool);
        // Depth textures must be private, so this copies from a buffer.
        send!(desc, "setStorageMode:", 2u64 => u64; ());
        let texture = send!(device, "newTextureWithDescriptor:", desc => Id);
        assert!(!texture.is_null(), "format {pixel}");
        let buffer = send!(device, "newBufferWithBytes:length:options:",
            bytes.as_ptr() => *const u8, bytes.len() => usize, 0usize => usize);
        let queue = send!(device, "newCommandQueue");
        let commands = send!(queue, "commandBuffer");
        let blit = send!(commands, "blitCommandEncoder");
        send!(blit, "copyFromBuffer:sourceOffset:sourceBytesPerRow:sourceBytesPerImage:sourceSize:toTexture:destinationSlice:destinationLevel:destinationOrigin:",
            buffer => Id, 0usize => usize, bytes.len() => usize, bytes.len() => usize, Size3(width, 1, 1) => Size3,
            texture => Id, 0usize => usize, 0usize => usize, Size3(0, 0, 0) => Size3; ());
        send!(blit, "endEncoding"; ());
        send!(commands, "commit"; ());
        send!(commands, "waitUntilCompleted"; ());
        send!(buffer, "release"; ());
        send!(queue, "release"; ());
        texture
    }
}

/// Frame dumps show what targets hold: sRGB bytes as they are, signed
/// integers clamped, NaN and infinity as magenta, and depths stretched even
/// when they're only 0 and 1.
#[test]
fn frame_dumps_show_what_targets_hold() {
    const MAGENTA: [u8; 4] = [255, 0, 255, 255];
    let half = |value: f32| half_bits(value).to_le_bytes();
    let floats = |values: &[f32]| {
        values
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect::<Vec<u8>>()
    };
    unsafe {
        let device = MTLCreateSystemDefaultDevice();
        let picture = |pixel: u64, width: usize, bytes: &[u8]| {
            let texture = row_texture(device, pixel, width, bytes);
            let picture = d3d11::frame_dump_picture(device, texture).expect("a picture");
            send!(texture, "release"; ());
            picture
        };
        // RGBA8Unorm_sRGB, in BGRA.
        assert_eq!(
            picture(71, 2, &[8, 128, 255, 200, 0, 1, 2, 255]),
            [[255, 128, 8, 200], [2, 1, 0, 255]]
        );
        // RGBA8Sint.
        assert_eq!(
            picture(74, 1, &[(-5i8) as u8, 7, 100, 127]),
            [[100, 7, 0, 127]]
        );
        // RGBA16Float with a NaN, an infinity and 1.
        let mut bytes = Vec::new();
        for pixel in [
            [f32::NAN, 0.0, 0.0, 1.0],
            [0.0, f32::INFINITY, 0.0, 1.0],
            [1.0, 1.0, 1.0, 1.0],
        ] {
            bytes.extend(pixel.iter().flat_map(|&v| half(v)));
        }
        let shown = picture(115, 3, &bytes);
        assert_eq!(shown[..2], [MAGENTA, MAGENTA]);
        assert_eq!(shown[2][3], 255);
        // R32Float.
        assert_eq!(picture(55, 2, &floats(&[f32::NAN, 0.0]))[0], MAGENTA);
        // Depth32Float, cleared to 0 and 1 with nothing between.
        assert_eq!(
            picture(252, 3, &floats(&[0.0, 1.0, f32::NAN])),
            [[0, 0, 0, 255], [255, 255, 255, 255], MAGENTA]
        );
        send!(device, "release"; ());
    }
}

/// A float's bits as a half.
fn half_bits(value: f32) -> u16 {
    match value {
        v if v.is_nan() => 0x7e00,
        v if v.is_infinite() => 0x7c00 | ((v < 0.0) as u16) << 15,
        0.0 => 0,
        1.0 => 0x3c00,
        _ => unimplemented!("only the values the tests use"),
    }
}

const CTX_SET_RESOURCE_MIN_LOD: usize = 55;
const CTX_GET_RESOURCE_MIN_LOD: usize = 56;

/// How a sampling case picks its mip, as MSL after `t0.sample(smp0, `.
const IMPLICIT: &str = "";

/// Draws to the 4x4 `target` with a sampler of `filter`, `aniso` and
/// `min_lod` (none bound if `filter` is `None`) reading a 64x64 texture
/// whose mip n is red n * 32, and gives the mip it read.
fn sampled_mip(
    gfx: &Gfx,
    target: P,
    filter: Option<u32>,
    aniso: u32,
    min_lod: f32,
    how: &str,
) -> f32 {
    unsafe {
        let body = if how == IMPLICIT {
            "t0.sample(smp0, input.position.xy * float2(1.0 / 64, 8.0 / 64))".to_string()
        } else {
            format!("t0.sample(smp0, float2(0.5, 0.5), {how})")
        };
        let shader = format!(
            "pixel ps_mip\n---\n{COMMON}\
        fragment float4 ps_mip(Out input [[stage_in]], texture2d<float> t0 [[texture(0)]], \
        sampler smp0 [[sampler(0)]]) {{ return {body}; }}\n"
        );
        let ps = gfx.shader(DEV_CREATE_PIXEL_SHADER, shader.as_bytes());
        call!(gfx.context, CTX_PS_SET_SHADER, ps => P, null::<P>() => *const P, 0u32 => u32; ());
        let mut sampler = null_mut();
        if let Some(filter) = filter {
            let desc = SamplerDesc {
                Filter: filter,
                AddressU: 1,
                AddressV: 1,
                AddressW: 1,
                MaxAnisotropy: aniso,
                ComparisonFunc: 1,
                MinLOD: min_lod,
                MaxLOD: f32::MAX,
                ..SamplerDesc::default()
            };
            call!(gfx.device, DEV_CREATE_SAMPLER_STATE, &desc => *const SamplerDesc, &mut sampler => *mut P; i32);
        }
        call!(gfx.context, CTX_PS_SET_SAMPLERS, 0u32 => u32, 1u32 => u32, &sampler => *const P; ());
        call!(gfx.context, CTX_DRAW, 6u32 => u32, 0u32 => u32; ());
        let pixels = gfx.read(target, 4, 4, RGBA8, 4);
        if !sampler.is_null() {
            release(sampler);
        }
        release(ps);
        pixel(&pixels, 4, 1, 1)[0] as f32 / 32.0
    }
}

/// A 64x64 texture whose mip n is red n * 32, and its view.
fn mip_texture(gfx: &Gfx) -> (P, P) {
    let mips: Vec<Vec<[u8; 4]>> = (0..7)
        .map(|i| vec![[(i * 32) as u8, 0, 0, 255]; 4096 >> (2 * i)])
        .collect();
    let init: Vec<SubresourceData> = mips
        .iter()
        .enumerate()
        .map(|(i, data)| SubresourceData {
            pSysMem: data.as_ptr().cast(),
            SysMemPitch: (256 >> i) as u32,
            SysMemSlicePitch: 0,
        })
        .collect();
    let mut desc = tex_desc(64, 64, RGBA8, BIND_SHADER_RESOURCE, USAGE_DEFAULT, 0);
    desc.MipLevels = 7;
    let image = gfx.texture(desc, &init);
    (image, srv_of(gfx, image, None))
}

#[test]
fn sampling_picks_the_mips_direct3d_does() {
    let gfx = Gfx::new();
    unsafe {
        let (image, srv) = mip_texture(&gfx);
        let (texture, view) = gfx.target(4, 4, RGBA8);
        let objects = gfx.geometry(gfx.context, &quad(-1.0, 1.0, 1.0, -1.0, 0.0, [1.0; 4]));
        call!(gfx.context, CTX_PS_SET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &srv => *const P; ());
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &view => *const P, null_mut::<c_void>() => P; ());
        gfx.viewport(gfx.context, 4, 4);
        let one_by_eight = "gradient2d(float2(1.0 / 64, 0), float2(0, 8.0 / 64))";
        // Anisotropic filtering picks the mip from the short axis, unless
        // the ratio is more than it allows.
        let cases: &[(Option<u32>, u32, f32, &str, f32)] = &[
            (Some(0x55), 8, 0.0, one_by_eight, 0.0),
            (Some(0x55), 4, 0.0, one_by_eight, 1.0),
            (Some(0x55), 16, 0.0, one_by_eight, 0.0),
            (Some(0x15), 1, 0.0, one_by_eight, 3.0),
            (
                Some(0x55),
                8,
                0.0,
                "gradient2d(float2(4.0 / 64, 0), float2(0, 4.0 / 64))",
                2.0,
            ),
            (
                Some(0x55),
                8,
                0.0,
                "gradient2d(float2(2.0 / 64, 0), float2(0, 16.0 / 64))",
                1.0,
            ),
            (
                Some(0x55),
                8,
                0.0,
                "gradient2d(float2(0.7071 / 64, 0.7071 / 64), float2(-5.657 / 64, 5.657 / 64))",
                0.0,
            ),
            (Some(0x55), 8, 0.0, IMPLICIT, 0.0),
            (Some(0x15), 1, 0.0, IMPLICIT, 3.0),
            (Some(0x15), 1, 0.0, "level(2.5)", 2.5),
            (Some(0x15), 1, 2.0, "level(0.0)", 2.0),
            // With no sampler bound, Direct3D's default is trilinear.
            (None, 1, 0.0, "level(2.5)", 2.5),
        ];
        for &(filter, aniso, min_lod, how, want) in cases {
            let got = sampled_mip(&gfx, texture, filter, aniso, min_lod, how);
            assert!(
                (got - want).abs() < 0.1,
                "filter {filter:?} aniso {aniso} min LOD {min_lod} {how:?}: mip {got}, not {want}"
            );
        }
        for object in objects.into_iter().chain([srv, view, texture, image]) {
            release(object);
        }
    }
}

#[test]
fn resource_min_lods_are_kept_but_dont_change_sampling() {
    let gfx = Gfx::new();
    unsafe {
        let (image, srv) = mip_texture(&gfx);
        let (texture, view) = gfx.target(4, 4, RGBA8);
        let objects = gfx.geometry(gfx.context, &quad(-1.0, 1.0, 1.0, -1.0, 0.0, [1.0; 4]));
        call!(gfx.context, CTX_PS_SET_SHADER_RESOURCES, 0u32 => u32, 1u32 => u32, &srv => *const P; ());
        call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &view => *const P, null_mut::<c_void>() => P; ());
        gfx.viewport(gfx.context, 4, 4);
        call!(gfx.context, CTX_SET_RESOURCE_MIN_LOD, image => P, 3.0f32 => f32; ());
        let got = call!(gfx.context, CTX_GET_RESOURCE_MIN_LOD, image => P; f32);
        assert_eq!(got, 3.0);
        // Metal could only clamp in the sampler, which other textures
        // share, so it doesn't.
        let mip = sampled_mip(&gfx, texture, Some(0x15), 1, 0.0, "level(0.0)");
        assert_eq!(mip, 0.0);
        for object in objects.into_iter().chain([srv, view, texture, image]) {
            release(object);
        }
    }
}

/// Not a test: how long draws take, shaped like Just Cause 3's frames.
/// cargo test --release --test d3d11 bench_draws -- --ignored --nocapture
#[test]
#[ignore]
fn bench_draws() {
    let gfx = Gfx::new();
    unsafe {
        let vs_code = format!(
            "vertex vs_bench\nPOSITION 0 0\nCOLOR 0 1\ncb 0 64\ncb 1 64\n---\n{COMMON}\
             struct In {{ float4 position [[attribute(0)]]; float4 color [[attribute(1)]]; }};\n\
             vertex Out vs_bench(In input [[stage_in]], constant float4* a [[buffer(0)]], constant float4* b [[buffer(1)]]) {{ Out o; o.position = input.position + a[0] * 0.0 + b[1] * 0.0; o.color = input.color; return o; }}\n"
        )
        .into_bytes();
        let ps_code = |tag: u32| {
            format!(
                "pixel ps_bench{tag}\ncb 0 16\n---\n{COMMON}\
                 fragment float4 ps_bench{tag}(Out input [[stage_in]], constant float4& c [[buffer(0)]], texture2d<float> t0 [[texture(0)]], texture2d<float> t1 [[texture(1)]], texture2d<float> t2 [[texture(2)]], sampler s [[sampler(0)]]) {{\n\
                 return c * {tag}.0 + t0.sample(s, input.color.xy) + t1.sample(s, input.color.xy) + t2.sample(s, input.color.xy); }}\n"
            )
            .into_bytes()
        };
        let targets: Vec<(P, P)> = (0..10).map(|_| gfx.target(64, 64, RGBA8)).collect();
        let objects = gfx.geometry_with(
            gfx.context,
            &quad(-1.0, 1.0, 1.0, -1.0, 0.5, [0.5; 4]),
            &vs_code,
        );
        let vbs: Vec<P> = (0..64)
            .map(|i| {
                let v = quad(-1.0, 1.0, 1.0 - i as f32 * 0.01, -1.0, 0.5, [0.5; 4]);
                gfx.buffer(bytes_of(&v), BIND_VERTEX_BUFFER, USAGE_DEFAULT, 0)
            })
            .collect();
        let indices: Vec<u16> = (0..6).collect();
        let ib = gfx.buffer(bytes_of(&indices), BIND_INDEX_BUFFER, USAGE_DEFAULT, 0);
        call!(gfx.context, CTX_IA_SET_INDEX_BUFFER, ib => P, R16_UINT => u32, 0u32 => u32; ());
        let textures: Vec<(P, P)> = (0..64)
            .map(|_| {
                let t = gfx.texture(
                    tex_desc(8, 8, RGBA8, BIND_SHADER_RESOURCE, USAGE_DEFAULT, 0),
                    &[],
                );
                (t, srv_of(&gfx, t, None))
            })
            .collect();
        let cbs: Vec<P> = (0..256)
            .map(|_| gfx.buffer(&[0u8; 64], BIND_CONSTANT_BUFFER, USAGE_DYNAMIC, CPU_WRITE))
            .collect();
        let shared_cb = gfx.buffer(&[0u8; 64], BIND_CONSTANT_BUFFER, USAGE_DEFAULT, 0);
        let ps_cb = gfx.buffer(&[0u8; 16], BIND_CONSTANT_BUFFER, USAGE_DEFAULT, 0);
        let pss: Vec<P> = (1..=4)
            .map(|t| gfx.shader(DEV_CREATE_PIXEL_SHADER, &ps_code(t)))
            .collect();
        call!(gfx.context, CTX_PS_SET_CONSTANT_BUFFERS, 0u32 => u32, 1u32 => u32, &ps_cb => *const P; ());
        gfx.viewport(gfx.context, 64, 64);
        let stride = size_of::<Vertex>() as u32;
        let offset = 0u32;
        let map = std::env::var("BENCH_MAP").map_or(true, |m| m != "0");
        let frame = |draws: usize| {
            for d in 0..draws {
                if d % 200 == 0 {
                    let view = targets[(d / 200) % targets.len()].1;
                    call!(gfx.context, CTX_OM_SET_RENDER_TARGETS, 1u32 => u32, &view => *const P, null_mut::<c_void>() => P; ());
                }
                if d % 20 == 0 {
                    call!(gfx.context, CTX_PS_SET_SHADER, pss[(d / 20) % pss.len()] => P, null::<P>() => *const P, 0u32 => u32; ());
                }
                let cb = cbs[d % cbs.len()];
                if map {
                    let mut mapped = MappedSubresource {
                        pData: null_mut(),
                        RowPitch: 0,
                        DepthPitch: 0,
                    };
                    call!(gfx.context, CTX_MAP, cb => P, 0u32 => u32, MAP_WRITE_DISCARD => u32, 0u32 => u32, &mut mapped => *mut MappedSubresource; i32);
                    std::ptr::write_bytes(mapped.pData.cast::<u8>(), d as u8, 64);
                    call!(gfx.context, CTX_UNMAP, cb => P, 0u32 => u32; ());
                }
                let vs_cbs = [cb, shared_cb];
                call!(gfx.context, CTX_VS_SET_CONSTANT_BUFFERS, 0u32 => u32, 2u32 => u32, vs_cbs.as_ptr() => *const P; ());
                let srvs = [
                    textures[d % 64].1,
                    textures[(d / 3) % 64].1,
                    textures[(d / 7) % 64].1,
                ];
                call!(gfx.context, CTX_PS_SET_SHADER_RESOURCES, 0u32 => u32, 3u32 => u32, srvs.as_ptr() => *const P; ());
                let vb = vbs[(d / 2) % 64];
                call!(gfx.context, CTX_IA_SET_VERTEX_BUFFERS, 0u32 => u32, 1u32 => u32, &vb => *const P, &stride => *const u32, &offset => *const u32; ());
                call!(gfx.context, CTX_DRAW_INDEXED, 6u32 => u32, 0u32 => u32, 0i32 => i32; ());
            }
            call!(gfx.context, CTX_FLUSH; ());
        };
        // Warm the pipelines.
        frame(2000);
        let _ = gfx.read(targets[0].0, 64, 64, RGBA8, 4);
        let frames: usize = std::env::var("BENCH_FRAMES")
            .ok()
            .and_then(|f| f.parse().ok())
            .unwrap_or(60);
        let start = Instant::now();
        for _ in 0..frames {
            frame(2000);
        }
        let _ = gfx.read(targets[0].0, 64, 64, RGBA8, 4);
        let took = start.elapsed();
        let threads = |when: &str| {
            let out = std::process::Command::new("ps")
                .args(["-M", "-p", &std::process::id().to_string()])
                .output()
                .unwrap();
            for line in String::from_utf8_lossy(&out.stdout).lines().skip(1) {
                let f: Vec<&str> = line.split_whitespace().collect();
                let secs = |t: &str| {
                    let (m, s) = t.split_once(':').unwrap_or(("0", "0"));
                    m.parse::<f64>().unwrap_or(0.0) * 60.0 + s.parse::<f64>().unwrap_or(0.0)
                };
                if f.len() > 3 && f[f.len() - 1].contains(':') {
                    let cpu = secs(f[f.len() - 2]) + secs(f[f.len() - 1]);
                    if cpu > 0.05 {
                        println!(
                            "THREAD {when} {:.3} us a draw",
                            cpu * 1e6 / (frames * 2000) as f64
                        );
                    }
                }
            }
        };
        threads("after");
        println!(
            "BENCH {:.3} us a draw, {:.2} ms a 2000-draw frame",
            took.as_secs_f64() * 1e6 / (frames * 2000) as f64,
            took.as_secs_f64() * 1e3 / frames as f64
        );
        let _ = (
            objects, vbs, ib, textures, cbs, pss, targets, shared_cb, ps_cb,
        );
    }
}
