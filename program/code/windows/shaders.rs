//! Translates Direct3D 11 shaders (DXBC, shader model 4 and 5) into Metal
//! Shading Language, which macOS compiles. See mod.rs for the shared contract.
//!
//! This is the agreed interface between this file and d3d11.rs. Its builder
//! may add to it, but d3d11.rs relies on what's here.
//!
//! # How the translation works
//!
//! DXBC registers have no types, so every register becomes a `uint4` and each
//! instruction reinterprets the bits as the type it works on, as Direct3D
//! does. The shader's code becomes a function that works on a `Regs` struct
//! of all its registers. The entry function copies the stage's inputs into
//! `Regs`, calls it, and copies the outputs back out.
//!
//! Metal compiles the result with its default options (`MTLCompileOptions`
//! with nothing set). It needs Metal Shading Language 2.3 (macOS 11), except
//! that a shader with typed UAV atomics needs 3.1 (macOS 14).
//!
//! # Stages Metal doesn't have
//!
//! Metal has no hull or geometry shaders, and its tessellator gets its
//! factors from a buffer, so those stages run as compute kernels, which
//! pass vertices through buffers ([`Buffer::StageIn`] and the others). Each
//! vertex in those buffers is the stage's output registers in order, as
//! `uint4`s, so it is `output_registers` × 16 bytes long. The steps are:
//!
//! - **Vertex shader** for a draw with hull or geometry shaders: run
//!   [`Translated::buffer_entry`] instead of `entry`, with rasterization off
//!   and the same vertex buffers. Each vertex goes in [`Buffer::StageOut`] at
//!   `(instance_id - base_instance) * vertices + vertex_id`, where `vertex_id`
//!   is Metal's, and `vertices` is from [`StageParams`].
//! - **Hull shader**: dispatch `entry` with a grid of `patches × instances`
//!   threads, any group size. Each thread reads its patch's control points
//!   from [`Buffer::StageIn`] (the vertex shader's [`Buffer::StageOut`]),
//!   finding them through the index buffer if there is one. It writes the
//!   output control points to [`Buffer::StageOut`], the patch constants to
//!   [`Buffer::Patches`], and the factors for Metal's tessellator, as
//!   `MTLTriangleTessellationFactorsHalf` or `MTLQuadTessellationFactorsHalf`,
//!   to [`Buffer::TessFactors`]. Patch `p` of instance `i` is number
//!   `i * patches + p` in each.
//! - **Domain shader**: `entry` is a post-tessellation vertex function. Draw
//!   with `drawPatches`, the hull shader's buffers as its [`Buffer::StageIn`],
//!   [`Buffer::Patches`] and tessellation factor buffer, base instance 0, and
//!   the pipeline settings in [`Translated::tessellation`].
//! - **Geometry shader**: dispatch `entry` with a grid of `primitives ×
//!   (instances × geometry instances)` threads. Each thread reads its
//!   primitive's vertices like the hull shader, and writes what it emits to
//!   [`Buffer::StageOut`] as a list of points, lines or triangles, at most
//!   [`Geometry::vertices`] for each thread, and how many it wrote to
//!   [`Buffer::Counts`]. Then draw that list, with
//!   `primitives × instances × geometry instances × vertices` vertices, using
//!   [`Translated::draw_entry`] as the vertex function and the same
//!   [`Buffer::StageOut`] and [`Buffer::Counts`]. It moves the unused vertices
//!   off the screen. That buffer is also what stream output would copy from.
//!   Only stream 0 is kept, and a geometry shader can't follow a domain
//!   shader, because Metal can't write tessellated vertices to a buffer.

use std::collections::{BTreeMap, BTreeSet};

/// Which part of the pipeline a shader is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Vertex,
    Pixel,
    Geometry,
    Hull,
    Domain,
    Compute,
}

/// Where Metal finds each Direct3D resource. Direct3D numbers its slots per
/// kind (b0, t0, s0, u0), and Metal numbers buffers, textures and samplers.
/// Constant buffer `bN` is Metal buffer `CONSTANT_BUFFERS + N`, texture or
/// typed buffer `tN` is Metal texture `N`, sampler `sN` is Metal sampler `N`,
/// and UAV `uN` is Metal texture or buffer `UAVS + N`. Vertex buffer slot `N`
/// is usually Metal buffer `VERTEX_BUFFERS + N`.
///
/// Metal has only 31 buffer slots, so `UAVS + N` is only for UAV textures and
/// typed buffers. Raw and structured buffers (`ByteAddressBuffer`,
/// `StructuredBuffer` and their RW versions) are Metal buffers, and
/// [`Translated::buffers`] says which slot each one uses. Those slots count
/// down from 30, and d3d11.rs moves vertex buffers out of their way.
pub const CONSTANT_BUFFERS: u32 = 0;
pub const VERTEX_BUFFERS: u32 = 16;
pub const UAVS: u32 = 64;

// Vertex shader input register `vN` is Metal `[[attribute(N)]]`, so d3d11.rs
// matches the game's input layout to `inputs` by semantic. Values passed
// between stages are named by semantic, as `[[user(TEXCOORD3)]]`, because
// Direct3D matches them by semantic, not by register.
//
// Each one is a 4-component vector of the element's type, whatever its mask,
// with the element's first component in x. Pixel shader output `SV_TargetN`
// is `[[color(N)]]`, also a 4-component vector.
//
// `SV_VertexID` is Metal's `vertex_id - base_vertex`, and `SV_InstanceID` is
// `instance_id - base_instance`, as in Direct3D. Metal has no
// `SV_CullDistance`, so those are left out.

/// A vertex shader input or pixel shader output that a pipeline must match.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signature {
    /// Such as "POSITION" or "SV_Target".
    pub semantic: String,
    pub index: u32,
    /// The register it uses in the shader.
    pub register: u32,
    /// Which of x, y, z, w it uses, as bits 1, 2, 4 and 8.
    pub mask: u8,
}

/// A shader ready for Metal.
#[derive(Clone, Debug)]
pub struct Translated {
    pub stage: Stage,
    /// Metal Shading Language source.
    pub msl: String,
    /// The function to use in `msl`.
    pub entry: String,
    /// The input signature, without system values such as SV_VertexID.
    pub inputs: Vec<Signature>,
    /// The output signature, without system values except SV_Target.
    pub outputs: Vec<Signature>,
    /// Compute shaders' thread group size. Hull and geometry shaders can use
    /// any size; this is a good one.
    pub threads: [u32; 3],
    /// The Metal buffers it uses besides constant and vertex buffers, and
    /// the slot of each.
    pub buffers: Vec<(Buffer, u32)>,
    /// The constant buffers it reads, as slot and size in bytes. Metal reads
    /// past the end of a smaller buffer, so bind at least that much.
    pub constant_buffers: Vec<(u32, u32)>,
    /// For a vertex shader, a vertex function that writes its outputs to
    /// [`Buffer::StageOut`] for a hull or geometry shader. See the top of
    /// this file.
    pub buffer_entry: Option<String>,
    /// For a geometry shader, the vertex function that draws what it wrote.
    pub draw_entry: Option<String>,
    /// How many `uint4`s each vertex or control point this stage writes to
    /// [`Buffer::StageOut`] has.
    pub output_registers: u32,
    /// For hull and domain shaders.
    pub tessellation: Option<Tessellation>,
    /// For geometry shaders.
    pub geometry: Option<Geometry>,
    /// For pixel shaders that must run depth and stencil tests first
    /// (`[earlydepthstencil]`).
    pub early_depth: bool,
}

/// A Metal buffer that a shader needs, besides constant and vertex buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Buffer {
    /// `tN`, a raw or structured buffer.
    Resource(u32),
    /// `uN`, a raw or structured buffer.
    Uav(u32),
    /// The hidden counter of `uN` (append and consume buffers, and
    /// `IncrementCounter`), one `uint`.
    Counter(u32),
    /// The size in bytes of each raw and structured buffer, as 256 `uint`s:
    /// `tN`'s at N and `uN`'s at 128 + N. Reads past the end give 0 and
    /// writes past it do nothing, as in Direct3D.
    ///
    /// For typed buffers, which are Metal textures, the same place has how
    /// many elements the texture starts before the view's first one, as
    /// Metal can only start them at aligned offsets. Shaders add it to
    /// each element they read or write.
    Sizes,
    /// A [`StageParams`].
    Params,
    /// The draw's index buffer, if it has one, starting at its first byte.
    Indices,
    /// The previous stage's [`Buffer::StageOut`].
    StageIn,
    /// The vertices this stage writes for the next one.
    StageOut,
    /// Hull shader patch constants, each `patch_registers` `uint4`s.
    Patches,
    /// The hull shader's factors for Metal's tessellator.
    TessFactors,
    /// How many vertices each geometry shader thread wrote, one `uint` each.
    Counts,
}

/// What a draw tells the hull, domain and geometry shader kernels, as a
/// Metal `constant` struct of the same layout.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StageParams {
    /// How many `uint4`s each vertex in [`Buffer::StageIn`] has: the
    /// previous stage's `output_registers`.
    pub input_stride: u32,
    /// 0 for a draw without an index buffer, otherwise 2 or 4 bytes.
    pub index_size: u32,
    /// The first index, or for a draw without indices, the first vertex.
    pub first: u32,
    /// Added to each index.
    pub base_vertex: i32,
    /// How many patches or primitives each instance has.
    pub count: u32,
    /// How many vertices the vertex shader wrote for each instance.
    pub vertices: u32,
    /// How many instances the draw has.
    pub instances: u32,
    /// The hull shader's `patch_registers`, for the domain shader.
    pub patch_stride: u32,
    /// For geometry shaders: 1 if the draw's primitives are strips.
    pub strip: u32,
}

/// What Metal's tessellator needs to know. The values are Direct3D's.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tessellation {
    /// 2 for triangles, 3 for quads.
    pub domain: u32,
    /// 1 integer, 2 pow2, 3 fractional odd, 4 fractional even.
    pub partitioning: u32,
    /// 1 point, 2 line, 3 clockwise triangles, 4 counterclockwise.
    pub output_primitive: u32,
    pub input_points: u32,
    pub output_points: u32,
    pub max_factor: f32,
    /// How many `uint4`s each patch in [`Buffer::Patches`] has.
    pub patch_registers: u32,
}

/// How a geometry shader's kernel runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    /// How many vertices each input primitive has.
    pub input_vertices: u32,
    /// What it draws: 1 points, 2 lines or 3 triangles, as lists.
    pub output_primitive: u32,
    /// The most vertices each thread writes to [`Buffer::StageOut`].
    pub vertices: u32,
    /// `[instance(N)]`: how many times it runs for each primitive.
    pub instances: u32,
}

/// Translates a DXBC shader, as the game gives it to `CreateVertexShader` and
/// the others. Returns why if it can't.
pub fn translate(dxbc: &[u8]) -> Result<Translated, String> {
    let mut container = parse_container(dxbc)?;
    let (version, code) = decode(container.code)?;
    let stage = match version >> 16 {
        0 => Stage::Pixel,
        1 => Stage::Vertex,
        2 => Stage::Geometry,
        3 => Stage::Hull,
        4 => Stage::Domain,
        5 => Stage::Compute,
        other => return Err(format!("unknown shader type {other}")),
    };
    let model = ((version >> 4) & 0xf, version & 0xf);
    if model.0 < 4 || model > (5, 0) {
        return Err(format!(
            "shader model {}.{} isn't supported",
            model.0, model.1
        ));
    }
    // A few signatures name SV_Position without marking it as one.
    let positions = match stage {
        Stage::Pixel => &mut container.inputs,
        Stage::Vertex | Stage::Domain | Stage::Geometry => &mut container.outputs,
        _ => &mut Vec::new(),
    };
    for element in positions {
        if element.system == 0 && element.semantic.eq_ignore_ascii_case("SV_Position") {
            element.system = 1;
        }
    }
    Generator::new(stage, &container, code)?.translate()
}

// ---- Reading DXBC ----
// A DXBC file is a list of chunks. "SHDR" or "SHEX" holds the program as
// 32-bit tokens, and "ISGN", "OSGN" and the others its signatures. Microsoft
// documents the tokens in d3d11TokenizedProgramFormat.hpp, in the Windows
// Driver Kit.

/// One element of a signature chunk.
#[derive(Clone, Debug)]
struct Element {
    semantic: String,
    index: u32,
    /// Direct3D's system value number, such as 1 for SV_Position.
    system: u32,
    /// 1 uint, 2 int, 3 float.
    kind: u32,
    register: u32,
    mask: u8,
    stream: u32,
}

struct Container<'a> {
    code: &'a [u8],
    inputs: Vec<Element>,
    outputs: Vec<Element>,
    patch: Vec<Element>,
}

fn u32_at(data: &[u8], at: usize) -> Result<u32, String> {
    data.get(at..at + 4)
        .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
        .ok_or_else(|| "the shader is cut off".to_string())
}

fn parse_container(dxbc: &[u8]) -> Result<Container<'_>, String> {
    if dxbc.get(..4) != Some(b"DXBC") {
        return Err("this isn't a DXBC shader".into());
    }
    let size = (u32_at(dxbc, 24)? as usize).min(dxbc.len());
    let dxbc = &dxbc[..size];
    let count = u32_at(dxbc, 28)? as usize;
    let mut container = Container {
        code: &[],
        inputs: Vec::new(),
        outputs: Vec::new(),
        patch: Vec::new(),
    };
    for chunk in 0..count.min(64) {
        let start = u32_at(dxbc, 32 + 4 * chunk)? as usize;
        let tag = dxbc.get(start..start + 4).ok_or("a chunk is cut off")?;
        let length = u32_at(dxbc, start + 4)? as usize;
        let body = dxbc
            .get(start + 8..start + 8 + length)
            .ok_or("a chunk is cut off")?;
        match tag {
            b"SHDR" | b"SHEX" => container.code = body,
            b"ISGN" => container.inputs = parse_signature(body, 6)?,
            b"ISG1" => container.inputs = parse_signature(body, 8)?,
            b"OSGN" => container.outputs = parse_signature(body, 6)?,
            b"OSG5" => container.outputs = parse_signature(body, 7)?,
            b"OSG1" => container.outputs = parse_signature(body, 8)?,
            b"PCSG" => container.patch = parse_signature(body, 6)?,
            b"PSG1" => container.patch = parse_signature(body, 8)?,
            _ => {}
        }
    }
    if container.code.is_empty() {
        return Err("the shader has no program".into());
    }
    Ok(container)
}

/// Reads a signature whose elements are `words` 32-bit words long. Longer
/// ones start with the stream number.
fn parse_signature(body: &[u8], words: usize) -> Result<Vec<Element>, String> {
    let count = u32_at(body, 0)? as usize;
    let first = u32_at(body, 4)? as usize;
    let mut elements = Vec::new();
    for item in 0..count.min(256) {
        let mut at = first + item * words * 4;
        let stream = match words {
            6 => 0,
            _ => {
                at += 4;
                u32_at(body, at - 4)?
            }
        };
        let name_at = u32_at(body, at)? as usize;
        let name = body.get(name_at..).unwrap_or_default();
        let name = &name[..name.iter().position(|&b| b == 0).unwrap_or(name.len())];
        elements.push(Element {
            semantic: String::from_utf8_lossy(name).into_owned(),
            index: u32_at(body, at + 4)?,
            system: u32_at(body, at + 8)?,
            kind: u32_at(body, at + 12)?,
            register: u32_at(body, at + 16)?,
            mask: (u32_at(body, at + 20)? & 0xf) as u8,
            stream,
        });
    }
    Ok(elements)
}

/// What an operand names: a register file, such as temps or inputs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
#[allow(dead_code)]
enum File {
    Temp = 0,
    Input = 1,
    Output = 2,
    IndexableTemp = 3,
    Immediate32 = 4,
    Immediate64 = 5,
    Sampler = 6,
    Resource = 7,
    ConstantBuffer = 8,
    ImmediateConstantBuffer = 9,
    Label = 10,
    PrimitiveId = 11,
    OutputDepth = 12,
    Null = 13,
    Rasterizer = 14,
    OutputCoverageMask = 15,
    Stream = 16,
    FunctionBody = 17,
    FunctionTable = 18,
    Interface = 19,
    FunctionInput = 20,
    FunctionOutput = 21,
    OutputControlPointId = 22,
    ForkInstanceId = 23,
    JoinInstanceId = 24,
    InputControlPoint = 25,
    OutputControlPoint = 26,
    InputPatchConstant = 27,
    DomainPoint = 28,
    ThisPointer = 29,
    Uav = 30,
    GroupShared = 31,
    ThreadId = 32,
    GroupId = 33,
    ThreadIdInGroup = 34,
    CoverageMask = 35,
    ThreadIndexInGroup = 36,
    GsInstanceId = 37,
    OutputDepthGreaterEqual = 38,
    OutputDepthLessEqual = 39,
    CycleCounter = 40,
    OutputStencilRef = 41,
    InnerCoverage = 42,
}

impl File {
    fn from(number: u32) -> Result<File, String> {
        if number <= 42 {
            // SAFETY: File is repr(u32) and has every value from 0 to 42.
            Ok(unsafe { std::mem::transmute::<u32, File>(number) })
        } else {
            Err(format!("unknown operand type {number}"))
        }
    }
}

/// One index of an operand, such as the 3 in `cb0[r1.x + 3]`.
#[derive(Clone, Debug)]
struct Index {
    value: u32,
    relative: Option<Box<Operand>>,
}

#[derive(Clone, Debug)]
struct Operand {
    file: File,
    /// How many components it has: 0, 1 or 4.
    components: u8,
    /// For a destination, the components written, as bits 1, 2, 4, 8.
    mask: u8,
    /// For a source, which component each of x, y, z, w reads.
    swizzle: [u8; 4],
    indices: Vec<Index>,
    negate: bool,
    absolute: bool,
    /// The values of an immediate operand.
    values: [u32; 4],
}

impl Instruction {
    /// Whether any component is `precise`, which mustn't be fused.
    fn precise(&self) -> bool {
        (self.controls >> 8) & 0xf != 0
    }
}

impl Operand {
    fn index(&self, which: usize) -> u32 {
        self.indices.get(which).map_or(0, |index| index.value)
    }
    /// The components a source operand reads for each written component.
    fn select(&self, components: &[usize]) -> Vec<usize> {
        components
            .iter()
            .map(|&c| match self.components {
                1 => 0,
                _ => self.swizzle[c] as usize,
            })
            .collect()
    }
}

#[derive(Clone, Debug)]
struct Instruction {
    opcode: u32,
    /// Bits 11 to 23 of the opcode token, which each opcode uses its own way.
    controls: u32,
    saturate: bool,
    /// For `if`, `breakc` and the others: whether they test for not zero.
    nonzero: bool,
    /// Immediate texel offsets, from `aoffimmi`.
    offsets: [i32; 3],
    /// The resource dimension and return types from extended tokens.
    dimension: u32,
    returns: [u32; 4],
    stride: u32,
    operands: Vec<Operand>,
    /// For opcodes whose operands aren't operands, the raw tokens after the
    /// opcode token(s).
    raw: Vec<u32>,
}

