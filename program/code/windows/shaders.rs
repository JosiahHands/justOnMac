//! Translates Direct3D 11 shaders (DXBC, shader model 4 and 5) into Metal
//! Shading Language, which macOS compiles. See mod.rs for the shared contract.
//!
//! This is the agreed interface between this file and d3d11.rs. Its builder
//! may add to it, but d3d11.rs relies on what's here.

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
/// is Metal buffer `VERTEX_BUFFERS + N`.
pub const CONSTANT_BUFFERS: u32 = 0;
pub const VERTEX_BUFFERS: u32 = 16;
pub const UAVS: u32 = 64;

// Vertex shader input register `vN` is Metal `[[attribute(N)]]`, so d3d11.rs
// matches the game's input layout to `inputs` by semantic. Values passed
// between stages are named by semantic, as `[[user(TEXCOORD3)]]`, because
// Direct3D matches them by semantic, not by register.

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
    pub inputs: Vec<Signature>,
    pub outputs: Vec<Signature>,
    /// Compute shaders' thread group size.
    pub threads: [u32; 3],
}

/// Translates a DXBC shader, as the game gives it to `CreateVertexShader` and
/// the others. Returns why if it can't.
pub fn translate(dxbc: &[u8]) -> Result<Translated, String> {
    let _ = dxbc;
    Err("shaders aren't translated yet".into())
}