/// Opcode numbers used by name.
#[allow(dead_code)]
mod op {
    pub const ADD: u32 = 0;
    pub const AND: u32 = 1;
    pub const BREAK: u32 = 2;
    pub const BREAKC: u32 = 3;
    pub const CALL: u32 = 4;
    pub const CALLC: u32 = 5;
    pub const CASE: u32 = 6;
    pub const CONTINUE: u32 = 7;
    pub const CONTINUEC: u32 = 8;
    pub const CUT: u32 = 9;
    pub const DEFAULT: u32 = 10;
    pub const DERIV_RTX: u32 = 11;
    pub const DERIV_RTY: u32 = 12;
    pub const DISCARD: u32 = 13;
    pub const DIV: u32 = 14;
    pub const DP2: u32 = 15;
    pub const DP3: u32 = 16;
    pub const DP4: u32 = 17;
    pub const ELSE: u32 = 18;
    pub const EMIT: u32 = 19;
    pub const EMITTHENCUT: u32 = 20;
    pub const ENDIF: u32 = 21;
    pub const ENDLOOP: u32 = 22;
    pub const ENDSWITCH: u32 = 23;
    pub const EQ: u32 = 24;
    pub const EXP: u32 = 25;
    pub const FRC: u32 = 26;
    pub const FTOI: u32 = 27;
    pub const FTOU: u32 = 28;
    pub const GE: u32 = 29;
    pub const IADD: u32 = 30;
    pub const IF: u32 = 31;
    pub const IEQ: u32 = 32;
    pub const IGE: u32 = 33;
    pub const ILT: u32 = 34;
    pub const IMAD: u32 = 35;
    pub const IMAX: u32 = 36;
    pub const IMIN: u32 = 37;
    pub const IMUL: u32 = 38;
    pub const INE: u32 = 39;
    pub const INEG: u32 = 40;
    pub const ISHL: u32 = 41;
    pub const ISHR: u32 = 42;
    pub const ITOF: u32 = 43;
    pub const LABEL: u32 = 44;
    pub const LD: u32 = 45;
    pub const LD_MS: u32 = 46;
    pub const LOG: u32 = 47;
    pub const LOOP: u32 = 48;
    pub const LT: u32 = 49;
    pub const MAD: u32 = 50;
    pub const MIN: u32 = 51;
    pub const MAX: u32 = 52;
    pub const CUSTOMDATA: u32 = 53;
    pub const MOV: u32 = 54;
    pub const MOVC: u32 = 55;
    pub const MUL: u32 = 56;
    pub const NE: u32 = 57;
    pub const NOP: u32 = 58;
    pub const NOT: u32 = 59;
    pub const OR: u32 = 60;
    pub const RESINFO: u32 = 61;
    pub const RET: u32 = 62;
    pub const RETC: u32 = 63;
    pub const ROUND_NE: u32 = 64;
    pub const ROUND_NI: u32 = 65;
    pub const ROUND_PI: u32 = 66;
    pub const ROUND_Z: u32 = 67;
    pub const RSQ: u32 = 68;
    pub const SAMPLE: u32 = 69;
    pub const SAMPLE_C: u32 = 70;
    pub const SAMPLE_C_LZ: u32 = 71;
    pub const SAMPLE_L: u32 = 72;
    pub const SAMPLE_D: u32 = 73;
    pub const SAMPLE_B: u32 = 74;
    pub const SQRT: u32 = 75;
    pub const SWITCH: u32 = 76;
    pub const SINCOS: u32 = 77;
    pub const UDIV: u32 = 78;
    pub const ULT: u32 = 79;
    pub const UGE: u32 = 80;
    pub const UMUL: u32 = 81;
    pub const UMAD: u32 = 82;
    pub const UMAX: u32 = 83;
    pub const UMIN: u32 = 84;
    pub const USHR: u32 = 85;
    pub const UTOF: u32 = 86;
    pub const XOR: u32 = 87;
    pub const DCL_RESOURCE: u32 = 88;
    pub const DCL_CONSTANT_BUFFER: u32 = 89;
    pub const DCL_SAMPLER: u32 = 90;
    pub const DCL_INDEX_RANGE: u32 = 91;
    pub const DCL_GS_OUTPUT_TOPOLOGY: u32 = 92;
    pub const DCL_GS_INPUT_PRIMITIVE: u32 = 93;
    pub const DCL_MAX_OUTPUT_VERTEX_COUNT: u32 = 94;
    pub const DCL_INPUT: u32 = 95;
    pub const DCL_INPUT_SGV: u32 = 96;
    pub const DCL_INPUT_SIV: u32 = 97;
    pub const DCL_INPUT_PS: u32 = 98;
    pub const DCL_INPUT_PS_SGV: u32 = 99;
    pub const DCL_INPUT_PS_SIV: u32 = 100;
    pub const DCL_OUTPUT: u32 = 101;
    pub const DCL_OUTPUT_SGV: u32 = 102;
    pub const DCL_OUTPUT_SIV: u32 = 103;
    pub const DCL_TEMPS: u32 = 104;
    pub const DCL_INDEXABLE_TEMP: u32 = 105;
    pub const DCL_GLOBAL_FLAGS: u32 = 106;
    pub const LOD: u32 = 108;
    pub const GATHER4: u32 = 109;
    pub const SAMPLE_POS: u32 = 110;
    pub const SAMPLE_INFO: u32 = 111;
    pub const HS_DECLS: u32 = 113;
    pub const HS_CONTROL_POINT_PHASE: u32 = 114;
    pub const HS_FORK_PHASE: u32 = 115;
    pub const HS_JOIN_PHASE: u32 = 116;
    pub const EMIT_STREAM: u32 = 117;
    pub const CUT_STREAM: u32 = 118;
    pub const EMITTHENCUT_STREAM: u32 = 119;
    pub const INTERFACE_CALL: u32 = 120;
    pub const BUFINFO: u32 = 121;
    pub const DERIV_RTX_COARSE: u32 = 122;
    pub const DERIV_RTX_FINE: u32 = 123;
    pub const DERIV_RTY_COARSE: u32 = 124;
    pub const DERIV_RTY_FINE: u32 = 125;
    pub const GATHER4_C: u32 = 126;
    pub const GATHER4_PO: u32 = 127;
    pub const GATHER4_PO_C: u32 = 128;
    pub const RCP: u32 = 129;
    pub const F32TOF16: u32 = 130;
    pub const F16TOF32: u32 = 131;
    pub const UADDC: u32 = 132;
    pub const USUBB: u32 = 133;
    pub const COUNTBITS: u32 = 134;
    pub const FIRSTBIT_HI: u32 = 135;
    pub const FIRSTBIT_LO: u32 = 136;
    pub const FIRSTBIT_SHI: u32 = 137;
    pub const UBFE: u32 = 138;
    pub const IBFE: u32 = 139;
    pub const BFI: u32 = 140;
    pub const BFREV: u32 = 141;
    pub const SWAPC: u32 = 142;
    pub const DCL_STREAM: u32 = 143;
    pub const DCL_FUNCTION_BODY: u32 = 144;
    pub const DCL_FUNCTION_TABLE: u32 = 145;
    pub const DCL_INTERFACE: u32 = 146;
    pub const DCL_INPUT_CONTROL_POINT_COUNT: u32 = 147;
    pub const DCL_OUTPUT_CONTROL_POINT_COUNT: u32 = 148;
    pub const DCL_TESS_DOMAIN: u32 = 149;
    pub const DCL_TESS_PARTITIONING: u32 = 150;
    pub const DCL_TESS_OUTPUT_PRIMITIVE: u32 = 151;
    pub const DCL_HS_MAX_TESSFACTOR: u32 = 152;
    pub const DCL_HS_FORK_PHASE_INSTANCE_COUNT: u32 = 153;
    pub const DCL_HS_JOIN_PHASE_INSTANCE_COUNT: u32 = 154;
    pub const DCL_THREAD_GROUP: u32 = 155;
    pub const DCL_UAV_TYPED: u32 = 156;
    pub const DCL_UAV_RAW: u32 = 157;
    pub const DCL_UAV_STRUCTURED: u32 = 158;
    pub const DCL_TGSM_RAW: u32 = 159;
    pub const DCL_TGSM_STRUCTURED: u32 = 160;
    pub const DCL_RESOURCE_RAW: u32 = 161;
    pub const DCL_RESOURCE_STRUCTURED: u32 = 162;
    pub const LD_UAV_TYPED: u32 = 163;
    pub const STORE_UAV_TYPED: u32 = 164;
    pub const LD_RAW: u32 = 165;
    pub const STORE_RAW: u32 = 166;
    pub const LD_STRUCTURED: u32 = 167;
    pub const STORE_STRUCTURED: u32 = 168;
    pub const ATOMIC_AND: u32 = 169;
    pub const ATOMIC_OR: u32 = 170;
    pub const ATOMIC_XOR: u32 = 171;
    pub const ATOMIC_CMP_STORE: u32 = 172;
    pub const ATOMIC_IADD: u32 = 173;
    pub const ATOMIC_IMAX: u32 = 174;
    pub const ATOMIC_IMIN: u32 = 175;
    pub const ATOMIC_UMAX: u32 = 176;
    pub const ATOMIC_UMIN: u32 = 177;
    pub const IMM_ATOMIC_ALLOC: u32 = 178;
    pub const IMM_ATOMIC_CONSUME: u32 = 179;
    pub const IMM_ATOMIC_IADD: u32 = 180;
    pub const IMM_ATOMIC_AND: u32 = 181;
    pub const IMM_ATOMIC_OR: u32 = 182;
    pub const IMM_ATOMIC_XOR: u32 = 183;
    pub const IMM_ATOMIC_EXCH: u32 = 184;
    pub const IMM_ATOMIC_CMP_EXCH: u32 = 185;
    pub const IMM_ATOMIC_IMAX: u32 = 186;
    pub const IMM_ATOMIC_IMIN: u32 = 187;
    pub const IMM_ATOMIC_UMAX: u32 = 188;
    pub const IMM_ATOMIC_UMIN: u32 = 189;
    pub const SYNC: u32 = 190;
    pub const EVAL_SNAPPED: u32 = 203;
    pub const EVAL_SAMPLE_INDEX: u32 = 204;
    pub const EVAL_CENTROID: u32 = 205;
    pub const DCL_GS_INSTANCE_COUNT: u32 = 206;
    pub const ABORT: u32 = 207;
    pub const DEBUG_BREAK: u32 = 208;
    pub const MSAD: u32 = 213;
}

/// Declarations whose operand tokens are followed by more raw tokens, or
/// that have no operands at all. Their tokens go in `raw` after the operands.
fn operand_count(opcode: u32) -> Option<usize> {
    use op::*;
    Some(match opcode {
        DCL_GLOBAL_FLAGS
        | DCL_TEMPS
        | DCL_GS_OUTPUT_TOPOLOGY
        | DCL_GS_INPUT_PRIMITIVE
        | DCL_MAX_OUTPUT_VERTEX_COUNT
        | DCL_INPUT_CONTROL_POINT_COUNT
        | DCL_OUTPUT_CONTROL_POINT_COUNT
        | DCL_TESS_DOMAIN
        | DCL_TESS_PARTITIONING
        | DCL_TESS_OUTPUT_PRIMITIVE
        | DCL_HS_MAX_TESSFACTOR
        | DCL_HS_FORK_PHASE_INSTANCE_COUNT
        | DCL_HS_JOIN_PHASE_INSTANCE_COUNT
        | DCL_THREAD_GROUP
        | DCL_INDEXABLE_TEMP
        | DCL_GS_INSTANCE_COUNT
        | DCL_FUNCTION_BODY
        | DCL_FUNCTION_TABLE
        | DCL_INTERFACE
        | HS_DECLS
        | HS_CONTROL_POINT_PHASE
        | HS_FORK_PHASE
        | HS_JOIN_PHASE
        | NOP
        | ABORT
        | DEBUG_BREAK => 0,
        // One operand, then a raw count or stride.
        DCL_INPUT_SGV
        | DCL_INPUT_SIV
        | DCL_INPUT_PS_SGV
        | DCL_INPUT_PS_SIV
        | DCL_OUTPUT_SGV
        | DCL_OUTPUT_SIV
        | DCL_INDEX_RANGE
        | DCL_RESOURCE
        | DCL_UAV_TYPED
        | DCL_TGSM_RAW
        | DCL_TGSM_STRUCTURED
        | DCL_RESOURCE_STRUCTURED
        | DCL_UAV_STRUCTURED => 1,
        _ => return None,
    })
}

fn decode(code: &[u8]) -> Result<(u32, Vec<Instruction>), String> {
    let words: Vec<u32> = code
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&b| u32::from_le_bytes(b))
        .collect();
    if words.len() < 2 {
        return Err("the program is cut off".into());
    }
    let version = words[0];
    let length = (words[1] as usize).min(words.len());
    let mut instructions = Vec::new();
    let mut at = 2;
    while at < length {
        let token = words[at];
        let opcode = token & 0x7ff;
        let size = match opcode {
            op::CUSTOMDATA => *words.get(at + 1).ok_or("the program is cut off")? as usize,
            _ => ((token >> 24) & 0x7f) as usize,
        };
        if size == 0 || at + size > length {
            return Err(format!("instruction {opcode} has a bad length"));
        }
        instructions.push(decode_instruction(&words[at..at + size])?);
        at += size;
    }
    Ok((version, instructions))
}

fn decode_instruction(words: &[u32]) -> Result<Instruction, String> {
    let token = words[0];
    let opcode = token & 0x7ff;
    let mut instruction = Instruction {
        opcode,
        controls: (token >> 11) & 0x1fff,
        saturate: token & (1 << 13) != 0,
        nonzero: token & (1 << 18) != 0,
        offsets: [0; 3],
        dimension: 0,
        returns: [0; 4],
        stride: 0,
        operands: Vec::new(),
        raw: Vec::new(),
    };
    if opcode == op::CUSTOMDATA {
        instruction.controls = token >> 11;
        instruction.raw = words[2..].to_vec();
        return Ok(instruction);
    }
    let mut at = 1;
    let mut extended = token & 0x8000_0000 != 0;
    while extended {
        let token = *words.get(at).ok_or("an instruction is cut off")?;
        at += 1;
        extended = token & 0x8000_0000 != 0;
        match token & 0x3f {
            1 => {
                let nibble = |shift: u32| (((token >> shift) & 0xf) as i32) << 28 >> 28;
                instruction.offsets = [nibble(9), nibble(13), nibble(17)];
            }
            2 => {
                instruction.dimension = (token >> 6) & 0x1f;
                instruction.stride = (token >> 11) & 0xfff;
            }
            3 => {
                for (c, value) in instruction.returns.iter_mut().enumerate() {
                    *value = (token >> (6 + 4 * c)) & 0xf;
                }
            }
            _ => {}
        }
    }
    let count = operand_count(opcode);
    let mut operands = 0;
    while at < words.len() && count.is_none_or(|count| operands < count) {
        let (operand, used) = decode_operand(&words[at..])?;
        instruction.operands.push(operand);
        at += used;
        operands += 1;
    }
    instruction.raw = words[at..].to_vec();
    Ok(instruction)
}

fn decode_operand(words: &[u32]) -> Result<(Operand, usize), String> {
    let cut = || "an operand is cut off".to_string();
    let token = *words.first().ok_or_else(cut)?;
    let mut at = 1;
    let components = match token & 3 {
        0 => 0,
        1 => 1,
        2 => 4,
        _ => return Err("operands with N components aren't supported".into()),
    };
    let mut operand = Operand {
        file: File::from((token >> 12) & 0xff)?,
        components,
        mask: 0xf,
        swizzle: [0, 1, 2, 3],
        indices: Vec::new(),
        negate: false,
        absolute: false,
        values: [0; 4],
    };
    if components == 4 {
        match (token >> 2) & 3 {
            0 => {
                operand.mask = ((token >> 4) & 0xf) as u8;
                // A source that's selected with a mask reads in place.
            }
            1 => {
                for (c, value) in operand.swizzle.iter_mut().enumerate() {
                    *value = ((token >> (4 + 2 * c)) & 3) as u8;
                }
            }
            _ => operand.swizzle = [((token >> 4) & 3) as u8; 4],
        }
    }
    if token & 0x8000_0000 != 0 {
        let extended = *words.get(at).ok_or_else(cut)?;
        at += 1;
        if extended & 0x3f == 1 {
            let modifier = (extended >> 6) & 0xff;
            operand.negate = modifier & 1 != 0;
            operand.absolute = modifier & 2 != 0;
        }
    }
    let dimensions = (token >> 20) & 3;
    if matches!(operand.file, File::Immediate32 | File::Immediate64) {
        let count = components.max(1) as usize;
        let step = match operand.file {
            File::Immediate64 => 2,
            _ => 1,
        };
        for (c, value) in operand.values.iter_mut().take(count).enumerate() {
            *value = *words.get(at + c * step).ok_or_else(cut)?;
        }
        if count == 1 {
            operand.values = [operand.values[0]; 4];
        }
        at += count * step;
        return Ok((operand, at));
    }
    for dimension in 0..dimensions {
        let representation = (token >> (22 + 3 * dimension)) & 7;
        let mut index = Index {
            value: 0,
            relative: None,
        };
        match representation {
            0 | 3 => {
                index.value = *words.get(at).ok_or_else(cut)?;
                at += 1;
            }
            1 | 4 => {
                index.value = *words.get(at + 1).ok_or_else(cut)?;
                at += 2;
            }
            _ => {}
        }
        if representation >= 2 {
            let (relative, used) = decode_operand(&words[at..])?;
            index.relative = Some(Box::new(relative));
            at += used;
        }
        operand.indices.push(index);
    }
    Ok((operand, at))
}

// ---- Writing Metal ----

/// How an instruction reads or writes register bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ty {
    F,
    I,
    U,
}

fn type_name(ty: Ty, n: usize) -> String {
    let base = match ty {
        Ty::F => "float",
        Ty::I => "int",
        Ty::U => "uint",
    };
    match n {
        1 => base.to_string(),
        _ => format!("{base}{n}"),
    }
}

fn signature_type(kind: u32) -> Ty {
    match kind {
        1 => Ty::U,
        2 => Ty::I,
        _ => Ty::F,
    }
}

fn swizzle(components: &[usize]) -> String {
    components
        .iter()
        .map(|&c| ['x', 'y', 'z', 'w'][c])
        .collect()
}

fn mask_components(mask: u8) -> Vec<usize> {
    (0..4).filter(|c| mask & (1 << c) != 0).collect()
}

fn literal(bits: u32, ty: Ty) -> String {
    match ty {
        Ty::U => format!("{bits}u"),
        Ty::I => match bits as i32 {
            i32::MIN => "as_type<int>(0x80000000u)".into(),
            value => value.to_string(),
        },
        Ty::F => {
            let value = f32::from_bits(bits);
            if value.is_finite() && (value == 0.0 || value.abs() >= f32::MIN_POSITIVE) {
                format!("{value:?}f")
            } else {
                format!("as_type<float>({bits:#x}u)")
            }
        }
    }
}

/// Makes a value of `n` components from one.
fn splat(value: &str, ty: Ty, n: usize) -> String {
    match n {
        1 => value.to_string(),
        _ => format!("{}({value})", type_name(ty, n)),
    }
}

/// Direct3D's true is all bits set.
fn bool_bits(condition: &str, n: usize) -> String {
    let t = type_name(Ty::U, n);
    format!("select({t}(0u), {t}(0xffffffffu), {condition})")
}

/// Whether each component of the float `x` is a NaN, from its bits.
fn nan_test(x: &str, n: usize) -> String {
    let t = type_name(Ty::U, n);
    format!("((as_type<{t}>({x}) & 0x7fffffffu) > 0x7f800000u)")
}

/// A float comparison of `a` and `b` with Direct3D's results. The GPU gets a
/// comparison of two values right, but Metal's fast math works out a value
/// compared with itself, which is how HLSL's `isnan` compiles, as if it can't
/// be a NaN. So that is done with the bits. With `exact`, for comparing with
/// infinity or NaN, which fast math may also assume nothing is, all of it is.
fn float_compare(opcode: u32, a: &str, b: &str, n: usize, exact: bool) -> String {
    let nan = nan_test(a, n);
    if a == b {
        return match opcode {
            op::EQ | op::GE => format!("!{nan}"),
            op::NE => nan,
            _ if n == 1 => "false".into(),
            _ => format!("bool{n}(false)"),
        };
    }
    let operator = match opcode {
        op::EQ => "==",
        op::NE => "!=",
        op::GE => ">=",
        _ => "<",
    };
    if !exact {
        return format!("{a} {operator} {b}");
    }
    let (u, i) = (type_name(Ty::U, n), type_name(Ty::I, n));
    let ordered = format!("!{nan} && !{}", nan_test(b, n));
    let same = format!("(({a} == {b}) || as_type<{u}>({a}) == as_type<{u}>({b}))");
    // Floats as ints in the same order. The two zeros differ here, which
    // `same` covers.
    let order = |x: &str| format!("(as_type<{i}>({x}) ^ ((as_type<{i}>({x}) >> 31) & 0x7fffffff))");
    let (a_order, b_order) = (order(a), order(b));
    match opcode {
        op::EQ => format!("{ordered} && {same}"),
        op::NE => format!("!({ordered} && {same})"),
        op::GE => format!("{ordered} && ({a_order} >= {b_order} || {same})"),
        _ => format!("{ordered} && {a_order} < {b_order} && !{same}"),
    }
}

/// A Direct3D name that's safe as part of a Metal one.
fn identifier(text: &str) -> String {
    text.chars()
        .map(|c| match c.is_ascii_alphanumeric() {
            true => c,
            false => '_',
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Typed,
    Raw,
    Structured,
}

/// A t# or u# register.
#[derive(Clone, Debug)]
struct Resource {
    /// Direct3D's resource dimension, such as 3 for Texture2D.
    dimension: u32,
    ty: Ty,
    kind: Kind,
    stride: u32,
    counter: bool,
    /// Used with comparisons, so Metal needs a depth texture.
    depth: bool,
    /// A UAV that's read, not only written.
    read: bool,
}

/// Part of a hull shader, or the whole of any other shader.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PhaseKind {
    Main,
    ControlPoint,
    Fork,
    Join,
}

#[derive(Clone, Debug)]
struct Phase {
    kind: PhaseKind,
    code: std::ops::Range<usize>,
    instances: u32,
}

/// An argument that the shader's functions pass along.
struct Param {
    /// Such as `texture2d<float> t0`.
    declaration: String,
    /// What the entry function adds, such as `[[texture(0)]]`. `None` for
    /// something the entry function makes itself.
    attribute: Option<String>,
    name: String,
}

const HELPERS: &str = r#"#include <metal_stdlib>
using namespace metal;

static inline uint d3d_ubfe(uint w, uint o, uint v) {
    w &= 31u; o &= 31u;
    if (w == 0u) return 0u;
    if (w + o < 32u) return (v << (32u - w - o)) >> (32u - w);
    return v >> o;
}
static inline uint d3d_ibfe(uint w, uint o, uint v) {
    w &= 31u; o &= 31u;
    if (w == 0u) return 0u;
    int x = as_type<int>(v);
    if (w + o < 32u) return as_type<uint>((x << (32u - w - o)) >> (32u - w));
    return as_type<uint>(x >> o);
}
static inline uint d3d_bfi(uint w, uint o, uint i, uint b) {
    w &= 31u; o &= 31u;
    uint m = ((1u << w) - 1u) << o;
    return ((i << o) & m) | (b & ~m);
}
static inline uint d3d_firstbit_hi(uint v) { return v == 0u ? 0xffffffffu : clz(v); }
static inline uint d3d_firstbit_lo(uint v) { return v == 0u ? 0xffffffffu : ctz(v); }
static inline uint d3d_firstbit_shi(uint v) {
    uint x = (v & 0x80000000u) != 0u ? ~v : v;
    return x == 0u ? 0xffffffffu : clz(x);
}
static inline uint d3d_f32tof16(float f) { return uint(as_type<ushort>(half(f))); }
static inline float d3d_f16tof32(uint u) { return float(as_type<half>(ushort(u & 0xffffu))); }
static inline uint d3d_msad(uint r, uint s, uint a) {
    for (uint i = 0u; i < 32u; i += 8u) {
        uint x = (r >> i) & 0xffu, y = (s >> i) & 0xffu;
        if (x != 0u) a += x > y ? x - y : y - x;
    }
    return a;
}
/// Direct3D's frc, which is under 1, and NaN for infinity. x - floor(x)
/// rounds to 1 for tiny negative x. Metal's precise fract gives 0 for
/// infinity.
template <typename T> static inline T d3d_frc(T x) {
    T f = x - floor(x);
    return select(f, T(0.99999994f), f >= T(1.0f));
}
/// A `precise` dot product: each multiply and add rounded, in order, as
/// `dot` fuses them.
static inline float d3d_precise_dot(float2 a, float2 b) {
#pragma STDC FP_CONTRACT OFF
    return a.x * b.x + a.y * b.y;
}
static inline float d3d_precise_dot(float3 a, float3 b) {
#pragma STDC FP_CONTRACT OFF
    return a.x * b.x + a.y * b.y + a.z * b.z;
}
static inline float d3d_precise_dot(float4 a, float4 b) {
#pragma STDC FP_CONTRACT OFF
    return a.x * b.x + a.y * b.y + a.z * b.z + a.w * b.w;
}
/// Coarse derivatives: one for the whole quad, from its top left pixel and
/// the one right of or below it.
template <typename T> static inline T d3d_coarse_x(T v) {
    return quad_broadcast(v, ushort(1)) - quad_broadcast(v, ushort(0));
}
template <typename T> static inline T d3d_coarse_y(T v) {
    return quad_broadcast(v, ushort(2)) - quad_broadcast(v, ushort(0));
}
/// A typed buffer's element `i` in a texture that starts `skip` elements
/// before the view. Elements outside the view, even ones whose sum wraps
/// into the texture's start, go past the texture's end.
static inline uint d3d_buffer_index(uint i, uint skip, uint width) {
    return i < width - min(skip, width) ? i + skip : width;
}
/// Direct3D rounds a texture array index and keeps it inside the array.
static inline uint d3d_array(float a, uint size) { return min(uint(max(rint(a), 0.0f)), size - 1u); }
constant char2 d3d_two[2] = {{4, 4}, {-4, -4}};
constant char2 d3d_four[4] = {{-2, -6}, {6, -2}, {-6, 2}, {2, 6}};
constant char2 d3d_eight[8] = {{1, -3}, {-1, 3}, {5, 1}, {-3, -5}, {-5, 5}, {-7, -1}, {3, 7}, {7, -7}};
constant char2 d3d_sixteen[16] = {{1, 1}, {-1, -3}, {-3, 2}, {4, -1}, {-5, -2}, {2, 5}, {5, 3}, {3, -5},
    {-2, 6}, {0, -7}, {-4, -6}, {-6, 4}, {-8, 0}, {7, -4}, {6, 7}, {-7, -8}};
/// Direct3D's standard sample positions, from the pixel's center.
static inline float2 d3d_sample_position(uint count, uint index) {
    char2 p = char2(0);
    if (count == 2u && index < 2u) p = d3d_two[index];
    if (count == 4u && index < 4u) p = d3d_four[index];
    if (count == 8u && index < 8u) p = d3d_eight[index];
    if (count == 16u && index < 16u) p = d3d_sixteen[index];
    return float2(p) / 16.0f;
}
struct StageParams {
    uint input_stride;
    uint index_size;
    uint first;
    int base_vertex;
    uint count;
    uint vertices;
    uint instances;
    uint patch_stride;
    uint strip;
};
/// Which vertex the stage before wrote for position `position` in the draw.
static inline uint d3d_vertex(constant StageParams& p, const device uchar* indices, uint position) {
    if (p.index_size == 2u) return uint(int(((const device ushort*)indices)[p.first + position]) + p.base_vertex);
    if (p.index_size == 4u) return uint(int(((const device uint*)indices)[p.first + position]) + p.base_vertex);
    return p.first + position;
}
"#;

struct Generator<'a> {
    stage: Stage,
    io: &'a Container<'a>,
    code: Vec<Instruction>,
    temps: u32,
    indexable: BTreeMap<u32, u32>,
    constant_buffers: BTreeMap<u32, u32>,
    samplers: BTreeSet<u32>,
    resources: BTreeMap<u32, Resource>,
    uavs: BTreeMap<u32, Resource>,
    /// g# registers: their size in uints, and their structure stride.
    shared: BTreeMap<u32, (u32, u32)>,
    icb: Vec<u32>,
    /// Pixel shader inputs' interpolation, by register.
    interpolation: BTreeMap<u32, u32>,
    /// Pixel shader inputs that `eval_*` instructions read.
    evaluated: BTreeSet<u32>,
    /// The register files that are used, such as `File::OutputDepth`.
    files: BTreeSet<u32>,
    threads: [u32; 3],
    early_depth: bool,
    gs_input: u32,
    gs_topology: u32,
    gs_max: u32,
    gs_instances: u32,
    input_points: u32,
    output_points: u32,
    domain: u32,
    partitioning: u32,
    output_primitive: u32,
    max_factor: f32,
    /// How many input, output and patch constant registers there are.
    inputs: u32,
    outputs: u32,
    patch: u32,
    phases: Vec<Phase>,
    /// Subroutines, by label.
    subroutines: BTreeMap<u32, std::ops::Range<usize>>,
    buffers: Vec<(Buffer, u32)>,
    params: Vec<Param>,
    phase: PhaseKind,
    out: String,
    indent: usize,
}

impl<'a> Generator<'a> {
    fn new(stage: Stage, io: &'a Container<'a>, code: Vec<Instruction>) -> Result<Self, String> {
        let mut generator = Generator {
            stage,
            io,
            code,
            temps: 0,
            indexable: BTreeMap::new(),
            constant_buffers: BTreeMap::new(),
            samplers: BTreeSet::new(),
            resources: BTreeMap::new(),
            uavs: BTreeMap::new(),
            shared: BTreeMap::new(),
            icb: Vec::new(),
            interpolation: BTreeMap::new(),
            evaluated: BTreeSet::new(),
            files: BTreeSet::new(),
            threads: [1, 1, 1],
            early_depth: false,
            gs_input: 0,
            gs_topology: 0,
            gs_max: 0,
            gs_instances: 1,
            input_points: 0,
            output_points: 0,
            domain: 0,
            partitioning: 0,
            output_primitive: 0,
            max_factor: 64.0,
            inputs: 0,
            outputs: 0,
            patch: 0,
            phases: Vec::new(),
            subroutines: BTreeMap::new(),
            buffers: Vec::new(),
            params: Vec::new(),
            phase: PhaseKind::Main,
            out: String::new(),
            indent: 0,
        };
        generator.split()?;
        generator.declare()?;
        generator.count_registers();
        Ok(generator)
    }

    /// Splits the code into hull shader phases and subroutines.
    fn split(&mut self) -> Result<(), String> {
        let mut end = self.code.len();
        // Subroutines come after the main code, each starting at a label.
        for at in (0..self.code.len()).rev() {
            if self.code[at].opcode == op::LABEL {
                let label = self.code[at]
                    .operands
                    .first()
                    .ok_or("a label has no number")?;
                self.subroutines.insert(label.index(0), at + 1..end);
                end = at;
            }
        }
        let mut phase = Phase {
            kind: PhaseKind::Main,
            code: 0..end,
            instances: 1,
        };
        for at in 0..end {
            let kind = match self.code[at].opcode {
                op::HS_CONTROL_POINT_PHASE => PhaseKind::ControlPoint,
                op::HS_FORK_PHASE => PhaseKind::Fork,
                op::HS_JOIN_PHASE => PhaseKind::Join,
                op::DCL_HS_FORK_PHASE_INSTANCE_COUNT | op::DCL_HS_JOIN_PHASE_INSTANCE_COUNT => {
                    phase.instances = *self.code[at].raw.first().unwrap_or(&1);
                    continue;
                }
                _ => continue,
            };
            phase.code.end = at;
            if phase.kind != PhaseKind::Main {
                self.phases.push(phase.clone());
            }
            phase = Phase {
                kind,
                code: at + 1..end,
                instances: 1,
            };
        }
        self.phases.push(phase);
        if self.stage == Stage::Hull {
            self.phases.retain(|phase| phase.kind != PhaseKind::Main);
        }
        Ok(())
    }

    fn declare(&mut self) -> Result<(), String> {
        for at in 0..self.code.len() {
            let ins = self.code[at].clone();
            let first = ins.operands.first();
            let slot = first.map_or(0, |o| o.index(0));
            let raw = |n: usize| ins.raw.get(n).copied().unwrap_or(0);
            match ins.opcode {
                op::DCL_TEMPS => self.temps = self.temps.max(raw(0)),
                op::DCL_INDEXABLE_TEMP => {
                    let size = self.indexable.entry(raw(0)).or_insert(0);
                    *size = (*size).max(raw(1));
                }
                op::DCL_CONSTANT_BUFFER => {
                    let size = first.map_or(0, |o| o.index(1));
                    self.constant_buffers.insert(slot, size.clamp(1, 4096));
                }
                op::DCL_SAMPLER => {
                    self.samplers.insert(slot);
                }
                op::DCL_RESOURCE => {
                    let ty = match raw(0) & 0xf {
                        3 => Ty::I,
                        4 => Ty::U,
                        _ => Ty::F,
                    };
                    self.resources
                        .insert(slot, resource(ins.controls & 0x1f, ty, Kind::Typed, 0));
                }
                op::DCL_RESOURCE_RAW => {
                    self.resources
                        .insert(slot, resource(11, Ty::U, Kind::Raw, 0));
                }
                op::DCL_RESOURCE_STRUCTURED => {
                    self.resources
                        .insert(slot, resource(12, Ty::U, Kind::Structured, raw(0)));
                }
                op::DCL_UAV_TYPED => {
                    let ty = match raw(0) & 0xf {
                        3 => Ty::I,
                        4 => Ty::U,
                        _ => Ty::F,
                    };
                    self.uavs
                        .insert(slot, resource(ins.controls & 0x1f, ty, Kind::Typed, 0));
                }
                op::DCL_UAV_RAW => {
                    self.uavs.insert(slot, resource(11, Ty::U, Kind::Raw, 0));
                }
                op::DCL_UAV_STRUCTURED => {
                    let mut uav = resource(12, Ty::U, Kind::Structured, raw(0));
                    uav.counter = ins.controls & (1 << 12) != 0;
                    self.uavs.insert(slot, uav);
                }
                op::DCL_TGSM_RAW => {
                    self.shared.insert(slot, (raw(0).div_ceil(4).max(1), 0));
                }
                op::DCL_TGSM_STRUCTURED => {
                    self.shared
                        .insert(slot, ((raw(0) * raw(1)).div_ceil(4).max(1), raw(0)));
                }
                op::CUSTOMDATA if ins.controls == 3 => self.icb = ins.raw.clone(),
                op::DCL_INPUT_PS | op::DCL_INPUT_PS_SIV | op::DCL_INPUT_PS_SGV => {
                    self.interpolation.insert(slot, ins.controls & 0xf);
                }
                op::DCL_THREAD_GROUP => self.threads = [raw(0), raw(1), raw(2)],
                op::DCL_GLOBAL_FLAGS => self.early_depth = ins.controls & 4 != 0,
                op::DCL_GS_INPUT_PRIMITIVE => self.gs_input = ins.controls & 0x3f,
                op::DCL_GS_OUTPUT_TOPOLOGY => self.gs_topology = ins.controls & 0x3f,
                op::DCL_MAX_OUTPUT_VERTEX_COUNT => self.gs_max = raw(0),
                op::DCL_GS_INSTANCE_COUNT => self.gs_instances = raw(0).max(1),
                op::DCL_INPUT_CONTROL_POINT_COUNT => self.input_points = ins.controls & 0x3f,
                op::DCL_OUTPUT_CONTROL_POINT_COUNT => self.output_points = ins.controls & 0x3f,
                op::DCL_TESS_DOMAIN => self.domain = ins.controls & 3,
                op::DCL_TESS_PARTITIONING => self.partitioning = ins.controls & 7,
                op::DCL_TESS_OUTPUT_PRIMITIVE => self.output_primitive = ins.controls & 7,
                op::DCL_HS_MAX_TESSFACTOR => self.max_factor = f32::from_bits(raw(0)),
                op::DCL_FUNCTION_BODY | op::DCL_FUNCTION_TABLE | op::DCL_INTERFACE => {
                    return Err("shaders with class interfaces aren't supported".into());
                }
                op::INTERFACE_CALL => return Err("interface calls aren't supported".into()),
                191..=202 | 210..=212 | 214..=217 => {
                    return Err("Metal has no double-precision math".into());
                }
                _ => {}
            }
        }
        // What the code does with each resource.
        for ins in &self.code {
            let register = |at: usize| ins.operands.get(at).map_or(0, |o| o.index(0));
            match ins.opcode {
                op::SAMPLE_C | op::SAMPLE_C_LZ | op::GATHER4_C => {
                    if let Some(texture) = self.resources.get_mut(&register(2)) {
                        texture.depth = true;
                    }
                }
                op::GATHER4_PO_C => {
                    if let Some(texture) = self.resources.get_mut(&register(3)) {
                        texture.depth = true;
                    }
                }
                op::LD_UAV_TYPED => {
                    if let Some(uav) = self.uavs.get_mut(&register(2)) {
                        uav.read = true;
                    }
                }
                op::ATOMIC_AND..=op::ATOMIC_UMIN => {
                    if let Some(uav) = self.uavs.get_mut(&register(0)) {
                        uav.read = true;
                    }
                }
                op::IMM_ATOMIC_IADD..=op::IMM_ATOMIC_UMIN => {
                    if let Some(uav) = self.uavs.get_mut(&register(1)) {
                        uav.read = true;
                    }
                }
                op::EVAL_SNAPPED | op::EVAL_SAMPLE_INDEX | op::EVAL_CENTROID => {
                    self.evaluated.insert(register(1));
                }
                _ => {}
            }
        }
        if self.stage == Stage::Hull && self.output_points == 0 {
            self.output_points = self.input_points;
        }
        Ok(())
    }

    /// Finds how many input, output and patch constant registers there are.
    fn count_registers(&mut self) {
        let mut inputs = 0;
        let mut outputs = 0;
        let mut patch = 0;
        let mut files = BTreeSet::new();
        for element in &self.io.inputs {
            if element.register != u32::MAX {
                inputs = inputs.max(element.register + 1);
            }
        }
        for element in &self.io.outputs {
            if element.register != u32::MAX {
                outputs = outputs.max(element.register + 1);
            }
        }
        for element in &self.io.patch {
            if element.register != u32::MAX {
                patch = patch.max(element.register + 1);
            }
        }
        let phase_of = |at: usize| {
            self.phases
                .iter()
                .find(|phase| phase.code.contains(&at))
                .map_or(PhaseKind::Main, |phase| phase.kind)
        };
        fn visit(operand: &Operand, found: &mut dyn FnMut(&Operand)) {
            found(operand);
            for index in &operand.indices {
                if let Some(relative) = &index.relative {
                    visit(relative, found);
                }
            }
        }
        for (at, ins) in self.code.iter().enumerate() {
            let patch_phase = matches!(phase_of(at), PhaseKind::Fork | PhaseKind::Join);
            let extra = match ins.opcode {
                op::DCL_INDEX_RANGE => ins.raw.first().copied().unwrap_or(1).max(1),
                _ => 1,
            };
            for operand in &ins.operands {
                visit(operand, &mut |o| {
                    files.insert(o.file as u32);
                    let last = |k: usize| o.indices.get(k).map_or(0, |i| i.value) + extra;
                    match o.file {
                        File::Input if o.indices.len() == 2 => inputs = inputs.max(last(1)),
                        File::Input => inputs = inputs.max(last(0)),
                        File::InputControlPoint => inputs = inputs.max(last(1)),
                        File::OutputControlPoint => outputs = outputs.max(last(1)),
                        File::InputPatchConstant => patch = patch.max(last(0)),
                        File::Output if patch_phase => patch = patch.max(last(0)),
                        File::Output => outputs = outputs.max(last(0)),
                        _ => {}
                    }
                });
            }
        }
        self.inputs = inputs.clamp(1, 64);
        self.outputs = outputs.clamp(1, 64);
        self.patch = patch.clamp(1, 64);
        self.files = files;
    }

    fn uses(&self, file: File) -> bool {
        self.files.contains(&(file as u32))
    }

    fn line(&mut self, text: impl AsRef<str>) {
        for _ in 0..self.indent {
            self.out.push_str("    ");
        }
        self.out.push_str(text.as_ref());
        self.out.push('\n');
    }

    /// Picks the next free Metal buffer slot, counting down from 30.
    fn allocate(&mut self, buffer: Buffer) -> Result<u32, String> {
        let slot = 30 - self.buffers.len() as u32;
        let lowest = self
            .constant_buffers
            .keys()
            .last()
            .map_or(0, |last| last + 1);
        if self.buffers.len() >= 30 || slot < lowest.max(CONSTANT_BUFFERS + 14) {
            return Err("the shader uses more buffers than Metal has slots for".into());
        }
        self.buffers.push((buffer, slot));
        Ok(slot)
    }

    fn slot(&self, buffer: Buffer) -> u32 {
        self.buffers
            .iter()
            .find(|(b, _)| *b == buffer)
            .map_or(0, |(_, slot)| *slot)
    }

    fn texture_type(&self, texture: &Resource, uav: bool) -> Result<String, String> {
        let base = match (texture.dimension, texture.depth) {
            (1, _) => "texture_buffer",
            (2, false) => "texture1d",
            (3, false) => "texture2d",
            (4, false) => "texture2d_ms",
            (5, false) => "texture3d",
            (6, false) => "texturecube",
            (7, false) => "texture1d_array",
            (8, false) => "texture2d_array",
            (9, false) => "texture2d_ms_array",
            (10, false) => "texturecube_array",
            (3, true) => "depth2d",
            (4, true) => "depth2d_ms",
            (6, true) => "depthcube",
            (8, true) => "depth2d_array",
            (9, true) => "depth2d_ms_array",
            (10, true) => "depthcube_array",
            (dimension, _) => return Err(format!("texture dimension {dimension} isn't supported")),
        };
        let ty = type_name(if texture.depth { Ty::F } else { texture.ty }, 1);
        Ok(match uav {
            true if texture.read => format!("{base}<{ty}, access::read_write>"),
            true => format!("{base}<{ty}, access::write>"),
            false => format!("{base}<{ty}>"),
        })
    }

    /// Chooses buffer slots and lists every argument the code needs.
    fn make_params(&mut self) -> Result<(), String> {
        let stage_buffers: &[Buffer] = match self.stage {
            Stage::Vertex => &[Buffer::Params, Buffer::StageOut],
            Stage::Hull => &[
                Buffer::Params,
                Buffer::Indices,
                Buffer::StageIn,
                Buffer::StageOut,
                Buffer::Patches,
                Buffer::TessFactors,
            ],
            Stage::Domain => &[Buffer::Params, Buffer::StageIn, Buffer::Patches],
            Stage::Geometry => &[
                Buffer::Params,
                Buffer::Indices,
                Buffer::StageIn,
                Buffer::StageOut,
                Buffer::Counts,
            ],
            _ => &[],
        };
        for &buffer in stage_buffers {
            self.allocate(buffer)?;
        }
        let needs_sizes = |r: &Resource| r.kind != Kind::Typed || r.dimension == 1;
        if self.resources.values().any(needs_sizes) || self.uavs.values().any(needs_sizes) {
            self.allocate(Buffer::Sizes)?;
        }
        let mut params = Vec::new();
        for &slot in self.constant_buffers.keys() {
            params.push(Param {
                declaration: format!("constant uint4* cb{slot}"),
                attribute: Some(format!("[[buffer({})]]", CONSTANT_BUFFERS + slot)),
                name: format!("cb{slot}"),
            });
        }
        for (slot, texture) in self.resources.clone() {
            let (declaration, attribute) = match texture.kind {
                Kind::Typed => (
                    format!("{} t{slot}", self.texture_type(&texture, false)?),
                    format!("[[texture({slot})]]"),
                ),
                _ => {
                    let buffer = self.allocate(Buffer::Resource(slot))?;
                    (
                        format!("const device uint* t{slot}"),
                        format!("[[buffer({buffer})]]"),
                    )
                }
            };
            params.push(Param {
                declaration,
                attribute: Some(attribute),
                name: format!("t{slot}"),
            });
        }
        for &slot in &self.samplers {
            params.push(Param {
                declaration: format!("sampler smp{slot}"),
                attribute: Some(format!("[[sampler({slot})]]")),
                name: format!("smp{slot}"),
            });
        }
        for (slot, uav) in self.uavs.clone() {
            let (declaration, attribute) = match uav.kind {
                Kind::Typed => (
                    format!("{} u{slot}", self.texture_type(&uav, true)?),
                    format!("[[texture({})]]", UAVS + slot),
                ),
                _ => {
                    let buffer = self.allocate(Buffer::Uav(slot))?;
                    (
                        format!("device uint* u{slot}"),
                        format!("[[buffer({buffer})]]"),
                    )
                }
            };
            params.push(Param {
                declaration,
                attribute: Some(attribute),
                name: format!("u{slot}"),
            });
            if uav.counter {
                let buffer = self.allocate(Buffer::Counter(slot))?;
                params.push(Param {
                    declaration: format!("device atomic_uint* c{slot}"),
                    attribute: Some(format!("[[buffer({buffer})]]")),
                    name: format!("c{slot}"),
                });
            }
        }
        if self.buffers.iter().any(|(b, _)| *b == Buffer::Sizes) {
            params.push(Param {
                declaration: "constant uint* sizes".into(),
                attribute: Some(format!("[[buffer({})]]", self.slot(Buffer::Sizes))),
                name: "sizes".into(),
            });
        }
        for &slot in self.shared.keys() {
            params.push(Param {
                declaration: format!("threadgroup uint* g{slot}"),
                attribute: None,
                name: format!("g{slot}"),
            });
        }
        if self.stage == Stage::Geometry {
            params.push(Param {
                declaration: "device uint4* stage_out".into(),
                attribute: Some(format!("[[buffer({})]]", self.slot(Buffer::StageOut))),
                name: "stage_out".into(),
            });
        }
        if !self.evaluated.is_empty() {
            params.push(Param {
                declaration: "thread PixelIn& in".into(),
                attribute: None,
                name: "in".into(),
            });
        }
        self.params = params;
        Ok(())
    }

    /// The arguments for the shader's own functions.
    fn declarations(&self) -> String {
        let mut text = String::from("thread Regs& R");
        for param in &self.params {
            text += ", ";
            text += &param.declaration;
        }
        text
    }

    fn arguments(&self) -> String {
        let mut text = String::from("R");
        for param in &self.params {
            text += ", ";
            text += &param.name;
        }
        text
    }

    /// The entry function's resource arguments.
    fn entry_declarations(&self) -> String {
        let mut text = String::new();
        for param in &self.params {
            if let Some(attribute) = &param.attribute {
                text += &format!(", {} {attribute}", param.declaration);
            }
        }
        text
    }

    fn input_vertices(&self) -> u32 {
        match self.stage {
            Stage::Geometry => match self.gs_input {
                1 => 1,
                2 => 2,
                3 => 3,
                6 => 4,
                7 => 6,
                n @ 8..=39 => n - 7,
                _ => 1,
            },
            Stage::Hull | Stage::Domain => self.input_points.max(1),
            _ => 1,
        }
    }

    /// What the geometry shader draws: 1 points, 2 lines, 3 triangles.
    fn gs_primitive(&self) -> u32 {
        match self.gs_topology {
            1 => 1,
            3 => 2,
            _ => 3,
        }
    }

    /// The most list vertices one geometry shader thread writes.
    fn gs_vertices(&self) -> u32 {
        let m = self.gs_max;
        match self.gs_primitive() {
            1 => m,
            2 => m.saturating_sub(1) * 2,
            _ => m.saturating_sub(2) * 3,
        }
        .max(1)
    }

    fn translate(mut self) -> Result<Translated, String> {
        self.make_params()?;
        self.out.push_str(HELPERS);
        if !self.icb.is_empty() {
            let values: Vec<String> = self
                .icb
                .chunks(4)
                .map(|c| {
                    let v = |k: usize| c.get(k).copied().unwrap_or(0);
                    format!("uint4({}u, {}u, {}u, {}u)", v(0), v(1), v(2), v(3))
                })
                .collect();
            self.out += &format!(
                "constant uint4 icb[{}] = {{\n    {}\n}};\n",
                values.len(),
                values.join(",\n    ")
            );
        }
        if !self.evaluated.is_empty() {
            let text = self.pixel_input_struct();
            self.out += &text;
        }
        self.regs_struct();
        if self.stage == Stage::Geometry {
            self.emit_function();
        }
        let declarations = self.declarations();
        for &label in self.subroutines.keys() {
            self.out += &format!("static void sub{label}({declarations});\n");
        }
        for (label, range) in self.subroutines.clone() {
            self.out += &format!("static void sub{label}({declarations}) {{\n");
            self.indent = 1;
            self.phase = PhaseKind::Main;
            self.body(range)?;
            self.out += "}\n";
        }
        for (number, phase) in self.phases.clone().into_iter().enumerate() {
            self.out += &format!("static void phase{number}({declarations}) {{\n");
            self.indent = 1;
            self.phase = phase.kind;
            self.body(phase.code)?;
            self.out += "}\n";
        }
        self.indent = 0;
        let entry = "d3d_main".to_string();
        let mut translated = Translated {
            stage: self.stage,
            msl: String::new(),
            entry: entry.clone(),
            inputs: self
                .io
                .inputs
                .iter()
                .filter(|e| e.system == 0)
                .map(signature)
                .collect(),
            outputs: self
                .io
                .outputs
                .iter()
                .filter(|e| e.system == 0 && e.register != u32::MAX)
                .map(signature)
                .collect(),
            threads: [64, 1, 1],
            buffers: Vec::new(),
            constant_buffers: self
                .constant_buffers
                .iter()
                .map(|(&slot, &size)| (slot, size * 16))
                .collect(),
            buffer_entry: None,
            draw_entry: None,
            output_registers: self.outputs,
            tessellation: None,
            geometry: None,
            early_depth: self.early_depth,
        };
        match self.stage {
            Stage::Compute => {
                translated.threads = self.threads;
                self.compute_entry(&entry);
            }
            Stage::Vertex => {
                self.vertex_entry(&entry, false);
                let buffer_entry = format!("{entry}_to_buffer");
                self.vertex_entry(&buffer_entry, true);
                translated.buffer_entry = Some(buffer_entry);
            }
            Stage::Pixel => self.pixel_entry(&entry)?,
            Stage::Hull => {
                self.hull_entry(&entry)?;
                translated.tessellation = Some(self.tessellation());
            }
            Stage::Domain => {
                self.domain_entry(&entry)?;
                translated.tessellation = Some(self.tessellation());
            }
            Stage::Geometry => {
                self.geometry_entry(&entry);
                let draw_entry = format!("{entry}_draw");
                self.draw_entry(&draw_entry);
                translated.draw_entry = Some(draw_entry);
                translated.geometry = Some(Geometry {
                    input_vertices: self.input_vertices(),
                    output_primitive: self.gs_primitive(),
                    vertices: self.gs_vertices(),
                    instances: self.gs_instances,
                });
            }
        }
        translated.buffers = self.buffers.clone();
        translated.msl = self.out;
        Ok(translated)
    }

    fn tessellation(&self) -> Tessellation {
        Tessellation {
            domain: self.domain,
            partitioning: self.partitioning,
            output_primitive: self.output_primitive,
            input_points: self.input_points,
            output_points: self.output_points,
            max_factor: self.max_factor,
            patch_registers: self.patch,
        }
    }

    fn regs_struct(&mut self) {
        let mut fields = vec![format!("uint4 r[{}];", self.temps.max(1))];
        // Two more than declared: reads past the end get the first, which
        // stays 0, and writes past the end go to the second, as in Direct3D.
        for (&number, &size) in &self.indexable {
            fields.push(format!("uint4 x{number}[{}];", size.max(1) + 2));
        }
        let (inputs, outputs, patch) = (self.inputs, self.outputs, self.patch);
        match self.stage {
            Stage::Geometry => {
                fields.push(format!("uint4 v[{}][{inputs}];", self.input_vertices()));
                fields.push(format!("uint4 o[{outputs}];"));
                fields.push(format!("uint4 ring[2][{outputs}];"));
                fields.push("uint strip, count, base;".into());
            }
            Stage::Hull => {
                fields.push(format!("uint4 icp[{}][{inputs}];", self.input_vertices()));
                fields.push(format!(
                    "uint4 ocp[{}][{outputs}];",
                    self.output_points.max(1)
                ));
                fields.push(format!("uint4 pc[{patch}];"));
            }
            Stage::Domain => {
                fields.push(format!("uint4 icp[{}][{inputs}];", self.input_vertices()));
                fields.push(format!("uint4 pc[{patch}];"));
                fields.push(format!("uint4 o[{outputs}];"));
            }
            _ => {
                fields.push(format!("uint4 v[{inputs}];"));
                fields.push(format!("uint4 o[{outputs}];"));
            }
        }
        fields.push("uint depth, mask, stencil, prim, gsi, cpid, fork, join, cov, lidx;".into());
        fields.push("uint3 tid, gid, ltid;".into());
        fields.push("float3 domain;".into());
        self.out += "struct Regs {\n";
        for field in fields {
            self.out += &format!("    {field}\n");
        }
        self.out += "};\n";
    }

    /// The geometry shader's `emit`, which adds the current output vertex to
    /// the strip and writes any finished points, lines or triangles.
    fn emit_function(&mut self) {
        let outputs = self.outputs;
        let most = self.gs_vertices();
        let write = |vertex: &str, from: &str| {
            format!(
                "        for (uint r = 0u; r < {outputs}u; r++) out[(R.base + R.count + {vertex}u) * {outputs}u + r] = {from}[r];\n"
            )
        };
        let mut text = String::from(
            "static void d3d_emit(thread Regs& R, device uint4* out) {\n    uint k = R.strip;\n",
        );
        match self.gs_primitive() {
            1 => {
                text += &format!("    if (R.count + 1u <= {most}u) {{\n");
                text += &write("0", "R.o");
                text += "        R.count += 1u;\n    }\n";
            }
            2 => {
                text += &format!("    if (k >= 1u && R.count + 2u <= {most}u) {{\n");
                text += &write("0", "R.ring[(k - 1u) & 1u]");
                text += &write("1", "R.o");
                text += "        R.count += 2u;\n    }\n";
            }
            _ => {
                text += &format!("    if (k >= 2u && R.count + 3u <= {most}u) {{\n");
                // Every other triangle of a strip is reversed, to keep them
                // all facing the same way.
                text += "        uint a = (k - 2u) & 1u, b = (k - 1u) & 1u;\n";
                text += "        if ((k & 1u) != 0u) { uint t = a; a = b; b = t; }\n";
                text += &write("0", "R.ring[a]");
                text += &write("1", "R.ring[b]");
                text += &write("2", "R.o");
                text += "        R.count += 3u;\n    }\n";
            }
        }
        text +=
            &format!("    for (uint r = 0u; r < {outputs}u; r++) R.ring[k & 1u][r] = R.o[r];\n");
        text += "    R.strip = k + 1u;\n}\n";
        self.out += &text;
    }

    fn body(&mut self, range: std::ops::Range<usize>) -> Result<(), String> {
        for at in range {
            let ins = self.code[at].clone();
            // A `precise` result mustn't be fused into a multiply-add, so its
            // own block turns that off.
            let precise = ins.precise()
                && matches!(
                    ins.opcode,
                    op::ADD | op::MUL | op::MAD | op::DP2 | op::DP3 | op::DP4
                );
            if precise {
                self.line("{");
                self.line("#pragma STDC FP_CONTRACT OFF");
            }
            self.instruction(&ins)
                .map_err(|error| format!("{error} (instruction {at}, opcode {})", ins.opcode))?;
            if precise {
                self.line("}");
            }
        }
        if self.indent != 1 {
            return Err("the shader's ifs and loops don't match".into());
        }
        Ok(())
    }
}

fn resource(dimension: u32, ty: Ty, kind: Kind, stride: u32) -> Resource {
    Resource {
        dimension,
        ty,
        kind,
        stride,
        counter: false,
        depth: false,
        read: false,
    }
}

fn signature(element: &Element) -> Signature {
    Signature {
        semantic: element.semantic.clone(),
        index: element.index,
        register: element.register,
        mask: element.mask,
    }
}

// ---- Entry functions ----
// Each copies the stage's inputs into `Regs`, runs the code, and copies the
// outputs to where Metal or the next stage wants them.

/// Whether a pixel shader output is SV_Target, which signatures give no
/// system value number.
fn is_target(element: &Element) -> bool {
    element.semantic.eq_ignore_ascii_case("SV_Target") && element.register != u32::MAX
}

/// A user-defined value's name between stages, such as TEXCOORD3.
fn user_name(element: &Element) -> String {
    format!(
        "{}{}",
        identifier(&element.semantic.to_ascii_uppercase()),
        element.index
    )
}

/// Copies `components` of a register into the first components of a
/// 4-component `uint4`.
fn packed(register: &str, components: &[usize]) -> String {
    match components.len() {
        4 => register.to_string(),
        n => {
            let zeros = ", 0u".repeat(4 - n);
            format!("uint4({register}.{}{zeros})", swizzle(components))
        }
    }
}

fn cast(ty: Ty, n: usize, value: &str) -> String {
    match ty {
        Ty::U => value.to_string(),
        _ => format!("as_type<{}>({value})", type_name(ty, n)),
    }
}

fn first_component(mask: u8) -> char {
    ['x', 'y', 'z', 'w'][mask_components(mask).first().copied().unwrap_or(0)]
}

impl Generator<'_> {
    fn call_main(&mut self) {
        let arguments = self.arguments();
        self.line(format!("phase0({arguments});"));
    }

    fn compute_entry(&mut self, entry: &str) {
        let declarations = self.entry_declarations();
        self.out += &format!(
            "kernel void {entry}(uint3 tid [[thread_position_in_grid]], uint3 gid [[threadgroup_position_in_grid]], uint3 ltid [[thread_position_in_threadgroup]], uint lidx [[thread_index_in_threadgroup]]{declarations}) {{\n"
        );
        self.indent = 1;
        for (slot, (size, _)) in self.shared.clone() {
            self.line(format!("threadgroup uint g{slot}[{size}];"));
        }
        self.line("Regs R = {};");
        self.line("R.tid = tid; R.gid = gid; R.ltid = ltid; R.lidx = lidx;");
        self.call_main();
        self.indent = 0;
        self.out += "}\n";
    }

    /// The outputs of a stage that feeds the rasterizer.
    fn output_elements(&self) -> Vec<Element> {
        self.io
            .outputs
            .iter()
            .filter(|e| e.stream == 0 && e.register != u32::MAX)
            .cloned()
            .collect()
    }

    fn vertex_out_struct(&mut self) {
        // Invariant, so that shaders computing a position the same way agree
        // exactly, as depth pre-passes tested with EQUAL need.
        let mut fields = vec!["float4 position [[position, invariant]];".to_string()];
        let mut clips = 0;
        for element in self.output_elements() {
            match element.system {
                1 | 3 | 7 => {}
                2 => clips += mask_components(element.mask).len(),
                4 => fields.push("uint layer [[render_target_array_index]];".into()),
                5 => fields.push("uint viewport [[viewport_array_index]];".into()),
                _ => {
                    let name = user_name(&element);
                    let ty = type_name(signature_type(element.kind), 4);
                    fields.push(format!("{ty} f_{name} [[user({name})]];"));
                }
            }
        }
        if clips > 0 {
            fields.push(format!("float clip [[clip_distance]] [{clips}];"));
        }
        self.out += "struct VertexOut {\n";
        for field in fields {
            self.out += &format!("    {field}\n");
        }
        self.out += "};\n";
    }

    /// Fills `out`, a `VertexOut`, from output registers `regs`.
    fn fill_vertex_out(&mut self, regs: &str) {
        self.line("VertexOut out = {};");
        let mut clips: Vec<Element> = self
            .output_elements()
            .into_iter()
            .filter(|e| e.system == 2)
            .collect();
        clips.sort_by_key(|e| e.index);
        let mut clip = 0;
        for element in clips {
            for c in mask_components(element.mask) {
                let component = ['x', 'y', 'z', 'w'][c];
                self.line(format!(
                    "out.clip[{clip}] = as_type<float>({regs}[{}].{component});",
                    element.register
                ));
                clip += 1;
            }
        }
        for element in self.output_elements() {
            let register = format!("{regs}[{}]", element.register);
            let first = first_component(element.mask);
            match element.system {
                1 => self.line(format!("out.position = as_type<float4>({register});")),
                2 | 3 | 7 => {}
                4 => self.line(format!("out.layer = {register}.{first};")),
                5 => self.line(format!("out.viewport = {register}.{first};")),
                _ => {
                    let value = packed(&register, &mask_components(element.mask));
                    let value = cast(signature_type(element.kind), 4, &value);
                    self.line(format!("out.f_{} = {value};", user_name(&element)));
                }
            }
        }
    }

    fn vertex_entry(&mut self, entry: &str, to_buffer: bool) {
        let mut attributes: BTreeMap<u32, Ty> = BTreeMap::new();
        for element in self.io.inputs.iter().filter(|e| e.system == 0) {
            attributes
                .entry(element.register)
                .or_insert(signature_type(element.kind));
        }
        if !to_buffer {
            if !attributes.is_empty() {
                self.out += "struct VertexIn {\n";
                for (register, ty) in &attributes {
                    self.out += &format!(
                        "    {} a{register} [[attribute({register})]];\n",
                        type_name(*ty, 4)
                    );
                }
                self.out += "};\n";
            }
            self.vertex_out_struct();
        }
        let mut arguments = String::new();
        if !attributes.is_empty() {
            arguments += "VertexIn in [[stage_in]], ";
        }
        arguments += "uint vid [[vertex_id]], uint base_vertex [[base_vertex]], uint iid [[instance_id]], uint base_instance [[base_instance]]";
        arguments += &self.entry_declarations();
        if to_buffer {
            arguments += &format!(
                ", constant StageParams& params [[buffer({})]], device uint4* stage_out [[buffer({})]]",
                self.slot(Buffer::Params),
                self.slot(Buffer::StageOut)
            );
        }
        let result = if to_buffer { "void" } else { "VertexOut" };
        self.out += &format!("vertex {result} {entry}({arguments}) {{\n");
        self.indent = 1;
        self.line("Regs R = {};");
        for (register, ty) in &attributes {
            self.line(format!(
                "R.v[{register}] = {};",
                cast_to_bits(*ty, 4, &format!("in.a{register}"))
            ));
        }
        for element in self.io.inputs.clone() {
            let first = first_component(element.mask);
            match element.system {
                6 => self.line(format!(
                    "R.v[{}].{first} = vid - base_vertex;",
                    element.register
                )),
                8 => self.line(format!(
                    "R.v[{}].{first} = iid - base_instance;",
                    element.register
                )),
                _ => {}
            }
        }
        self.call_main();
        if to_buffer {
            let outputs = self.outputs;
            self.line("uint slot = (iid - base_instance) * params.vertices + vid;");
            self.line(format!(
                "for (uint r = 0u; r < {outputs}u; r++) stage_out[slot * {outputs}u + r] = R.o[r];"
            ));
        } else {
            self.fill_vertex_out("R.o");
            self.line("return out;");
        }
        self.indent = 0;
        self.out += "}\n";
    }

    /// The interpolation qualifier for a pixel shader input register.
    fn interpolation_of(&self, register: u32, ty: Ty) -> u32 {
        match (self.interpolation.get(&register), ty) {
            (_, Ty::I | Ty::U) => 1,
            (Some(&mode), _) if mode != 0 => mode,
            _ => 2,
        }
    }

    fn pixel_input_struct(&self) -> String {
        let mut text = String::from("struct PixelIn {\n");
        for element in self.io.inputs.iter().filter(|e| e.system == 0) {
            let ty = signature_type(element.kind);
            let name = user_name(element);
            let mode = self.interpolation_of(element.register, ty);
            if self.evaluated.contains(&element.register) && ty == Ty::F {
                let kind = match mode {
                    4 | 5 | 7 => "no_perspective",
                    _ => "perspective",
                };
                text += &format!(
                    "    interpolant<float4, interpolation::{kind}> f_{name} [[user({name})]];\n"
                );
                continue;
            }
            let qualifier = match mode {
                1 => "flat",
                3 => "centroid_perspective",
                4 => "center_no_perspective",
                5 => "centroid_no_perspective",
                6 => "sample_perspective",
                7 => "sample_no_perspective",
                _ => "center_perspective",
            };
            let ty = type_name(ty, 4);
            text += &format!("    {ty} f_{name} [[user({name})]] [[{qualifier}]];\n");
        }
        text + "};\n"
    }

    fn pixel_entry(&mut self, entry: &str) -> Result<(), String> {
        if self.evaluated.is_empty() {
            let text = self.pixel_input_struct();
            self.out += &text;
        }
        let inputs = self.io.inputs.clone();
        let has = |system: u32| inputs.iter().any(|e| e.system == system);
        let user = inputs.iter().any(|e| e.system == 0);
        let sampled = inputs
            .iter()
            .any(|e| e.system == 0 && matches!(self.interpolation.get(&e.register), Some(6 | 7)));
        let mut arguments = Vec::new();
        if user {
            arguments.push("PixelIn in [[stage_in]]".to_string());
        }
        for (system, argument) in [
            (1, "float4 position [[position]]"),
            (9, "bool front [[front_facing]]"),
            (7, "uint prim [[primitive_id]]"),
            (4, "uint layer [[render_target_array_index]]"),
            (5, "uint viewport [[viewport_array_index]]"),
        ] {
            if has(system) {
                arguments.push(argument.into());
            }
        }
        if has(10) || (sampled && !self.evaluated.is_empty()) {
            arguments.push("uint sample [[sample_id]]".into());
        }
        if self.uses(File::CoverageMask) {
            arguments.push("uint cov [[sample_mask]]".into());
        }
        // The outputs.
        let mut fields = Vec::new();
        let mut fills = Vec::new();
        for element in self.io.outputs.iter().filter(|e| is_target(e)) {
            let ty = signature_type(element.kind);
            let register = element.register;
            fields.push(format!(
                "{} c{register} [[color({register})]];",
                type_name(ty, 4)
            ));
            fills.push(format!(
                "out.c{register} = {};",
                cast(ty, 4, &format!("R.o[{register}]"))
            ));
        }
        for (file, field) in [
            (File::OutputDepth, "float depth [[depth(any)]];"),
            (
                File::OutputDepthGreaterEqual,
                "float depth [[depth(greater)]];",
            ),
            (File::OutputDepthLessEqual, "float depth [[depth(less)]];"),
        ] {
            if self.uses(file) {
                fields.push(field.into());
                fills.push("out.depth = as_type<float>(R.depth);".into());
                break;
            }
        }
        if self.uses(File::OutputCoverageMask) {
            fields.push("uint mask [[sample_mask]];".into());
            fills.push("out.mask = R.mask;".into());
        }
        if self.uses(File::OutputStencilRef) {
            fields.push("uint stencil [[stencil]];".into());
            fills.push("out.stencil = R.stencil;".into());
        }
        if !fields.is_empty() {
            self.out += "struct PixelOut {\n";
            for field in &fields {
                self.out += &format!("    {field}\n");
            }
            self.out += "};\n";
        }
        let early = if self.early_depth {
            "[[early_fragment_tests]] "
        } else {
            ""
        };
        let result = if fields.is_empty() {
            "void"
        } else {
            "PixelOut"
        };
        self.out += &format!(
            "{early}fragment {result} {entry}({}{}) {{\n",
            arguments.join(", "),
            self.entry_declarations()
        );
        if arguments.is_empty() {
            // The declarations started with a comma.
            self.out = self
                .out
                .replacen(&format!("{entry}(, "), &format!("{entry}("), 1);
        }
        self.indent = 1;
        self.line("Regs R = {};");
        for element in inputs {
            let register = element.register;
            let components = mask_components(element.mask);
            let n = components.len();
            let target = format!("R.v[{register}].{}", swizzle(&components));
            let first = first_component(element.mask);
            match element.system {
                0 => {
                    let ty = signature_type(element.kind);
                    let name = format!("in.f_{}", user_name(&element));
                    let value = match self.evaluated.contains(&register) && ty == Ty::F {
                        true => match self.interpolation_of(register, ty) {
                            3 | 5 => format!("{name}.interpolate_at_centroid()"),
                            6 | 7 => format!("{name}.interpolate_at_sample(sample)"),
                            _ => format!("{name}.interpolate_at_center()"),
                        },
                        false => name,
                    };
                    let value = format!("{value}.{}", swizzle(&(0..n).collect::<Vec<_>>()));
                    self.line(format!("{target} = {};", cast_to_bits(ty, n, &value)));
                }
                1 => {
                    let value = format!(
                        "float4(position.xyz, 1.0f / position.w).{}",
                        swizzle(&components)
                    );
                    self.line(format!("{target} = {};", cast_to_bits(Ty::F, n, &value)));
                }
                9 => self.line(format!(
                    "R.v[{register}].{first} = front ? 0xffffffffu : 0u;"
                )),
                10 => self.line(format!("R.v[{register}].{first} = sample;")),
                7 => self.line(format!("R.v[{register}].{first} = prim;")),
                4 => self.line(format!("R.v[{register}].{first} = layer;")),
                5 => self.line(format!("R.v[{register}].{first} = viewport;")),
                _ => {}
            }
        }
        if self.uses(File::CoverageMask) {
            self.line("R.cov = cov;");
        }
        self.call_main();
        if !fields.is_empty() {
            self.line("PixelOut out = {};");
            for fill in fills {
                self.line(fill);
            }
            self.line("return out;");
        }
        self.indent = 0;
        self.out += "}\n";
        Ok(())
    }

    /// Reads input vertices from the stage before, for hull and geometry
    /// shaders. `position` is the expression for where vertex `k` is in the
    /// draw, and `target` the register array of vertex `k`.
    fn read_vertices(&mut self, position: &str, target: &str) {
        let (count, inputs) = (self.input_vertices(), self.inputs);
        self.line(format!("for (uint k = 0u; k < {count}u; k++) {{"));
        self.line(format!("    uint position = {position};"));
        self.line(
            "    uint slot = instance * params.vertices + d3d_vertex(params, indices, position);",
        );
        self.line(format!(
            "    for (uint r = 0u; r < min({inputs}u, params.input_stride); r++) {target}[k][r] = stage_in[slot * params.input_stride + r];"
        ));
        self.line("}");
    }

    fn stage_arguments(&self, buffers: &[(Buffer, &str)]) -> String {
        buffers
            .iter()
            .map(|(buffer, declaration)| {
                format!(", {declaration} [[buffer({})]]", self.slot(*buffer))
            })
            .collect()
    }

    fn hull_entry(&mut self, entry: &str) -> Result<(), String> {
        if !matches!(self.domain, 2 | 3) {
            return Err("Metal can only tessellate triangles and quads, not lines".into());
        }
        let arguments = self.stage_arguments(&[
            (Buffer::Params, "constant StageParams& params"),
            (Buffer::Indices, "const device uchar* indices"),
            (Buffer::StageIn, "const device uint4* stage_in"),
            (Buffer::StageOut, "device uint4* stage_out"),
            (Buffer::Patches, "device uint4* patches"),
            (Buffer::TessFactors, "device half* factors"),
        ]);
        self.out += &format!(
            "kernel void {entry}(uint2 id [[thread_position_in_grid]]{arguments}{}) {{\n",
            self.entry_declarations()
        );
        self.indent = 1;
        let (inputs, outputs, patch_registers) = (self.inputs, self.outputs, self.patch);
        let (input_points, output_points) = (self.input_vertices(), self.output_points.max(1));
        self.line("if (id.x >= params.count || id.y >= params.instances) return;");
        self.line("Regs R = {};");
        self.line("uint instance = id.y, patch = id.y * params.count + id.x;");
        self.line("R.prim = id.x;");
        self.read_vertices(&format!("id.x * {input_points}u + k"), "R.icp");
        let arguments = self.arguments();
        if !self
            .phases
            .iter()
            .any(|p| p.kind == PhaseKind::ControlPoint)
        {
            // Without a control point phase, the control points pass through.
            self.line(format!(
                "for (uint k = 0u; k < {}u; k++) for (uint r = 0u; r < {}u; r++) R.ocp[k][r] = R.icp[k][r];",
                output_points.min(input_points),
                inputs.min(outputs)
            ));
        }
        for (number, phase) in self.phases.clone().into_iter().enumerate() {
            match phase.kind {
                PhaseKind::ControlPoint => self.line(format!(
                    "for (uint k = 0u; k < {output_points}u; k++) {{ R.cpid = k; phase{number}({arguments}); }}"
                )),
                PhaseKind::Fork => self.line(format!(
                    "for (uint i = 0u; i < {}u; i++) {{ R.fork = i; phase{number}({arguments}); }}",
                    phase.instances
                )),
                PhaseKind::Join => self.line(format!(
                    "for (uint i = 0u; i < {}u; i++) {{ R.join = i; phase{number}({arguments}); }}",
                    phase.instances
                )),
                PhaseKind::Main => {}
            }
        }
        self.line(format!(
            "for (uint k = 0u; k < {output_points}u; k++) for (uint r = 0u; r < {outputs}u; r++) stage_out[(patch * {output_points}u + k) * {outputs}u + r] = R.ocp[k][r];"
        ));
        self.line(format!(
            "for (uint r = 0u; r < {patch_registers}u; r++) patches[patch * {patch_registers}u + r] = R.pc[r];"
        ));
        // Signatures number the factors with D3D_NAME: 11 and 12 are a
        // quad's edges and insides, and 13 and 14 a triangle's, with the
        // semantic index saying which.
        let (stride, edges, inside) = match self.domain {
            2 => (4, 13, 14),
            _ => (6, 11, 12),
        };
        for element in self.io.patch.clone() {
            let at = match element.system {
                s if s == edges => element.index,
                s if s == inside => stride - 2 + element.index + (self.domain == 2) as u32,
                _ => continue,
            };
            if at >= stride {
                continue;
            }
            let component = first_component(element.mask);
            self.line(format!(
                "factors[patch * {stride}u + {at}u] = half(as_type<float>(R.pc[{}].{component}));",
                element.register
            ));
        }
        self.indent = 0;
        self.out += "}\n";
        Ok(())
    }

    fn domain_entry(&mut self, entry: &str) -> Result<(), String> {
        let (patch, domain) = match self.domain {
            2 => ("triangle", "float3 domain [[position_in_patch]]"),
            3 => ("quad", "float2 domain [[position_in_patch]]"),
            _ => return Err("Metal can only tessellate triangles and quads, not lines".into()),
        };
        self.vertex_out_struct();
        let arguments = self.stage_arguments(&[
            (Buffer::Params, "constant StageParams& params"),
            (Buffer::StageIn, "const device uint4* stage_in"),
            (Buffer::Patches, "const device uint4* patches"),
        ]);
        self.out += &format!(
            "[[patch({patch})]] vertex VertexOut {entry}(uint patch_id [[patch_id]], {domain}, uint iid [[instance_id]]{arguments}{}) {{\n",
            self.entry_declarations()
        );
        self.indent = 1;
        let (inputs, patch_registers, points) = (self.inputs, self.patch, self.input_vertices());
        self.line("Regs R = {};");
        self.line("uint patch = iid * params.count + patch_id;");
        self.line(format!(
            "for (uint k = 0u; k < {points}u; k++) for (uint r = 0u; r < min({inputs}u, params.input_stride); r++) R.icp[k][r] = stage_in[(patch * {points}u + k) * params.input_stride + r];"
        ));
        self.line(format!(
            "for (uint r = 0u; r < min({patch_registers}u, params.patch_stride); r++) R.pc[r] = patches[patch * params.patch_stride + r];"
        ));
        match self.domain {
            2 => self.line("R.domain = domain;"),
            _ => self.line("R.domain = float3(domain, 0.0f);"),
        }
        self.line("R.prim = patch_id;");
        self.call_main();
        self.fill_vertex_out("R.o");
        self.line("return out;");
        self.indent = 0;
        self.out += "}\n";
        Ok(())
    }

    fn geometry_entry(&mut self, entry: &str) {
        let arguments = self.stage_arguments(&[
            (Buffer::Params, "constant StageParams& params"),
            (Buffer::Indices, "const device uchar* indices"),
            (Buffer::StageIn, "const device uint4* stage_in"),
            (Buffer::Counts, "device uint* counts"),
        ]);
        self.out += &format!(
            "kernel void {entry}(uint2 id [[thread_position_in_grid]]{arguments}{}) {{\n",
            self.entry_declarations()
        );
        self.indent = 1;
        let (instances, vertices, count) =
            (self.gs_instances, self.gs_vertices(), self.input_vertices());
        self.line(format!("uint instance = id.y / {instances}u;"));
        self.line("if (id.x >= params.count || instance >= params.instances) return;");
        self.line("Regs R = {};");
        self.line("uint thread_index = id.y * params.count + id.x;");
        self.line(format!("R.base = thread_index * {vertices}u;"));
        self.line(format!("R.prim = id.x; R.gsi = id.y % {instances}u;"));
        // Strips share vertices. Every other triangle of a triangle strip
        // swaps its first two, so they all face the same way.
        let position = match count {
            3 => "params.strip == 0u ? id.x * 3u + k : id.x + ((id.x & 1u) != 0u && k < 2u ? 1u - k : k)"
                .to_string(),
            n => format!("params.strip == 0u ? id.x * {n}u + k : id.x + k"),
        };
        self.read_vertices(&position, "R.v");
        self.call_main();
        self.line("counts[thread_index] = R.count;");
        self.indent = 0;
        self.out += "}\n";
    }

    fn draw_entry(&mut self, entry: &str) {
        self.vertex_out_struct();
        let arguments = self.stage_arguments(&[
            (Buffer::StageOut, "const device uint4* stage_out"),
            (Buffer::Counts, "const device uint* counts"),
        ]);
        self.out += &format!("vertex VertexOut {entry}(uint vid [[vertex_id]]{arguments}) {{\n");
        self.indent = 1;
        let (outputs, vertices) = (self.outputs, self.gs_vertices());
        self.line(format!("uint4 o[{outputs}];"));
        self.line(format!(
            "bool used = vid % {vertices}u < counts[vid / {vertices}u];"
        ));
        self.line(format!(
            "for (uint r = 0u; r < {outputs}u; r++) o[r] = used ? stage_out[vid * {outputs}u + r] : uint4(0u);"
        ));
        self.fill_vertex_out("o");
        // Unused vertices all go to the same place off the screen, so
        // nothing they make is drawn.
        self.line("if (!used) out.position = float4(2.0f, 2.0f, 2.0f, 1.0f);");
        self.line("return out;");
        self.indent = 0;
        self.out += "}\n";
    }
}

/// Converts a typed value to register bits.
fn cast_to_bits(ty: Ty, n: usize, value: &str) -> String {
    match ty {
        Ty::U => value.to_string(),
        _ => format!("as_type<{}>({value})", type_name(Ty::U, n)),
    }
}

// ---- Instructions ----

impl Generator<'_> {
    /// The components a destination writes.
    fn written(&self, d: &Operand) -> Vec<usize> {
        match d.components {
            4 => mask_components(d.mask),
            _ => vec![0],
        }
    }

    /// An index into a register file, such as the `r1.x + 3` of
    /// `cb0[r1.x + 3]`. Relative indices are kept below `limit`.
    fn index(&mut self, o: &Operand, k: usize, limit: u32) -> Result<String, String> {
        let index = o.indices.get(k).ok_or("an operand is missing an index")?;
        Ok(match &index.relative {
            None => index.value.to_string(),
            Some(relative) => {
                let relative = self.src(relative, &[0], Ty::U)?;
                let sum = match index.value {
                    0 => relative,
                    value => format!("{relative} + {value}u"),
                };
                format!("min({sum}, {}u)", limit.max(1) - 1)
            }
        })
    }

    /// A register as a `uint4`, to read.
    fn register(&mut self, o: &Operand) -> Result<String, String> {
        self.register_for(o, false)
    }

    /// A register as a `uint4`, to read, or to write if `write`.
    fn register_for(&mut self, o: &Operand, write: bool) -> Result<String, String> {
        let (inputs, outputs, patch) = (self.inputs, self.outputs, self.patch);
        let vertices = self.input_vertices();
        Ok(match o.file {
            File::Temp => format!("R.r[{}]", o.index(0)),
            File::IndexableTemp => {
                let size = self.indexable.get(&o.index(0)).copied().unwrap_or(1).max(1);
                let index = o.indices.get(1).ok_or("an operand is missing an index")?;
                let at = match &index.relative {
                    None if index.value < size => index.value.to_string(),
                    None => (size + write as u32).to_string(),
                    Some(relative) => {
                        let relative = self.src(relative, &[0], Ty::U)?;
                        let sum = match index.value {
                            0 => relative,
                            value => format!("{relative} + {value}u"),
                        };
                        match write {
                            false => format!("min({sum}, {size}u)"),
                            true => format!("select({}u, {sum}, {sum} < {size}u)", size + 1),
                        }
                    }
                };
                format!("R.x{}[{at}]", o.index(0))
            }
            File::Input if o.indices.len() == 2 => {
                let array = match self.stage {
                    Stage::Geometry => "v",
                    _ => "icp",
                };
                let vertex = self.index(o, 0, vertices)?;
                format!("R.{array}[{vertex}][{}]", self.index(o, 1, inputs)?)
            }
            File::Input => format!("R.v[{}]", self.index(o, 0, inputs)?),
            File::InputControlPoint => {
                let vertex = self.index(o, 0, vertices)?;
                format!("R.icp[{vertex}][{}]", self.index(o, 1, inputs)?)
            }
            File::OutputControlPoint => {
                let point = self.index(o, 0, self.output_points.max(1))?;
                format!("R.ocp[{point}][{}]", self.index(o, 1, outputs)?)
            }
            File::InputPatchConstant => format!("R.pc[{}]", self.index(o, 0, patch)?),
            File::Output => match self.phase {
                PhaseKind::ControlPoint => format!("R.ocp[R.cpid][{}]", self.index(o, 0, outputs)?),
                PhaseKind::Fork | PhaseKind::Join => format!("R.pc[{}]", self.index(o, 0, patch)?),
                PhaseKind::Main => format!("R.o[{}]", self.index(o, 0, outputs)?),
            },
            File::ConstantBuffer => {
                let slot = o.index(0);
                let size = self.constant_buffers.get(&slot).copied().unwrap_or(4096);
                format!("cb{slot}[{}]", self.index(o, 1, size)?)
            }
            File::ImmediateConstantBuffer => {
                let size = (self.icb.len() as u32).div_ceil(4);
                format!("icb[{}]", self.index(o, 0, size)?)
            }
            File::PrimitiveId => "uint4(R.prim)".into(),
            File::ForkInstanceId => "uint4(R.fork)".into(),
            File::JoinInstanceId => "uint4(R.join)".into(),
            File::OutputControlPointId => "uint4(R.cpid)".into(),
            File::GsInstanceId => "uint4(R.gsi)".into(),
            File::ThreadId => "uint4(R.tid, 0u)".into(),
            File::GroupId => "uint4(R.gid, 0u)".into(),
            File::ThreadIdInGroup => "uint4(R.ltid, 0u)".into(),
            File::ThreadIndexInGroup => "uint4(R.lidx)".into(),
            File::CoverageMask => "uint4(R.cov)".into(),
            File::DomainPoint => "as_type<uint4>(float4(R.domain, 0.0f))".into(),
            File::OutputDepth | File::OutputDepthGreaterEqual | File::OutputDepthLessEqual => {
                "uint4(R.depth)".into()
            }
            File::OutputCoverageMask => "uint4(R.mask)".into(),
            File::OutputStencilRef => "uint4(R.stencil)".into(),
            File::CycleCounter | File::InnerCoverage => "uint4(0u)".into(),
            file => return Err(format!("operand type {file:?} isn't supported here")),
        })
    }

    /// Reads a source operand as `ty` for the destination components
    /// `components`, applying its swizzle and modifiers.
    fn src(&mut self, o: &Operand, components: &[usize], ty: Ty) -> Result<String, String> {
        let n = components.len();
        let selected = o.select(components);
        let mut text = match o.file {
            File::Immediate32 => {
                let parts: Vec<String> =
                    selected.iter().map(|&c| literal(o.values[c], ty)).collect();
                match n {
                    1 => parts[0].clone(),
                    _ => format!("{}({})", type_name(ty, n), parts.join(", ")),
                }
            }
            File::Immediate64 => return Err("64-bit immediates aren't supported".into()),
            _ => {
                let bits = format!("{}.{}", self.register(o)?, swizzle(&selected));
                cast(ty, n, &bits)
            }
        };
        if o.absolute {
            text = format!("abs({text})");
        }
        if o.negate {
            text = format!("(-{text})");
        }
        Ok(text)
    }

    /// Writes `value`, which has one component for each written component.
    fn store(&mut self, d: &Operand, value: &str, ty: Ty, saturate: bool) -> Result<(), String> {
        let components = self.written(d);
        let n = components.len();
        let mut value = value.to_string();
        if saturate && ty == Ty::F {
            // Precise, as Direct3D's saturate of a NaN is 0.
            let t = type_name(Ty::F, n);
            value = format!("precise::clamp({value}, {t}(0.0f), {t}(1.0f))");
        }
        let bits = cast_to_bits(ty, n, &value);
        let target = match d.file {
            File::Null => return Ok(()),
            File::OutputDepth | File::OutputDepthGreaterEqual | File::OutputDepthLessEqual => {
                "R.depth".to_string()
            }
            File::OutputCoverageMask => "R.mask".into(),
            File::OutputStencilRef => "R.stencil".into(),
            _ => format!("{}.{}", self.register_for(d, true)?, swizzle(&components)),
        };
        self.line(format!("{target} = {bits};"));
        Ok(())
    }

    /// An instruction that works on each component by itself. `f` gets the
    /// sources and the source type's name.
    fn each(
        &mut self,
        ins: &Instruction,
        input: Ty,
        output: Ty,
        f: impl Fn(&[String], &str, usize) -> String,
    ) -> Result<(), String> {
        let d = &ins.operands[0];
        if d.file == File::Null {
            return Ok(());
        }
        let components = self.written(d);
        let mut sources = Vec::new();
        for o in &ins.operands[1..] {
            sources.push(self.src(o, &components, input)?);
        }
        let n = components.len();
        let value = f(&sources, &type_name(input, n), n);
        self.store(d, &value, output, ins.saturate)
    }

    /// An instruction that calls a helper on each component.
    fn each_helper(
        &mut self,
        ins: &Instruction,
        input: Ty,
        output: Ty,
        helper: &str,
    ) -> Result<(), String> {
        let d = &ins.operands[0];
        if d.file == File::Null {
            return Ok(());
        }
        let mut calls = Vec::new();
        for c in self.written(d) {
            let mut arguments = Vec::new();
            for o in &ins.operands[1..] {
                arguments.push(self.src(o, &[c], input)?);
            }
            calls.push(format!("{helper}({})", arguments.join(", ")));
        }
        let value = match calls.len() {
            1 => calls.remove(0),
            n => format!("{}({})", type_name(output, n), calls.join(", ")),
        };
        self.store(d, &value, output, ins.saturate)
    }

    /// An instruction with two destinations, each computed from the sources
    /// read for its own components. Both are computed before either is
    /// written, since a destination can also be a source.
    fn pair(
        &mut self,
        ins: &Instruction,
        input: Ty,
        outputs: [Ty; 2],
        f: impl Fn(usize, &[String], &str) -> String,
    ) -> Result<(), String> {
        let mut values = Vec::new();
        for which in 0..2 {
            let d = &ins.operands[which];
            if d.file == File::Null {
                values.push(None);
                continue;
            }
            let components = self.written(d);
            let mut sources = Vec::new();
            for o in &ins.operands[2..] {
                sources.push(self.src(o, &components, input)?);
            }
            let n = components.len();
            values.push(Some((f(which, &sources, &type_name(input, n)), n)));
        }
        self.line("{");
        self.indent += 1;
        for (which, value) in values.iter().enumerate() {
            if let Some((value, n)) = value {
                self.line(format!(
                    "{} q{which} = {value};",
                    type_name(outputs[which], *n)
                ));
            }
        }
        for (which, value) in values.iter().enumerate() {
            if value.is_some() {
                let d = ins.operands[which].clone();
                self.store(&d, &format!("q{which}"), outputs[which], ins.saturate)?;
            }
        }
        self.indent -= 1;
        self.line("}");
        Ok(())
    }

    fn condition(&mut self, ins: &Instruction, at: usize) -> Result<String, String> {
        let value = self.src(&ins.operands[at], &[0], Ty::U)?;
        Ok(match ins.nonzero {
            true => format!("{value} != 0u"),
            false => format!("{value} == 0u"),
        })
    }

    fn instruction(&mut self, ins: &Instruction) -> Result<(), String> {
        use op::*;
        let o = &ins.operands;
        // mov and movc keep the bits unless they change the value.
        let modified =
            |list: &[Operand]| ins.saturate || list.iter().any(|o| o.negate || o.absolute);
        match ins.opcode {
            ADD => self.each(ins, Ty::F, Ty::F, |s, _, _| format!("{} + {}", s[0], s[1])),
            MUL => self.each(ins, Ty::F, Ty::F, |s, _, _| format!("{} * {}", s[0], s[1])),
            // Fast math makes x / x 1, which is NaN for 0, infinity and NaN.
            DIV => self.each(ins, Ty::F, Ty::F, |s, t, n| match s[0] == s[1] {
                true => {
                    let u = type_name(Ty::U, n);
                    let finite = format!(
                        "(as_type<{u}>({}) & {u}(0x7fffffffu)) - {u}(1u) < {u}(0x7f7fffffu)",
                        s[0]
                    );
                    format!("select({t}(as_type<float>(0x7fc00000u)), {t}(1.0f), {finite})")
                }
                false => format!("{} / {}", s[0], s[1]),
            }),
            // Direct3D lets `mad` be fused unless it's `precise`, and a fused
            // one is faster. A precise one is unfused, as `body` turns
            // contraction off for it.
            MAD if ins.precise() => {
                self.each(ins, Ty::F, Ty::F, |s, _, _| format!("{} * {} + {}", s[0], s[1], s[2]))
            }
            MAD => self.each(ins, Ty::F, Ty::F, |s, _, _| format!("fma({}, {}, {})", s[0], s[1], s[2])),
            // Metal's fast math doesn't promise what these do with a NaN, so
            // these are the precise ones, which give the other value as
            // Direct3D does.
            MIN => self.each(ins, Ty::F, Ty::F, |s, _, _| format!("precise::fmin({}, {})", s[0], s[1])),
            MAX => self.each(ins, Ty::F, Ty::F, |s, _, _| format!("precise::fmax({}, {})", s[0], s[1])),
            FRC => self.each(ins, Ty::F, Ty::F, |s, _, _| format!("d3d_frc({})", s[0])),
            ROUND_NE => self.each(ins, Ty::F, Ty::F, |s, _, _| format!("rint({})", s[0])),
            ROUND_NI => self.each(ins, Ty::F, Ty::F, |s, _, _| format!("floor({})", s[0])),
            ROUND_PI => self.each(ins, Ty::F, Ty::F, |s, _, _| format!("ceil({})", s[0])),
            ROUND_Z => self.each(ins, Ty::F, Ty::F, |s, _, _| format!("trunc({})", s[0])),
            EXP => self.each(ins, Ty::F, Ty::F, |s, _, _| format!("exp2({})", s[0])),
            LOG => self.each(ins, Ty::F, Ty::F, |s, _, _| format!("log2({})", s[0])),
            SQRT => self.each(ins, Ty::F, Ty::F, |s, _, _| format!("sqrt({})", s[0])),
            RSQ => self.each(ins, Ty::F, Ty::F, |s, _, _| format!("rsqrt({})", s[0])),
            RCP => self.each(ins, Ty::F, Ty::F, |s, t, _| format!("{t}(1.0f) / {}", s[0])),
            // Metal's derivatives are fine ones, a value for each row or
            // column of the quad. Coarse ones have one for the whole quad.
            DERIV_RTX_FINE => self.each(ins, Ty::F, Ty::F, |s, _, _| format!("dfdx({})", s[0])),
            DERIV_RTY_FINE => self.each(ins, Ty::F, Ty::F, |s, _, _| format!("dfdy({})", s[0])),
            DERIV_RTX | DERIV_RTX_COARSE => {
                self.each(ins, Ty::F, Ty::F, |s, _, _| format!("d3d_coarse_x({})", s[0]))
            }
            DERIV_RTY | DERIV_RTY_COARSE => {
                self.each(ins, Ty::F, Ty::F, |s, _, _| format!("d3d_coarse_y({})", s[0]))
            }
            EQ | NE | LT | GE => {
                // Against an immediate infinity or NaN, it's all done with
                // bits.
                let components = self.written(&o[0]);
                let exact = o[1..3].iter().any(|o| {
                    o.file == File::Immediate32
                        && o.select(&components)
                            .iter()
                            .any(|&c| o.values[c] & 0x7f80_0000 == 0x7f80_0000)
                });
                self.each(ins, Ty::F, Ty::U, |s, _, n| {
                    bool_bits(&float_compare(ins.opcode, &s[0], &s[1], n, exact), n)
                })
            }
            IEQ | INE | ILT | IGE | ULT | UGE => {
                let (ty, operator) = match ins.opcode {
                    IEQ => (Ty::U, "=="),
                    INE => (Ty::U, "!="),
                    ILT => (Ty::I, "<"),
                    IGE => (Ty::I, ">="),
                    ULT => (Ty::U, "<"),
                    _ => (Ty::U, ">="),
                };
                self.each(ins, ty, Ty::U, |s, _, n| {
                    bool_bits(&format!("{} {operator} {}", s[0], s[1]), n)
                })
            }
            IADD => self.each(ins, Ty::U, Ty::U, |s, _, _| format!("{} + {}", s[0], s[1])),
            IMAD | UMAD => {
                self.each(ins, Ty::U, Ty::U, |s, _, _| format!("{} * {} + {}", s[0], s[1], s[2]))
            }
            IMAX => self.each(ins, Ty::I, Ty::I, |s, _, _| format!("max({}, {})", s[0], s[1])),
            IMIN => self.each(ins, Ty::I, Ty::I, |s, _, _| format!("min({}, {})", s[0], s[1])),
            UMAX => self.each(ins, Ty::U, Ty::U, |s, _, _| format!("max({}, {})", s[0], s[1])),
            UMIN => self.each(ins, Ty::U, Ty::U, |s, _, _| format!("min({}, {})", s[0], s[1])),
            INEG => self.each(ins, Ty::U, Ty::U, |s, t, _| format!("{t}(0u) - {}", s[0])),
            ISHL => self.each(ins, Ty::U, Ty::U, |s, _, _| format!("{} << ({} & 31u)", s[0], s[1])),
            USHR => self.each(ins, Ty::U, Ty::U, |s, _, _| format!("{} >> ({} & 31u)", s[0], s[1])),
            ISHR => self.each(ins, Ty::I, Ty::I, |s, _, _| format!("{} >> ({} & 31)", s[0], s[1])),
            AND => self.each(ins, Ty::U, Ty::U, |s, _, _| format!("{} & {}", s[0], s[1])),
            OR => self.each(ins, Ty::U, Ty::U, |s, _, _| format!("{} | {}", s[0], s[1])),
            XOR => self.each(ins, Ty::U, Ty::U, |s, _, _| format!("{} ^ {}", s[0], s[1])),
            NOT => self.each(ins, Ty::U, Ty::U, |s, _, _| format!("~{}", s[0])),
            ITOF => self.each(ins, Ty::I, Ty::F, |s, _, n| format!("{}({})", type_name(Ty::F, n), s[0])),
            UTOF => self.each(ins, Ty::U, Ty::F, |s, _, n| format!("{}({})", type_name(Ty::F, n), s[0])),
            FTOI => self.each(ins, Ty::F, Ty::I, |s, _, n| format!("{}({})", type_name(Ty::I, n), s[0])),
            FTOU => self.each(ins, Ty::F, Ty::U, |s, t, n| {
                format!("{}(precise::fmax({}, {t}(0.0f)))", type_name(Ty::U, n), s[0])
            }),
            COUNTBITS => self.each(ins, Ty::U, Ty::U, |s, _, _| format!("popcount({})", s[0])),
            BFREV => self.each(ins, Ty::U, Ty::U, |s, _, _| format!("reverse_bits({})", s[0])),
            FIRSTBIT_HI => self.each_helper(ins, Ty::U, Ty::U, "d3d_firstbit_hi"),
            FIRSTBIT_LO => self.each_helper(ins, Ty::U, Ty::U, "d3d_firstbit_lo"),
            FIRSTBIT_SHI => self.each_helper(ins, Ty::U, Ty::U, "d3d_firstbit_shi"),
            UBFE => self.each_helper(ins, Ty::U, Ty::U, "d3d_ubfe"),
            IBFE => self.each_helper(ins, Ty::U, Ty::U, "d3d_ibfe"),
            BFI => self.each_helper(ins, Ty::U, Ty::U, "d3d_bfi"),
            MSAD => self.each_helper(ins, Ty::U, Ty::U, "d3d_msad"),
            F32TOF16 => self.each_helper(ins, Ty::F, Ty::U, "d3d_f32tof16"),
            F16TOF32 => self.each_helper(ins, Ty::U, Ty::F, "d3d_f16tof32"),
            MOV => {
                let ty = if modified(&o[1..]) { Ty::F } else { Ty::U };
                self.each(ins, ty, ty, |s, _, _| s[0].clone())
            }
            MOVC => {
                let ty = if modified(&o[2..]) { Ty::F } else { Ty::U };
                let d = &o[0];
                if d.file == File::Null {
                    return Ok(());
                }
                let components = self.written(d);
                let n = components.len();
                let test = self.src(&o[1], &components, Ty::U)?;
                let yes = self.src(&o[2], &components, ty)?;
                let no = self.src(&o[3], &components, ty)?;
                let zero = type_name(Ty::U, n);
                let value = format!("select({no}, {yes}, {test} != {zero}(0u))");
                self.store(d, &value, ty, ins.saturate)
            }
            DP2 | DP3 | DP4 => {
                let size = (ins.opcode - DP2 + 2) as usize;
                let all: Vec<usize> = (0..size).collect();
                let a = self.src(&o[1], &all, Ty::F)?;
                let b = self.src(&o[2], &all, Ty::F)?;
                let n = self.written(&o[0]).len();
                let dot = if ins.precise() { "d3d_precise_dot" } else { "dot" };
                let value = splat(&format!("{dot}({a}, {b})"), Ty::F, n);
                self.store(&o[0], &value, Ty::F, ins.saturate)
            }
            SINCOS => self.pair(ins, Ty::F, [Ty::F, Ty::F], |which, s, _| match which {
                0 => format!("sin({})", s[0]),
                _ => format!("cos({})", s[0]),
            }),
            UDIV => self.pair(ins, Ty::U, [Ty::U, Ty::U], |which, s, t| {
                let operator = if which == 0 { "/" } else { "%" };
                let (a, b) = (&s[0], &s[1]);
                format!(
                    "select({t}(0xffffffffu), {a} {operator} select({b}, {t}(1u), {b} == {t}(0u)), {b} != {t}(0u))"
                )
            }),
            IMUL => self.pair(ins, Ty::I, [Ty::I, Ty::I], |which, s, _| match which {
                0 => format!("mulhi({}, {})", s[0], s[1]),
                _ => format!("{} * {}", s[0], s[1]),
            }),
            UMUL => self.pair(ins, Ty::U, [Ty::U, Ty::U], |which, s, _| match which {
                0 => format!("mulhi({}, {})", s[0], s[1]),
                _ => format!("{} * {}", s[0], s[1]),
            }),
            UADDC => self.pair(ins, Ty::U, [Ty::U, Ty::U], |which, s, t| match which {
                0 => format!("{} + {}", s[0], s[1]),
                _ => format!("select({t}(0u), {t}(1u), {0} + {1} < {0})", s[0], s[1]),
            }),
            USUBB => self.pair(ins, Ty::U, [Ty::U, Ty::U], |which, s, t| match which {
                0 => format!("{} - {}", s[0], s[1]),
                _ => format!("select({t}(0u), {t}(1u), {} < {})", s[0], s[1]),
            }),
            SWAPC => self.pair(ins, Ty::U, [Ty::U, Ty::U], |which, s, t| {
                let (first, second) = if which == 0 { (&s[1], &s[2]) } else { (&s[2], &s[1]) };
                format!("select({first}, {second}, {} != {t}(0u))", s[0])
            }),
            // Flow control.
            IF => {
                let condition = self.condition(ins, 0)?;
                self.line(format!("if ({condition}) {{"));
                self.indent += 1;
                Ok(())
            }
            ELSE => {
                self.close()?;
                self.line("} else {");
                self.indent += 1;
                Ok(())
            }
            ENDIF | ENDLOOP | ENDSWITCH => {
                self.close()?;
                self.line("}");
                Ok(())
            }
            LOOP => {
                self.line("while (true) {");
                self.indent += 1;
                Ok(())
            }
            BREAK => {
                self.line("break;");
                Ok(())
            }
            CONTINUE => {
                self.line("continue;");
                Ok(())
            }
            BREAKC | CONTINUEC | RETC => {
                let condition = self.condition(ins, 0)?;
                let what = match ins.opcode {
                    BREAKC => "break",
                    CONTINUEC => "continue",
                    _ => "return",
                };
                self.line(format!("if ({condition}) {what};"));
                Ok(())
            }
            RET => {
                self.line("return;");
                Ok(())
            }
            SWITCH => {
                let value = self.src(&o[0], &[0], Ty::I)?;
                self.line(format!("switch ({value}) {{"));
                self.indent += 1;
                Ok(())
            }
            CASE => {
                let value = literal(o[0].values[0], Ty::I);
                self.indent -= 1;
                self.line(format!("case {value}: {{}}"));
                self.indent += 1;
                Ok(())
            }
            DEFAULT => {
                self.indent -= 1;
                self.line("default: {}");
                self.indent += 1;
                Ok(())
            }
            DISCARD => {
                let condition = self.condition(ins, 0)?;
                self.line(format!("if ({condition}) discard_fragment();"));
                Ok(())
            }
            CALL => {
                let arguments = self.arguments();
                self.line(format!("sub{}({arguments});", o[0].index(0)));
                Ok(())
            }
            CALLC => {
                let condition = self.condition(ins, 0)?;
                let arguments = self.arguments();
                self.line(format!("if ({condition}) sub{}({arguments});", o[1].index(0)));
                Ok(())
            }
            EMIT | EMIT_STREAM | EMITTHENCUT | EMITTHENCUT_STREAM | CUT | CUT_STREAM => {
                if self.stage != Stage::Geometry {
                    return Err("only geometry shaders can emit vertices".into());
                }
                let stream = match ins.opcode {
                    EMIT_STREAM | EMITTHENCUT_STREAM | CUT_STREAM => o[0].index(0),
                    _ => 0,
                };
                // Only stream 0 goes to the rasterizer.
                if stream != 0 {
                    return Ok(());
                }
                if matches!(ins.opcode, EMIT | EMIT_STREAM | EMITTHENCUT | EMITTHENCUT_STREAM) {
                    self.line("d3d_emit(R, stage_out);");
                }
                if matches!(ins.opcode, CUT | CUT_STREAM | EMITTHENCUT | EMITTHENCUT_STREAM) {
                    self.line("R.strip = 0u;");
                }
                Ok(())
            }
            SYNC => {
                let mut flags = Vec::new();
                if ins.controls & 2 != 0 {
                    flags.push("mem_flags::mem_threadgroup");
                }
                if ins.controls & 12 != 0 {
                    flags.push("mem_flags::mem_device");
                    if self.uavs.values().any(|u| u.kind == Kind::Typed) {
                        flags.push("mem_flags::mem_texture");
                    }
                }
                if flags.is_empty() {
                    flags.push("mem_flags::mem_none");
                }
                // Metal can only wait for the whole group, in kernels.
                if ins.controls & 1 != 0 && self.stage == Stage::Compute {
                    self.line(format!("threadgroup_barrier({});", flags.join(" | ")));
                } else if ins.controls & 14 != 0 {
                    // Only a fence, which Metal has from version 3.2 (macOS
                    // 15), in every kind of function. Older versions have
                    // nothing to order memory outside a barrier.
                    let group = self.stage == Stage::Compute && ins.controls & 8 == 0;
                    let scope = match group {
                        true => "thread_scope_threadgroup",
                        false => "thread_scope_device",
                    };
                    self.line("#if __METAL_VERSION__ >= 320");
                    self.line(format!(
                        "atomic_thread_fence({}, memory_order_seq_cst, {scope});",
                        flags.join(" | ")
                    ));
                    self.line("#endif");
                }
                Ok(())
            }
            NOP | CUSTOMDATA | LABEL | ABORT | DEBUG_BREAK | HS_DECLS => Ok(()),
            DCL_RESOURCE..=DCL_GLOBAL_FLAGS
            | DCL_STREAM..=DCL_RESOURCE_STRUCTURED
            | DCL_GS_INSTANCE_COUNT => Ok(()),
            SAMPLE | SAMPLE_B | SAMPLE_L | SAMPLE_D | SAMPLE_C | SAMPLE_C_LZ => self.sample(ins),
            GATHER4 | GATHER4_C | GATHER4_PO | GATHER4_PO_C => self.gather(ins),
            LD | LD_MS => self.load(ins),
            LOD => self.lod(ins),
            RESINFO => self.resinfo(ins),
            BUFINFO => self.bufinfo(ins),
            SAMPLE_INFO => self.sample_info(ins),
            SAMPLE_POS => self.sample_pos(ins),
            EVAL_SNAPPED | EVAL_SAMPLE_INDEX | EVAL_CENTROID => self.eval(ins),
            LD_RAW | LD_STRUCTURED => self.load_buffer(ins),
            STORE_RAW | STORE_STRUCTURED => self.store_buffer(ins),
            LD_UAV_TYPED => self.load_uav(ins),
            STORE_UAV_TYPED => self.store_uav(ins),
            ATOMIC_AND..=IMM_ATOMIC_UMIN => self.atomic(ins),
            opcode => Err(format!("opcode {opcode} isn't supported")),
        }
    }

    fn close(&mut self) -> Result<(), String> {
        if self.indent <= 1 {
            return Err("an endif or endloop has nothing to end".into());
        }
        self.indent -= 1;
        Ok(())
    }
}

// ---- Textures and buffers ----

/// Whether Metal textures of a Direct3D dimension have mipmaps.
fn has_mipmaps(dimension: u32) -> bool {
    matches!(dimension, 3 | 5 | 6 | 8 | 10)
}

impl Generator<'_> {
    fn texture(&self, o: &Operand) -> Result<Resource, String> {
        let table = match o.file {
            File::Uav => &self.uavs,
            _ => &self.resources,
        };
        table
            .get(&o.index(0))
            .cloned()
            .ok_or_else(|| format!("{:?} {} isn't declared", o.file, o.index(0)))
    }

    /// For a typed buffer, how many elements its Metal texture starts
    /// before the view does, from [`Buffer::Sizes`].
    fn buffer_skip(&self, o: &Operand) -> Result<Option<String>, String> {
        let texture = self.texture(o)?;
        if texture.kind != Kind::Typed || texture.dimension != 1 {
            return Ok(None);
        }
        let at = if o.file == File::Uav { 128 } else { 0 } + o.index(0);
        Ok(Some(format!("sizes[{at}]")))
    }

    fn texture_name(o: &Operand) -> String {
        match o.file {
            File::Uav => format!("u{}", o.index(0)),
            _ => format!("t{}", o.index(0)),
        }
    }

    /// The coordinates and array index for a texture of `dimension`.
    fn coordinates(
        &mut self,
        dimension: u32,
        o: &Operand,
        ty: Ty,
    ) -> Result<(String, Option<String>), String> {
        let (n, array) = match dimension {
            1 | 2 => (1, None),
            3 | 4 => (2, None),
            5 | 6 => (3, None),
            7 => (1, Some(1)),
            8 | 9 => (2, Some(2)),
            10 => (3, Some(3)),
            _ => return Err(format!("texture dimension {dimension} has no coordinates")),
        };
        let coordinates = self.src(o, &(0..n).collect::<Vec<_>>(), ty)?;
        let array = match array {
            Some(c) => Some(self.src(o, &[c], ty)?),
            None => None,
        };
        Ok((coordinates, array))
    }

    /// `aoffimmi`, for the textures Metal takes offsets for.
    fn offset(&self, ins: &Instruction, dimension: u32) -> Option<String> {
        let [u, v, w] = ins.offsets;
        if ins.offsets == [0; 3] {
            return None;
        }
        match dimension {
            3 | 8 => Some(format!("int2({u}, {v})")),
            5 => Some(format!("int3({u}, {v}, {w})")),
            _ => None,
        }
    }

    /// A texture's 4-component result, swizzled by the resource operand,
    /// for the destination's components.
    fn texel(&self, value: &str, resource: &Operand, d: &Operand) -> String {
        let selected = resource.select(&self.written(d));
        format!("({value}).{}", swizzle(&selected))
    }

    fn sample(&mut self, ins: &Instruction) -> Result<(), String> {
        let o = &ins.operands;
        let texture = self.texture(&o[2])?;
        if texture.kind != Kind::Typed {
            return Err("can't sample a buffer".into());
        }
        let name = Self::texture_name(&o[2]);
        let (coordinates, array) = self.coordinates(texture.dimension, &o[1], Ty::F)?;
        let mut arguments = vec![format!("smp{}", o[3].index(0)), coordinates];
        if let Some(array) = array {
            arguments.push(format!("d3d_array({array}, {name}.get_array_size())"));
        }
        let compare = matches!(ins.opcode, op::SAMPLE_C | op::SAMPLE_C_LZ);
        if compare {
            arguments.push(self.src(&o[4], &[0], Ty::F)?);
        }
        // Metal's 1D textures have no mipmaps.
        if !matches!(texture.dimension, 2 | 7) {
            match ins.opcode {
                op::SAMPLE_B => arguments.push(format!("bias({})", self.src(&o[4], &[0], Ty::F)?)),
                op::SAMPLE_L => arguments.push(format!("level({})", self.src(&o[4], &[0], Ty::F)?)),
                op::SAMPLE_C_LZ => arguments.push("level(0.0f)".into()),
                op::SAMPLE_D => {
                    let (kind, n) = match texture.dimension {
                        5 => ("gradient3d", 3),
                        6 | 10 => ("gradientcube", 3),
                        _ => ("gradient2d", 2),
                    };
                    let all: Vec<usize> = (0..n).collect();
                    let x = self.src(&o[4], &all, Ty::F)?;
                    let y = self.src(&o[5], &all, Ty::F)?;
                    arguments.push(format!("{kind}({x}, {y})"));
                }
                _ => {}
            }
        }
        if let Some(offset) = self.offset(ins, texture.dimension) {
            arguments.push(offset);
        }
        let method = if compare { "sample_compare" } else { "sample" };
        let call = format!("{name}.{method}({})", arguments.join(", "));
        let d = &o[0];
        let n = self.written(d).len();
        let value = match (compare, texture.depth) {
            (true, _) => splat(&call, Ty::F, n),
            (false, true) => self.texel(&format!("float4({call}, 0.0f, 0.0f, 1.0f)"), &o[2], d),
            (false, false) => self.texel(&call, &o[2], d),
        };
        let ty = if texture.depth { Ty::F } else { texture.ty };
        self.store(d, &value, ty, ins.saturate)
    }

    fn gather(&mut self, ins: &Instruction) -> Result<(), String> {
        let o = &ins.operands;
        let programmable = matches!(ins.opcode, op::GATHER4_PO | op::GATHER4_PO_C);
        let compare = matches!(ins.opcode, op::GATHER4_C | op::GATHER4_PO_C);
        let at = if programmable { 3 } else { 2 };
        let texture = self.texture(&o[at])?;
        let name = Self::texture_name(&o[at]);
        let (mut coordinates, array) = self.coordinates(texture.dimension, &o[1], Ty::F)?;
        if programmable && matches!(texture.dimension, 3 | 8) {
            // Metal's offsets must be constants, so move the coordinates.
            let offset = self.src(&o[2], &[0, 1], Ty::I)?;
            coordinates = format!(
                "({coordinates} + float2({offset}) / float2({name}.get_width(0), {name}.get_height(0)))"
            );
        }
        let mut arguments = vec![format!("smp{}", o[at + 1].index(0)), coordinates];
        if let Some(array) = array {
            arguments.push(format!("d3d_array({array}, {name}.get_array_size())"));
        }
        if compare {
            arguments.push(self.src(&o[at + 2], &[0], Ty::F)?);
        }
        if let Some(offset) = self
            .offset(ins, texture.dimension)
            .filter(|_| !programmable)
        {
            arguments.push(offset);
        } else if !texture.depth && matches!(texture.dimension, 3 | 8) {
            arguments.push("int2(0)".into());
        }
        if !texture.depth {
            let component = ['x', 'y', 'z', 'w'][o[at + 1].swizzle[0] as usize];
            arguments.push(format!("component::{component}"));
        }
        let method = if compare { "gather_compare" } else { "gather" };
        let call = format!("{name}.{method}({})", arguments.join(", "));
        let value = self.texel(&call, &o[at], &o[0]);
        let ty = if texture.depth { Ty::F } else { texture.ty };
        self.store(&o[0], &value, ty, ins.saturate)
    }

    fn load(&mut self, ins: &Instruction) -> Result<(), String> {
        let o = &ins.operands;
        let texture = self.texture(&o[2])?;
        if texture.kind != Kind::Typed {
            return Err("ld can't read a raw or structured buffer".into());
        }
        let name = Self::texture_name(&o[2]);
        let (mut coordinates, array) = self.coordinates(texture.dimension, &o[1], Ty::U)?;
        if let Some(skip) = self.buffer_skip(&o[2])? {
            coordinates = format!("d3d_buffer_index({coordinates}, {skip}, {name}.get_width())");
        }
        let mut arguments = Vec::new();
        if let Some(offset) = self.offset(ins, texture.dimension) {
            let n = if texture.dimension == 5 { 3 } else { 2 };
            coordinates = format!(
                "{}({} + {offset})",
                type_name(Ty::U, n),
                cast(Ty::I, n, &coordinates)
            );
        }
        arguments.push(coordinates);
        if let Some(array) = array {
            arguments.push(array);
        }
        if ins.opcode == op::LD_MS {
            arguments.push(self.src(&o[3], &[0], Ty::U)?);
        } else if has_mipmaps(texture.dimension) {
            arguments.push(self.src(&o[1], &[3], Ty::U)?);
        }
        let call = format!("{name}.read({})", arguments.join(", "));
        let call = match texture.depth {
            true => format!("float4({call}, 0.0f, 0.0f, 1.0f)"),
            false => call,
        };
        let value = self.texel(&call, &o[2], &o[0]);
        let ty = if texture.depth { Ty::F } else { texture.ty };
        self.store(&o[0], &value, ty, ins.saturate)
    }

    fn lod(&mut self, ins: &Instruction) -> Result<(), String> {
        let o = &ins.operands;
        let texture = self.texture(&o[2])?;
        let name = Self::texture_name(&o[2]);
        let n = match texture.dimension {
            3 | 8 => 2,
            5 | 6 | 10 => 3,
            _ => return Err("lod only works on 2D, 3D and cube textures".into()),
        };
        let coordinates = self.src(&o[1], &(0..n).collect::<Vec<_>>(), Ty::F)?;
        let sampler = format!("smp{}", o[3].index(0));
        let value = format!(
            "float4({name}.calculate_clamped_lod({sampler}, {coordinates}), {name}.calculate_unclamped_lod({sampler}, {coordinates}), 0.0f, 0.0f)"
        );
        let value = self.texel(&value, &o[2], &o[0]);
        self.store(&o[0], &value, Ty::F, ins.saturate)
    }

    fn resinfo(&mut self, ins: &Instruction) -> Result<(), String> {
        let o = &ins.operands;
        let texture = self.texture(&o[2])?;
        let name = Self::texture_name(&o[2]);
        let mipmaps = o[2].file == File::Resource && has_mipmaps(texture.dimension);
        let lod = match mipmaps {
            true => self.src(&o[1], &[0], Ty::U)?,
            false => String::new(),
        };
        let width = format!("{name}.get_width({lod})");
        let height = format!("{name}.get_height({lod})");
        let levels = match mipmaps {
            true => format!("{name}.get_num_mip_levels()"),
            false => "1u".into(),
        };
        let array = format!("{name}.get_array_size()");
        let sizes = match texture.dimension {
            2 => format!("uint4({width}, 0u, 0u, {levels})"),
            7 => format!("uint4({width}, {array}, 0u, {levels})"),
            3 | 4 | 6 => format!("uint4({width}, {height}, 0u, {levels})"),
            8..=10 => format!("uint4({width}, {height}, {array}, {levels})"),
            5 => format!("uint4({width}, {height}, {name}.get_depth({lod}), {levels})"),
            _ => return Err("resinfo doesn't work on buffers".into()),
        };
        let (value, ty) = match ins.controls & 3 {
            1 => (
                "float4(select(float3(0.0f), 1.0f / float3(q.xyz), q.xyz != 0u), float(q.w))",
                Ty::F,
            ),
            2 => ("q", Ty::U),
            _ => ("float4(q)", Ty::F),
        };
        let value = self.texel(value, &o[2], &o[0]);
        self.line("{");
        self.indent += 1;
        self.line(format!("uint4 q = {sizes};"));
        self.store(&o[0], &value, ty, ins.saturate)?;
        self.indent -= 1;
        self.line("}");
        Ok(())
    }

    /// A raw or structured buffer: its name, its length in uints, and its
    /// structure stride.
    fn buffer_of(&self, o: &Operand) -> Result<(String, String, u32), String> {
        let slot = o.index(0);
        match o.file {
            File::GroupShared => {
                let (words, stride) = self
                    .shared
                    .get(&slot)
                    .copied()
                    .ok_or_else(|| format!("g{slot} isn't declared"))?;
                Ok((format!("g{slot}"), format!("{words}u"), stride))
            }
            File::Resource | File::Uav => {
                let buffer = self.texture(o)?;
                if buffer.kind == Kind::Typed {
                    return Err("this needs a raw or structured buffer".into());
                }
                let at = if o.file == File::Uav {
                    128 + slot
                } else {
                    slot
                };
                Ok((
                    Self::texture_name(o),
                    format!("(sizes[{at}] >> 2u)"),
                    buffer.stride,
                ))
            }
            file => Err(format!("{file:?} isn't a buffer")),
        }
    }

    /// The uint index that a raw byte address, or a structure index and
    /// byte offset, points to.
    fn address(
        &mut self,
        ins: &Instruction,
        at: usize,
        structured: bool,
        stride: u32,
    ) -> Result<String, String> {
        let o = &ins.operands;
        Ok(match structured {
            false => format!("({} >> 2u)", self.src(&o[at], &[0], Ty::U)?),
            true => format!(
                "(({} * {stride}u + {}) >> 2u)",
                self.src(&o[at], &[0], Ty::U)?,
                self.src(&o[at + 1], &[0], Ty::U)?
            ),
        })
    }

    fn bufinfo(&mut self, ins: &Instruction) -> Result<(), String> {
        let o = &ins.operands;
        let buffer = self.texture(&o[1])?;
        let value = match buffer.kind {
            Kind::Typed => {
                let skip = self.buffer_skip(&o[1])?.unwrap_or_else(|| "0u".into());
                format!("({}.get_width() - {skip})", Self::texture_name(&o[1]))
            }
            kind => {
                let at = if o[1].file == File::Uav { 128 } else { 0 } + o[1].index(0);
                match kind {
                    Kind::Structured => format!("sizes[{at}] / {}u", buffer.stride.max(1)),
                    _ => format!("sizes[{at}]"),
                }
            }
        };
        let n = self.written(&o[0]).len();
        self.store(&o[0], &splat(&value, Ty::U, n), Ty::U, false)
    }

    fn sample_count(&self, o: &Operand) -> String {
        match o.file {
            File::Resource => format!("{}.get_num_samples()", Self::texture_name(o)),
            _ => "1u".into(),
        }
    }

    fn sample_info(&mut self, ins: &Instruction) -> Result<(), String> {
        let o = &ins.operands;
        let count = self.sample_count(&o[1]);
        let (value, ty) = match ins.controls & 1 {
            1 => (format!("uint4({count}, 0u, 0u, 0u)"), Ty::U),
            _ => (format!("float4(float({count}), 0.0f, 0.0f, 0.0f)"), Ty::F),
        };
        let value = self.texel(&value, &o[1], &o[0]);
        self.store(&o[0], &value, ty, ins.saturate)
    }

    fn sample_pos(&mut self, ins: &Instruction) -> Result<(), String> {
        let o = &ins.operands;
        let count = self.sample_count(&o[1]);
        let index = self.src(&o[2], &[0], Ty::U)?;
        let value = format!("float4(d3d_sample_position({count}, {index}), 0.0f, 0.0f)");
        let value = self.texel(&value, &o[1], &o[0]);
        self.store(&o[0], &value, Ty::F, ins.saturate)
    }

    fn eval(&mut self, ins: &Instruction) -> Result<(), String> {
        let o = &ins.operands;
        let register = o[1].index(0);
        let method = match ins.opcode {
            op::EVAL_CENTROID => "interpolate_at_centroid()".to_string(),
            op::EVAL_SAMPLE_INDEX => {
                format!("interpolate_at_sample({})", self.src(&o[2], &[0], Ty::U)?)
            }
            _ => format!(
                "interpolate_at_offset(float2({}) / 16.0f + 0.5f)",
                self.src(&o[2], &[0, 1], Ty::I)?
            ),
        };
        let mut values = Vec::new();
        for c in o[1].select(&self.written(&o[0])) {
            let element = self
                .io
                .inputs
                .iter()
                .find(|e| e.register == register && e.system == 0 && e.mask & (1 << c) != 0);
            values.push(match element {
                Some(e) if signature_type(e.kind) == Ty::F => {
                    let first = mask_components(e.mask)[0];
                    let component = ['x', 'y', 'z', 'w'][c - first];
                    format!("in.f_{}.{method}.{component}", user_name(e))
                }
                Some(e) => format!("as_type<float>(in.f_{}.x)", user_name(e)),
                None => "0.0f".into(),
            });
        }
        let value = match values.len() {
            1 => values.remove(0),
            n => format!("float{n}({})", values.join(", ")),
        };
        self.store(&o[0], &value, Ty::F, ins.saturate)
    }

    fn load_buffer(&mut self, ins: &Instruction) -> Result<(), String> {
        let o = &ins.operands;
        let structured = ins.opcode == op::LD_STRUCTURED;
        let resource = &o[if structured { 3 } else { 2 }];
        let (name, length, stride) = self.buffer_of(resource)?;
        let address = self.address(ins, 1, structured, stride)?;
        let values: Vec<String> = resource
            .select(&self.written(&o[0]))
            .into_iter()
            .map(|k| format!("(a + {k}u < {length} ? {name}[a + {k}u] : 0u)"))
            .collect();
        let value = match values.len() {
            1 => values[0].clone(),
            n => format!("uint{n}({})", values.join(", ")),
        };
        self.line("{");
        self.indent += 1;
        self.line(format!("uint a = {address};"));
        self.store(&o[0], &value, Ty::U, false)?;
        self.indent -= 1;
        self.line("}");
        Ok(())
    }

    fn store_buffer(&mut self, ins: &Instruction) -> Result<(), String> {
        let o = &ins.operands;
        let structured = ins.opcode == op::STORE_STRUCTURED;
        let (name, length, stride) = self.buffer_of(&o[0])?;
        let address = self.address(ins, 1, structured, stride)?;
        let components = mask_components(o[0].mask);
        let n = components.len();
        let value = self.src(o.last().unwrap(), &components, Ty::U)?;
        self.line("{");
        self.indent += 1;
        self.line(format!("uint a = {address};"));
        self.line(format!("{} q = {value};", type_name(Ty::U, n)));
        for (i, c) in components.iter().enumerate() {
            let part = match n {
                1 => "q".to_string(),
                _ => format!("q.{}", ['x', 'y', 'z', 'w'][i]),
            };
            self.line(format!(
                "if (a + {c}u < {length}) {name}[a + {c}u] = {part};"
            ));
        }
        self.indent -= 1;
        self.line("}");
        Ok(())
    }

    /// Coordinates and array index in `target`, a typed UAV, from the
    /// address operand `o`, as Metal's arguments.
    fn uav_coordinates(&mut self, target: &Operand, o: &Operand) -> Result<String, String> {
        let uav = self.texture(target)?;
        let (mut coordinates, array) = self.coordinates(uav.dimension, o, Ty::U)?;
        if let Some(skip) = self.buffer_skip(target)? {
            let name = Self::texture_name(target);
            coordinates = format!("d3d_buffer_index({coordinates}, {skip}, {name}.get_width())");
        }
        Ok(match array {
            Some(array) => format!("{coordinates}, {array}"),
            None => coordinates,
        })
    }

    fn load_uav(&mut self, ins: &Instruction) -> Result<(), String> {
        let o = &ins.operands;
        let uav = self.texture(&o[2])?;
        let coordinates = self.uav_coordinates(&o[2], &o[1])?;
        let call = format!("{}.read({coordinates})", Self::texture_name(&o[2]));
        let value = self.texel(&call, &o[2], &o[0]);
        self.store(&o[0], &value, uav.ty, false)
    }

    fn store_uav(&mut self, ins: &Instruction) -> Result<(), String> {
        let o = &ins.operands;
        let uav = self.texture(&o[0])?;
        let coordinates = self.uav_coordinates(&o[0], &o[1])?;
        let value = self.src(&o[2], &[0, 1, 2, 3], uav.ty)?;
        self.line(format!(
            "{}.write({value}, {coordinates});",
            Self::texture_name(&o[0])
        ));
        Ok(())
    }

    fn atomic(&mut self, ins: &Instruction) -> Result<(), String> {
        use op::*;
        let o = &ins.operands;
        if matches!(ins.opcode, IMM_ATOMIC_ALLOC | IMM_ATOMIC_CONSUME) {
            let counter = format!("c{}", o[1].index(0));
            if !self.uavs.get(&o[1].index(0)).is_some_and(|u| u.counter) {
                return Err(format!("u{} has no counter", o[1].index(0)));
            }
            let value = match ins.opcode {
                IMM_ATOMIC_ALLOC => {
                    format!("atomic_fetch_add_explicit({counter}, 1u, memory_order_relaxed)")
                }
                _ => format!("atomic_fetch_sub_explicit({counter}, 1u, memory_order_relaxed) - 1u"),
            };
            let n = self.written(&o[0]).len();
            return self.store(&o[0], &splat(&value, Ty::U, n), Ty::U, false);
        }
        let returns = ins.opcode >= IMM_ATOMIC_ALLOC;
        let (at, address_at) = if returns { (1, 2) } else { (0, 1) };
        let (operation, signed) = match ins.opcode {
            ATOMIC_AND | IMM_ATOMIC_AND => ("and", false),
            ATOMIC_OR | IMM_ATOMIC_OR => ("or", false),
            ATOMIC_XOR | IMM_ATOMIC_XOR => ("xor", false),
            ATOMIC_IADD | IMM_ATOMIC_IADD => ("add", false),
            ATOMIC_IMAX | IMM_ATOMIC_IMAX => ("max", true),
            ATOMIC_IMIN | IMM_ATOMIC_IMIN => ("min", true),
            ATOMIC_UMAX | IMM_ATOMIC_UMAX => ("max", false),
            ATOMIC_UMIN | IMM_ATOMIC_UMIN => ("min", false),
            IMM_ATOMIC_EXCH => ("exchange", false),
            _ => ("compare", false),
        };
        let ty = if signed { Ty::I } else { Ty::U };
        let target = &o[at];
        let values: Vec<String> = o[address_at + 1..]
            .iter()
            .map(|v| self.src(v, &[0], ty))
            .collect::<Result<_, _>>()?;
        self.line("{");
        self.indent += 1;
        self.line("uint q = 0u;");
        let typed = target.file == File::Uav && self.texture(target)?.kind == Kind::Typed;
        if typed {
            // Texture atomics need Metal Shading Language 3.1.
            let uav = self.texture(target)?;
            let coordinates = self.uav_coordinates(target, &o[address_at])?;
            let name = Self::texture_name(target);
            let call = match operation {
                "exchange" => format!("{name}.atomic_exchange({coordinates}, {})", values[0]),
                "compare" => {
                    // Metal's exchange can fail when the value matches, so
                    // try again until it differs.
                    let vector = type_name(uav.ty, 4);
                    let scalar = type_name(uav.ty, 1);
                    self.line(format!(
                        "{scalar} c = {}; {vector} e = {vector}(c);",
                        values[0]
                    ));
                    self.line(format!(
                        "while (!{name}.atomic_compare_exchange_weak({coordinates}, &e, {}) && e.x == c) {{}}",
                        values[1]
                    ));
                    "e".into()
                }
                _ => format!(
                    "{name}.atomic_fetch_{operation}({coordinates}, {})",
                    values[0]
                ),
            };
            self.line(format!(
                "q = {};",
                cast_to_bits(uav.ty, 1, &format!("{call}.x"))
            ));
        } else {
            let structured = match target.file {
                File::GroupShared => self.shared.get(&target.index(0)).is_some_and(|s| s.1 != 0),
                _ => self.texture(target)?.kind == Kind::Structured,
            };
            let (name, length, stride) = self.buffer_of(target)?;
            // An atomic's address is one operand: the byte, or for
            // structured buffers the structure in x and the byte in y.
            let address = match structured {
                false => format!("({} >> 2u)", self.src(&o[address_at], &[0], Ty::U)?),
                true => format!(
                    "(({} * {stride}u + {}) >> 2u)",
                    self.src(&o[address_at], &[0], Ty::U)?,
                    self.src(&o[address_at], &[1], Ty::U)?
                ),
            };
            let space = if target.file == File::GroupShared {
                "threadgroup"
            } else {
                "device"
            };
            let atomic = if signed { "atomic_int" } else { "atomic_uint" };
            let pointer = format!("({space} {atomic}*)&{name}[a]");
            self.line(format!("uint a = {address};"));
            let order = "memory_order_relaxed";
            match operation {
                "compare" => {
                    self.line(format!("if (a < {length}) {{"));
                    self.line(format!("    uint c = {}, e = c;", values[0]));
                    self.line(format!(
                        "    while (!atomic_compare_exchange_weak_explicit({pointer}, &e, {}, {order}, {order}) && e == c) {{}}",
                        values[1]
                    ));
                    self.line("    q = e;");
                    self.line("}");
                }
                "exchange" => self.line(format!(
                    "if (a < {length}) q = atomic_exchange_explicit({pointer}, {}, {order});",
                    values[0]
                )),
                _ => {
                    let call = format!(
                        "atomic_fetch_{operation}_explicit({pointer}, {}, {order})",
                        values[0]
                    );
                    self.line(format!(
                        "if (a < {length}) q = {};",
                        cast_to_bits(ty, 1, &call)
                    ));
                }
            }
        }
        if returns {
            let n = self.written(&o[0]).len();
            self.store(&o[0], &splat("q", Ty::U, n), Ty::U, false)?;
        }
        self.indent -= 1;
        self.line("}");
        Ok(())
    }
}
