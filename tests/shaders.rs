//! Tests for windows/shaders.rs. They translate every shader that comes with
//! Just Cause 3 and check that Metal compiles each one, then run a few
//! shaders made here to check that the translations compute the right
//! values. They only read the game's files. Set JUSTONMAC_GAME to the game's
//! folder if it isn't in Steam's usual place, and JUSTONMAC_SHADER_DUMP to a
//! folder to save every translation there.
//!
//! Run them with the Intel target, which the translator is built for:
//! `cargo test --target x86_64-apple-darwin --test shaders`.

#![cfg(target_arch = "x86_64")]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::ptr::null_mut;
use std::sync::Mutex;
use std::{env, fs, thread};

use just_on_mac::objc::{self, Id, autoreleasepool, class, error_text};
use just_on_mac::send;
use just_on_mac::windows::d3d11;
use just_on_mac::windows::shaders::{self, Buffer, Stage, StageParams, Translated};

#[link(name = "Metal", kind = "framework")]
unsafe extern "C" {
    fn MTLCreateSystemDefaultDevice() -> Id;
}

/// The Metal device, which is safe to use from any thread.
struct Device(Id);
unsafe impl Send for Device {}
unsafe impl Sync for Device {}

fn device() -> Device {
    let device = unsafe { MTLCreateSystemDefaultDevice() };
    assert!(!device.is_null(), "this Mac has no Metal device");
    Device(device)
}

thread_local! {
    /// Makes [`compile`] on this thread use Metal's safe math, which fuses
    /// multiplies and adds where fast math happens not to.
    static SAFE_MATH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Compiles the translation and finds each of its functions, the way
/// d3d11.rs will. Kernels also get a pipeline, which checks their limits.
/// Returns the library, which the caller releases.
fn compile(device: &Device, translated: &Translated) -> Result<Id, String> {
    autoreleasepool(|| unsafe {
        let options = d3d11::compile_options();
        if SAFE_MATH.get() {
            send!(options, "setMathMode:", 0u64 => u64; ());
        }
        let mut error: Id = null_mut();
        let library = send!(device.0, "newLibraryWithSource:options:error:",
            objc::string(&translated.msl) => Id, options => Id, &mut error => *mut Id);
        send!(options, "release"; ());
        if library.is_null() {
            return Err(error_text(error));
        }
        let mut entries = vec![&translated.entry];
        entries.extend(&translated.buffer_entry);
        entries.extend(&translated.draw_entry);
        for entry in entries {
            let function = send!(library, "newFunctionWithName:", objc::string(entry) => Id);
            if function.is_null() {
                send!(library, "release"; ());
                return Err(format!("the library has no {entry}"));
            }
            let kernel = matches!(
                translated.stage,
                Stage::Compute | Stage::Hull | Stage::Geometry
            ) && *entry == translated.entry;
            if kernel {
                let mut error: Id = null_mut();
                let pipeline = send!(device.0, "newComputePipelineStateWithFunction:error:",
                    function => Id, &mut error => *mut Id);
                if pipeline.is_null() {
                    send!(function, "release"; ());
                    send!(library, "release"; ());
                    return Err(format!("no pipeline: {}", error_text(error)));
                }
                send!(pipeline, "release"; ());
            }
            send!(function, "release"; ());
        }
        Ok(library)
    })
}

fn game_folder() -> PathBuf {
    match env::var_os("JUSTONMAC_GAME") {
        Some(folder) => PathBuf::from(folder),
        None => PathBuf::from(env::var_os("HOME").unwrap())
            .join("Library/Application Support/Steam/steamapps/common/Just Cause 3"),
    }
}

/// Every DXBC shader inside `data`: each starts with "DXBC", and has its
/// size 24 bytes in.
fn find_shaders(data: &[u8]) -> Vec<&[u8]> {
    let mut shaders = Vec::new();
    let mut at = 0;
    while let Some(found) = data[at..].windows(4).position(|w| w == b"DXBC") {
        let start = at + found;
        let word = |offset: usize| {
            data.get(start + offset..start + offset + 4)
                .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
        };
        match (word(24), word(28)) {
            (Some(size), Some(chunks))
                if size > 32 && start + size <= data.len() && (1..32).contains(&chunks) =>
            {
                shaders.push(&data[start..start + size]);
                at = start + size;
            }
            _ => at = start + 4,
        }
    }
    shaders
}

/// The shaders inside the game's files, each with where it was found, or
/// `None` if the game isn't on this Mac.
fn game_shaders() -> Option<Vec<(Vec<u8>, String)>> {
    let folder = game_folder();
    let mut files: Vec<PathBuf> = fs::read_dir(&folder)
        .map(|entries| entries.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    files.retain(|path| {
        let name = path.file_name().unwrap().to_string_lossy();
        name.ends_with(".shader_bundle") || name == "d3dx11_43.dll"
    });
    files.sort();
    if files.is_empty() {
        eprintln!("Skipped: Just Cause 3 isn't in {}", folder.display());
        return None;
    }
    assert!(
        files.iter().any(|f| f.ends_with("d3dx11_43.dll")),
        "the game has no d3dx11_43.dll"
    );
    // The bundles share most of their shaders.
    let mut unique: BTreeMap<Vec<u8>, String> = BTreeMap::new();
    for file in &files {
        let data = fs::read(file).unwrap();
        let found = find_shaders(&data);
        let name = file.file_name().unwrap().to_string_lossy().into_owned();
        eprintln!("{name}: {} shaders", found.len());
        for (number, shader) in found.into_iter().enumerate() {
            unique
                .entry(shader.to_vec())
                .or_insert(format!("{name} #{number}"));
        }
    }
    let shaders: Vec<(Vec<u8>, String)> = unique.into_iter().collect();
    assert!(shaders.len() > 1000, "found only {} shaders", shaders.len());
    Some(shaders)
}

/// Runs `work` on each item on all the Mac's cores, and returns the
/// results in order.
fn parallel<T: Sync, R: Send>(items: &[T], work: impl Fn(usize, &T) -> R + Sync) -> Vec<R> {
    let next = Mutex::new(0);
    let results = Mutex::new(BTreeMap::new());
    let workers = thread::available_parallelism().map_or(4, |n| n.get());
    thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let at = {
                        let mut next = next.lock().unwrap();
                        *next += 1;
                        *next - 1
                    };
                    let Some(item) = items.get(at) else {
                        break;
                    };
                    let result = work(at, item);
                    results.lock().unwrap().insert(at, result);
                }
            });
        }
    });
    results.into_inner().unwrap().into_values().collect()
}

/// A compiled translation.
struct Compiled {
    name: String,
    translated: Translated,
    library: Library,
}

struct Library(Id);
unsafe impl Send for Library {}
unsafe impl Sync for Library {}
impl Drop for Library {
    fn drop(&mut self) {
        unsafe { send!(self.0, "release"; ()) }
    }
}

#[test]
fn every_game_shader_compiles_and_links() {
    let Some(shaders) = game_shaders() else {
        return;
    };
    let device = device();
    let results = parallel(&shaders, |at, (shader, name)| {
        let translated = shaders::translate(shader).map_err(|error| format!("{name}: {error}"))?;
        if let Some(folder) = env::var_os("JUSTONMAC_SHADER_DUMP") {
            let stage = format!("{:?}", translated.stage);
            let path = PathBuf::from(folder).join(format!("{stage}-{at}.metal"));
            fs::write(path, &translated.msl).unwrap();
        }
        let library = compile(&device, &translated)
            .map_err(|error| format!("{name}: {error}\n{}", numbered(&translated.msl)))?;
        Ok(Compiled {
            name: name.clone(),
            translated,
            library: Library(library),
        })
    });
    let mut failures = Vec::new();
    let mut compiled = Vec::new();
    let mut stages = BTreeMap::new();
    for result in results {
        match result {
            Ok(shader) => {
                *stages
                    .entry(format!("{:?}", shader.translated.stage))
                    .or_insert(0) += 1;
                compiled.push(shader);
            }
            Err(error) => failures.push(error),
        }
    }
    eprintln!("Compiled: {stages:?}");
    report(&failures, shaders.len());

    // Each vertex function makes a pipeline by itself, and each pixel shader
    // makes one with a vertex shader whose outputs it reads.
    let vertex_shaders: Vec<(&Compiled, &String)> = compiled
        .iter()
        .filter_map(|c| match c.translated.stage {
            Stage::Vertex | Stage::Domain => Some((c, &c.translated.entry)),
            Stage::Geometry => Some((c, c.translated.draw_entry.as_ref().unwrap())),
            _ => None,
        })
        .collect();
    let unpaired = Mutex::new(0);
    let failures: Vec<String> = parallel(&compiled, |_, shader| {
        let translated = &shader.translated;
        let result = match translated.stage {
            Stage::Vertex => render_pipeline(&device, Some((shader, &translated.entry)), None)
                .and_then(|()| {
                    let entry = translated.buffer_entry.as_ref().unwrap();
                    render_pipeline(&device, Some((shader, entry)), None)
                }),
            Stage::Domain => render_pipeline(&device, Some((shader, &translated.entry)), None),
            Stage::Geometry => {
                let entry = translated.draw_entry.as_ref().unwrap();
                render_pipeline(&device, Some((shader, entry)), None)
            }
            Stage::Pixel => {
                let inputs = user_fields(&translated.msl, "PixelIn");
                let partner = vertex_shaders.iter().find(|(vertex, _)| {
                    let outputs = user_fields(&vertex.translated.msl, "VertexOut");
                    inputs
                        .iter()
                        .all(|(name, ty)| outputs.get(name) == Some(ty))
                });
                match partner {
                    Some(&(vertex, entry)) => {
                        render_pipeline(&device, Some((vertex, entry)), Some(shader))
                    }
                    None => {
                        eprintln!("{} reads what no shader writes: {inputs:?}", shader.name);
                        *unpaired.lock().unwrap() += 1;
                        render_pipeline(&device, None, Some(shader))
                    }
                }
            }
            _ => Ok(()),
        };
        result
            .err()
            .map(|error| format!("{}: {error}", shader.name))
    })
    .into_iter()
    .flatten()
    .collect();
    eprintln!(
        "Pixel shaders without a vertex shader to link with: {}",
        unpaired.into_inner().unwrap()
    );
    report(&failures, compiled.len());
}

fn report(failures: &[String], total: usize) {
    for failure in failures.iter().take(5) {
        eprintln!("{failure}\n");
    }
    assert!(
        failures.is_empty(),
        "{} of {total} shaders failed",
        failures.len()
    );
}

/// The user-defined fields of a struct in a translation, by name, with
/// their types.
fn user_fields(msl: &str, name: &str) -> BTreeMap<String, String> {
    let Some(start) = msl.find(&format!("struct {name} {{")) else {
        return BTreeMap::new();
    };
    let body = &msl[start..];
    let body = &body[..body.find("};").unwrap()];
    body.lines()
        .filter_map(|line| {
            let line = line.trim();
            let name = line.split("[[user(").nth(1)?.split(')').next()?;
            let ty = line.split(' ').next()?;
            Some((name.to_string(), ty.to_string()))
        })
        .collect()
}

/// The types of a struct's fields that have `attribute`, such as
/// `[[color(0)]]`, by their number.
fn numbered_fields(msl: &str, name: &str, attribute: &str) -> BTreeMap<usize, String> {
    let Some(start) = msl.find(&format!("struct {name} {{")) else {
        return BTreeMap::new();
    };
    let body = &msl[start..];
    let body = &body[..body.find("};").unwrap()];
    body.lines()
        .filter_map(|line| {
            let line = line.trim();
            let number = line
                .split(&format!("[[{attribute}("))
                .nth(1)?
                .split(')')
                .next()?;
            let ty = line.split(' ').next()?;
            Some((number.parse().ok()?, ty.to_string()))
        })
        .collect()
}

/// Makes a render pipeline, the way d3d11.rs will, so Metal checks that
/// the functions fit together.
fn render_pipeline(
    device: &Device,
    vertex: Option<(&Compiled, &String)>,
    pixel: Option<&Compiled>,
) -> Result<(), String> {
    autoreleasepool(|| unsafe {
        let descriptor = send!(send!(class("MTLRenderPipelineDescriptor"), "alloc"), "init");
        let function = |library: &Library, entry: &str| send!(library.0, "newFunctionWithName:", objc::string(entry) => Id);
        let mut functions = Vec::new();
        // A pixel shader without a partner gets a vertex shader made here.
        let fallback;
        let (vertex_library, entry, msl, translated) = match vertex {
            Some((shader, entry)) => (
                &shader.library,
                entry.as_str(),
                &shader.translated.msl,
                Some(&shader.translated),
            ),
            None => {
                let pixel = pixel.unwrap();
                let inputs = user_fields(&pixel.translated.msl, "PixelIn");
                let mut msl = String::from(
                    "#include <metal_stdlib>\nusing namespace metal;\nstruct VertexOut {\n    float4 position [[position]];\n",
                );
                for (name, ty) in &inputs {
                    msl += &format!("    {ty} f_{name} [[user({name})]];\n");
                }
                msl += "};\nvertex VertexOut d3d_main() { return VertexOut{}; }\n";
                let options = d3d11::compile_options();
                let mut error: Id = null_mut();
                let library = send!(device.0, "newLibraryWithSource:options:error:",
                    objc::string(&msl) => Id, options => Id, &mut error => *mut Id);
                send!(options, "release"; ());
                if library.is_null() {
                    return Err(error_text(error));
                }
                fallback = (Library(library), msl);
                (&fallback.0, "d3d_main", &fallback.1, None)
            }
        };
        let vertex_function = function(vertex_library, entry);
        functions.push(vertex_function);
        send!(descriptor, "setVertexFunction:", vertex_function => Id; ());
        let to_buffer = translated.is_some_and(|t| t.buffer_entry.as_deref() == Some(entry));
        if to_buffer {
            send!(descriptor, "setRasterizationEnabled:", false => bool; ());
        }
        // The vertex shader's inputs, all from one buffer.
        let attributes = numbered_fields(msl, "VertexIn", "attribute");
        if !attributes.is_empty() {
            let layout = send!(descriptor, "vertexDescriptor");
            for (&number, ty) in &attributes {
                let attribute = send!(send!(layout, "attributes"), "objectAtIndexedSubscript:", number => usize);
                let format: usize = match ty.as_str() {
                    "int4" => 35,
                    "uint4" => 39,
                    _ => 31,
                };
                send!(attribute, "setFormat:", format => usize; ());
                send!(attribute, "setOffset:", 0usize => usize; ());
                send!(attribute, "setBufferIndex:", shaders::VERTEX_BUFFERS as usize => usize; ());
            }
            let buffer = send!(send!(layout, "layouts"), "objectAtIndexedSubscript:", shaders::VERTEX_BUFFERS as usize => usize);
            send!(buffer, "setStride:", 16usize => usize; ());
        }
        if let Some(t) = translated {
            if let Some(tessellation) = &t.tessellation {
                let partitioning: usize = match tessellation.partitioning {
                    2 => 0,
                    3 => 2,
                    4 => 3,
                    _ => 1,
                };
                send!(descriptor, "setTessellationPartitionMode:", partitioning => usize; ());
                send!(descriptor, "setMaxTessellationFactor:", 16usize => usize; ());
                send!(descriptor, "setTessellationFactorStepFunction:", 1usize => usize; ());
            }
            // Layered rendering needs to know what's drawn.
            let topology: usize = match &t.geometry {
                Some(geometry) => geometry.output_primitive as usize,
                None => 3,
            };
            send!(descriptor, "setInputPrimitiveTopology:", topology => usize; ());
        }
        if let Some(pixel) = pixel {
            let fragment = function(&pixel.library, &pixel.translated.entry);
            functions.push(fragment);
            send!(descriptor, "setFragmentFunction:", fragment => Id; ());
            for (number, ty) in numbered_fields(&pixel.translated.msl, "PixelOut", "color") {
                let format: usize = match ty.as_str() {
                    "int4" => 124,
                    "uint4" => 123,
                    _ => 115,
                };
                let attachment = send!(send!(descriptor, "colorAttachments"), "objectAtIndexedSubscript:", number => usize);
                send!(attachment, "setPixelFormat:", format => usize; ());
            }
            let msl = &pixel.translated.msl;
            if msl.contains("[[stencil]]") {
                send!(descriptor, "setDepthAttachmentPixelFormat:", 260usize => usize; ());
                send!(descriptor, "setStencilAttachmentPixelFormat:", 260usize => usize; ());
            } else if msl.contains("[[depth(") {
                send!(descriptor, "setDepthAttachmentPixelFormat:", 252usize => usize; ());
            }
            let outputs = pixel.translated.outputs.len();
            let colors = numbered_fields(msl, "PixelOut", "color").len();
            if colors != outputs {
                return Err(format!("{outputs} outputs but {colors} colors"));
            }
        }
        let mut error: Id = null_mut();
        let pipeline = send!(device.0, "newRenderPipelineStateWithDescriptor:error:",
            descriptor => Id, &mut error => *mut Id);
        for function in functions {
            send!(function, "release"; ());
        }
        send!(descriptor, "release"; ());
        if pipeline.is_null() {
            return Err(error_text(error));
        }
        send!(pipeline, "release"; ());
        Ok(())
    })
}

fn numbered(text: &str) -> String {
    text.lines()
        .enumerate()
        .map(|(n, line)| format!("{:4} {line}\n", n + 1))
        .collect()
}

// ---- Running shaders ----
// These build small DXBC programs token by token, run them on the GPU, and
// compare what they wrote with what Direct3D gives.

const TEMP: u32 = 0;
const IMMEDIATE: u32 = 4;
const INDEXABLE: u32 = 3;
const ICB: u32 = 9;
const UAV: u32 = 30;
const SHARED: u32 = 31;

fn swizzle_bits(swizzle: &str) -> u32 {
    swizzle
        .bytes()
        .enumerate()
        .map(|(i, c)| (b"xyzw".iter().position(|&x| x == c).unwrap() as u32) << (2 * i))
        .sum()
}

/// A destination register, such as `r1.xy`.
fn dst(file: u32, index: u32, mask: &str) -> Vec<u32> {
    let mask: u32 = mask
        .bytes()
        .map(|c| 1 << b"xyzw".iter().position(|&x| x == c).unwrap())
        .sum();
    vec![2 | (mask << 4) | (file << 12) | (1 << 20), index]
}

/// A source register with a swizzle, such as `r1.xyxx`.
fn src(file: u32, index: u32, swizzle: &str) -> Vec<u32> {
    vec![
        2 | (1 << 2) | (swizzle_bits(swizzle) << 4) | (file << 12) | (1 << 20),
        index,
    ]
}

/// One component of a register, such as `r1.x`.
fn one(file: u32, index: u32, component: &str) -> Vec<u32> {
    vec![
        2 | (2 << 2) | (swizzle_bits(component) << 4) | (file << 12) | (1 << 20),
        index,
    ]
}

/// `l(value)`.
fn imm(value: u32) -> Vec<u32> {
    vec![1 | (IMMEDIATE << 12), value]
}

fn imm4(values: [u32; 4]) -> Vec<u32> {
    let mut tokens = vec![2 | (IMMEDIATE << 12)];
    tokens.extend(values);
    tokens
}

/// An instruction: its opcode token, with extra bits, and its operands.
fn ins(opcode: u32, operands: &[Vec<u32>]) -> Vec<u32> {
    let mut tokens = vec![0];
    for operand in operands {
        tokens.extend(operand);
    }
    tokens[0] = opcode | ((tokens.len() as u32) << 24);
    tokens
}

/// A signature element: semantic, index, system value, component type
/// (1 uint, 2 int, 3 float), register and mask.
type Element = (&'static str, u32, u32, u32, u32, u8);

fn signature(elements: &[Element]) -> Vec<u8> {
    let mut words = vec![elements.len() as u32, 8];
    let mut names = Vec::new();
    let table = 8 + 24 * elements.len();
    for &(name, index, system, kind, register, mask) in elements {
        words.extend([(table + names.len()) as u32, index, system, kind, register]);
        words.push(mask as u32 | (mask as u32) << 8);
        names.extend(name.bytes());
        names.push(0);
    }
    let mut bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    bytes.extend(names);
    bytes
}

/// A DXBC file for shader `kind` (0 pixel, 1 vertex, 5 compute).
fn container(kind: u32, program: &[Vec<u32>]) -> Vec<u8> {
    container_with(kind, &[], &[], program)
}

fn container_with(
    kind: u32,
    inputs: &[Element],
    outputs: &[Element],
    program: &[Vec<u32>],
) -> Vec<u8> {
    container_with_patch(kind, inputs, outputs, &[], program)
}

/// Also with a hull shader's patch constant signature.
fn container_with_patch(
    kind: u32,
    inputs: &[Element],
    outputs: &[Element],
    patch: &[Element],
    program: &[Vec<u32>],
) -> Vec<u8> {
    let mut code: Vec<u32> = vec![(kind << 16) | 0x50, 0];
    for instruction in program {
        code.extend(instruction);
    }
    code[1] = code.len() as u32;
    let chunks: Vec<(&[u8; 4], Vec<u8>)> = vec![
        (b"ISGN", signature(inputs)),
        (b"OSGN", signature(outputs)),
        (b"PCSG", signature(patch)),
        (b"SHEX", code.iter().flat_map(|w| w.to_le_bytes()).collect()),
    ];
    let header = 32 + 4 * chunks.len();
    let mut offsets = Vec::new();
    let mut body = Vec::new();
    for (tag, data) in &chunks {
        offsets.push((header + body.len()) as u32);
        body.extend(*tag);
        body.extend((data.len() as u32).to_le_bytes());
        body.extend(data);
    }
    let mut file = b"DXBC".to_vec();
    file.extend([0; 16]);
    file.extend(1u32.to_le_bytes());
    file.extend(((header + body.len()) as u32).to_le_bytes());
    file.extend((chunks.len() as u32).to_le_bytes());
    for offset in offsets {
        file.extend(offset.to_le_bytes());
    }
    file.extend(body);
    file
}

#[repr(C)]
struct Size(usize, usize, usize);

/// Runs a kernel over a grid of `grid` threads, with the buffers it lists
/// filled from `buffers`, and returns what each holds afterwards.
fn run_kernel(
    dxbc: &[u8],
    grid: [usize; 3],
    buffers: &[(Buffer, Vec<u32>)],
) -> BTreeMap<Buffer, Vec<u32>> {
    run_kernel_with_textures(dxbc, grid, buffers, &[]).0
}

/// Also with R32Uint typed buffers at the texture slots `textures` lists,
/// and returns what they hold afterwards too.
fn run_kernel_with_textures(
    dxbc: &[u8],
    grid: [usize; 3],
    buffers: &[(Buffer, Vec<u32>)],
    textures: &[(u32, Vec<u32>)],
) -> (BTreeMap<Buffer, Vec<u32>>, Vec<Vec<u32>>) {
    let translated = shaders::translate(dxbc).unwrap();
    if env::var_os("JUSTONMAC_SHOW_MSL").is_some() {
        eprintln!("{}", numbered(&translated.msl));
    }
    let device = device();
    let library = compile(&device, &translated)
        .unwrap_or_else(|error| panic!("{error}\n{}", numbered(&translated.msl)));
    autoreleasepool(|| unsafe {
        let function =
            send!(library, "newFunctionWithName:", objc::string(&translated.entry) => Id);
        let mut error: Id = null_mut();
        let pipeline = send!(device.0, "newComputePipelineStateWithFunction:error:",
            function => Id, &mut error => *mut Id);
        assert!(!pipeline.is_null(), "{}", error_text(error));
        let queue = send!(device.0, "newCommandQueue");
        let commands = send!(queue, "commandBuffer");
        let encoder = send!(commands, "computeCommandEncoder");
        send!(encoder, "setComputePipelineState:", pipeline => Id; ());
        let mut made = Vec::new();
        for (kind, slot) in &translated.buffers {
            let data = buffers
                .iter()
                .find(|(b, _)| b == kind)
                .map(|(_, data)| data.clone())
                .unwrap_or_else(|| vec![0; 4]);
            let length = data.len() * 4;
            let buffer = send!(device.0, "newBufferWithBytes:length:options:",
                data.as_ptr() => *const u32, length => usize, 0usize => usize);
            send!(encoder, "setBuffer:offset:atIndex:", buffer => Id, 0usize => usize, *slot as usize => usize; ());
            made.push((*kind, buffer, data.len()));
        }
        let mut typed = Vec::new();
        for (slot, data) in textures {
            const R32_UINT: usize = 53;
            let length = data.len() * 4;
            let buffer = send!(device.0, "newBufferWithBytes:length:options:",
                data.as_ptr() => *const u32, length => usize, 0usize => usize);
            let descriptor = send!(class("MTLTextureDescriptor"), "textureBufferDescriptorWithPixelFormat:width:resourceOptions:usage:",
                R32_UINT => usize, data.len() => usize, 0usize => usize, 3usize => usize);
            let alignment = send!(device.0, "minimumLinearTextureAlignmentForPixelFormat:", R32_UINT => usize; usize);
            let texture = send!(buffer, "newTextureWithDescriptor:offset:bytesPerRow:",
                descriptor => Id, 0usize => usize, length.next_multiple_of(alignment) => usize);
            assert!(!texture.is_null());
            send!(encoder, "setTexture:atIndex:", texture => Id, *slot as usize => usize; ());
            typed.push((buffer, texture, data.len()));
        }
        let [x, y, z] = translated.threads.map(|n| n as usize);
        let grid = Size(grid[0], grid[1], grid[2]);
        send!(encoder, "dispatchThreads:threadsPerThreadgroup:", grid => Size, Size(x, y, z) => Size; ());
        send!(encoder, "endEncoding"; ());
        send!(commands, "commit"; ());
        send!(commands, "waitUntilCompleted"; ());
        let mut results = BTreeMap::new();
        for (kind, buffer, length) in made {
            let contents = send!(buffer, "contents"; *const u32);
            results.insert(kind, std::slice::from_raw_parts(contents, length).to_vec());
            send!(buffer, "release"; ());
        }
        let mut contents = Vec::new();
        for (buffer, texture, length) in typed {
            let data = send!(buffer, "contents"; *const u32);
            contents.push(std::slice::from_raw_parts(data, length).to_vec());
            send!(texture, "release"; ());
            send!(buffer, "release"; ());
        }
        for object in [queue, pipeline, function, library] {
            send!(object, "release"; ());
        }
        (results, contents)
    })
}

/// Runs a compute shader once with UAV u0 as a raw buffer of `length`
/// bytes, all zero to start, and returns what it holds afterwards.
fn run_compute(dxbc: &[u8], length: usize) -> Vec<u32> {
    let mut sizes = vec![0; 256];
    sizes[128] = length as u32;
    let buffers = [
        (Buffer::Uav(0), vec![0; length / 4]),
        (Buffer::Sizes, sizes),
    ];
    run_kernel(dxbc, [1, 1, 1], &buffers)
        .remove(&Buffer::Uav(0))
        .unwrap()
}

#[test]
fn instructions_compute_what_direct3d_does() {
    // Opcodes, from d3d11TokenizedProgramFormat.hpp.
    const NONZERO: u32 = 1 << 18;
    let program = vec![
        ins(157, &[vec![UAV << 12 | 1 << 20, 0]]), // dcl_uav_raw u0
        vec![104 | 2 << 24, 10],                   // dcl_temps 10
        vec![105 | 4 << 24, 0, 4, 4],              // dcl_indexable_temp x0[4], 4
        ins(159, &[vec![SHARED << 12 | 1 << 20, 0], vec![16]]), // dcl_tgsm_raw g0, 16
        vec![155 | 4 << 24, 1, 1, 1],              // dcl_thread_group 1, 1, 1
        // An immediate constant buffer.
        vec![53 | 3 << 11, 10, 11, 12, 13, 14, 21, 22, 23, 24],
        // udiv: dividing by 0 gives all bits set.
        ins(78, &[dst(TEMP, 0, "x"), dst(TEMP, 0, "y"), imm(7), imm(0)]),
        ins(78, &[dst(TEMP, 0, "z"), dst(TEMP, 0, "w"), imm(17), imm(5)]),
        // Bit fields.
        ins(138, &[dst(TEMP, 1, "x"), imm(4), imm(8), imm(0x12345678)]),
        ins(139, &[dst(TEMP, 1, "y"), imm(4), imm(4), imm(0xf0)]),
        ins(
            140,
            &[
                dst(TEMP, 1, "z"),
                imm(8),
                imm(8),
                imm(0xab),
                imm(0x11223344),
            ],
        ),
        ins(135, &[dst(TEMP, 1, "w"), imm(1)]),
        ins(136, &[dst(TEMP, 2, "x"), imm(8)]),
        ins(137, &[dst(TEMP, 2, "y"), imm(0xfffffff0)]),
        // Half floats.
        ins(130, &[dst(TEMP, 2, "z"), imm(0x3f800000)]),
        ins(131, &[dst(TEMP, 2, "w"), imm(0xc000)]),
        // Conversions, shifts and multiplies.
        ins(28, &[dst(TEMP, 3, "x"), imm(0xc0a00000)]),
        ins(41, &[dst(TEMP, 3, "y"), imm(1), imm(33)]),
        ins(
            38,
            &[
                dst(TEMP, 3, "z"),
                dst(TEMP, 3, "w"),
                imm(-2i32 as u32),
                imm(3),
            ],
        ),
        ins(55, &[dst(TEMP, 4, "x"), imm(0), imm(1), imm(2)]),
        ins(27, &[dst(TEMP, 4, "y"), imm(0xc0200000)]),
        ins(64, &[dst(TEMP, 4, "z"), imm(0x40200000)]),
        ins(134, &[dst(TEMP, 4, "w"), imm(0xff00)]),
        // A loop with a switch: 1 + 10 + 100 + 100.
        ins(54, &[dst(TEMP, 5, "xy"), imm4([0, 0, 0, 0])]),
        ins(48, &[]),
        ins(80, &[dst(TEMP, 5, "z"), one(TEMP, 5, "x"), imm(4)]),
        ins(3 | NONZERO, &[one(TEMP, 5, "z")]),
        ins(76, &[one(TEMP, 5, "x")]),
        ins(6, &[imm(1)]),
        ins(30, &[dst(TEMP, 5, "y"), one(TEMP, 5, "y"), imm(10)]),
        ins(2, &[]),
        ins(6, &[imm(2)]),
        ins(6, &[imm(3)]),
        ins(30, &[dst(TEMP, 5, "y"), one(TEMP, 5, "y"), imm(100)]),
        ins(2, &[]),
        ins(10, &[]),
        ins(30, &[dst(TEMP, 5, "y"), one(TEMP, 5, "y"), imm(1)]),
        ins(2, &[]),
        ins(23, &[]),
        ins(30, &[dst(TEMP, 5, "x"), one(TEMP, 5, "x"), imm(1)]),
        ins(22, &[]),
        // Arrays indexed by registers: x0[r6.x + 0] and icb[r6.w + 1].
        ins(54, &[dst(TEMP, 6, "xw"), imm4([2, 0, 0, 0])]),
        ins(
            54,
            &[
                [
                    vec![2 | 1 << 4 | INDEXABLE << 12 | 2 << 20 | 3 << 25, 0, 0],
                    one(TEMP, 6, "x"),
                ]
                .concat(),
                imm(77),
            ],
        ),
        ins(
            54,
            &[
                dst(TEMP, 6, "y"),
                [
                    vec![2 | 2 << 2 | INDEXABLE << 12 | 2 << 20 | 3 << 25, 0, 0],
                    one(TEMP, 6, "x"),
                ]
                .concat(),
            ],
        ),
        ins(
            54,
            &[
                dst(TEMP, 6, "z"),
                [
                    vec![2 | 2 << 2 | 1 << 4 | ICB << 12 | 1 << 20 | 3 << 22, 1],
                    one(TEMP, 6, "w"),
                ]
                .concat(),
            ],
        ),
        // Group shared memory and its atomics.
        ins(166, &[dst(SHARED, 0, "x"), imm(0), imm(5)]),
        vec![190 | 3 << 11 | 1 << 24], // sync_g_t
        ins(173, &[dst(SHARED, 0, "x"), imm(0), imm(3)]),
        ins(
            180,
            &[dst(TEMP, 7, "x"), dst(SHARED, 0, "x"), imm(0), imm(1)],
        ),
        ins(165, &[dst(TEMP, 7, "y"), imm(0), src(SHARED, 0, "xxxx")]),
        ins(
            185,
            &[
                dst(TEMP, 7, "z"),
                dst(SHARED, 0, "x"),
                imm(0),
                imm(9),
                imm(42),
            ],
        ),
        ins(165, &[dst(TEMP, 7, "w"), imm(0), src(SHARED, 0, "xxxx")]),
        // UAV atomics, and reads and writes past the end.
        ins(
            188,
            &[dst(TEMP, 8, "x"), dst(UAV, 0, "x"), imm(256), imm(5)],
        ),
        ins(165, &[dst(TEMP, 8, "y"), imm(256), src(UAV, 0, "xxxx")]),
        ins(165, &[dst(TEMP, 8, "z"), imm(1 << 20), src(UAV, 0, "xxxx")]),
        ins(166, &[dst(UAV, 0, "x"), imm(1 << 20), imm(1)]),
        ins(54, &[dst(TEMP, 8, "w"), imm(0x12345678)]),
        // Store r0 to r8 at 16 bytes each.
        ins(166, &[dst(UAV, 0, "xyzw"), imm(0), src(TEMP, 0, "xyzw")]),
        ins(166, &[dst(UAV, 0, "xyzw"), imm(16), src(TEMP, 1, "xyzw")]),
        ins(166, &[dst(UAV, 0, "xyzw"), imm(32), src(TEMP, 2, "xyzw")]),
        ins(166, &[dst(UAV, 0, "xyzw"), imm(48), src(TEMP, 3, "xyzw")]),
        ins(166, &[dst(UAV, 0, "xyzw"), imm(64), src(TEMP, 4, "xyzw")]),
        ins(166, &[dst(UAV, 0, "xy"), imm(80), src(TEMP, 5, "xyxx")]),
        ins(166, &[dst(UAV, 0, "xyz"), imm(96), src(TEMP, 6, "xyzx")]),
        ins(166, &[dst(UAV, 0, "xyzw"), imm(112), src(TEMP, 7, "xyzw")]),
        ins(166, &[dst(UAV, 0, "xyzw"), imm(128), src(TEMP, 8, "xyzw")]),
        ins(62, &[]),
    ];
    let result = run_compute(&container(5, &program), 512);
    let expected: [(&str, [u32; 4]); 9] = [
        ("udiv", [u32::MAX, u32::MAX, 3, 2]),
        ("ubfe ibfe bfi firstbit_hi", [6, u32::MAX, 0x1122ab44, 31]),
        (
            "firstbit_lo firstbit_shi f32tof16 f16tof32",
            [3, 28, 0x3c00, 0xc0000000],
        ),
        ("ftou ishl imul", [0, 2, u32::MAX, -6i32 as u32]),
        (
            "movc ftoi round_ne countbits",
            [2, -2i32 as u32, 0x40000000, 8],
        ),
        ("loop and switch", [4, 211, 0, 0]),
        ("indexed arrays", [2, 77, 22, 0]),
        ("group shared atomics", [8, 9, 9, 42]),
        ("UAV atomics and bounds", [0, 5, 0, 0x12345678]),
    ];
    for (row, (what, values)) in expected.iter().enumerate() {
        assert_eq!(&result[row * 4..row * 4 + 4], values, "{what}");
    }
}

/// Direct3D drops writes past the end of an indexable temp array and reads
/// 0 there. Just Cause 3's terrain counts patches into `x1[lod]` with
/// `lod` of -2 to 1, leaving out the negative ones; counting them in made
/// far terrain draw old vertices, so patches jumped up and down.
#[test]
fn indexed_arrays_ignore_indices_past_their_end() {
    // x0[index] for writing (mask x) and reading (component x).
    let at = |write: bool, register: Option<(u32, u32)>, index: u32| {
        let kind = match write {
            true => 1 << 4,
            false => 2 << 2,
        };
        match register {
            None => vec![2 | kind | INDEXABLE << 12 | 2 << 20, 0, index],
            Some((r, c)) => [
                vec![2 | kind | INDEXABLE << 12 | 2 << 20 | 3 << 25, 0, index],
                one(TEMP, r, ["x", "y"][c as usize]),
            ]
            .concat(),
        }
    };
    let program = vec![
        ins(157, &[vec![UAV << 12 | 1 << 20, 0]]), // dcl_uav_raw u0
        vec![104 | 2 << 24, 3],                    // dcl_temps 3
        vec![105 | 4 << 24, 0, 2, 4],              // dcl_indexable_temp x0[2], 4
        vec![155 | 4 << 24, 1, 1, 1],              // dcl_thread_group 1, 1, 1
        ins(54, &[at(true, None, 0), imm(5)]),
        ins(54, &[at(true, None, 1), imm(6)]),
        ins(54, &[dst(TEMP, 0, "xy"), imm4([-2i32 as u32, 2, 0, 0])]),
        // Past the end, before the start, and back in with an offset.
        ins(54, &[at(true, Some((0, 0)), 0), imm(99)]),
        ins(54, &[at(true, Some((0, 1)), 0), imm(88)]),
        ins(54, &[dst(TEMP, 1, "x"), at(false, Some((0, 0)), 0)]),
        ins(54, &[dst(TEMP, 1, "y"), at(false, Some((0, 1)), 0)]),
        ins(54, &[dst(TEMP, 1, "z"), at(false, None, 0)]),
        ins(54, &[dst(TEMP, 1, "w"), at(false, None, 1)]),
        ins(54, &[dst(TEMP, 2, "x"), at(false, Some((0, 0)), 3)]),
        ins(166, &[dst(UAV, 0, "xyzw"), imm(0), src(TEMP, 1, "xyzw")]),
        ins(166, &[dst(UAV, 0, "x"), imm(16), src(TEMP, 2, "xxxx")]),
        ins(62, &[]),
    ];
    let result = run_compute(&container(5, &program), 32);
    assert_eq!(result[..5], [0, 0, 5, 6, 6]);
}

/// Direct3D keeps NaN and infinity, which HLSL relies on: `isnan(x)` is
/// `ne x, x`, `isinf(x)` is `eq |x|, inf`, `max` with a NaN gives the other
/// value, and saturating a NaN gives 0. Shaders build with Metal's fast math,
/// which would work some of these out as if there were no NaNs. The values
/// come from memory so Metal can't work them out early.
#[test]
fn nan_and_infinity_follow_direct3d() {
    let negate = |operand: Vec<u32>| vec![operand[0] | 1 << 31, 1 | 1 << 6, operand[1]];
    let absolute = |operand: Vec<u32>| vec![operand[0] | 1 << 31, 1 | 2 << 6, operand[1]];
    let infinity = f32::INFINITY.to_bits();
    let program = vec![
        ins(157, &[vec![UAV << 12 | 1 << 20, 0]]), // dcl_uav_raw u0
        vec![104 | 2 << 24, 7],                    // dcl_temps 7
        vec![155 | 4 << 24, 1, 1, 1],              // dcl_thread_group 1, 1, 1
        // r0 = NaN, infinity, 1, 0 and r3 = -infinity, infinity, -2^-31, 0.
        ins(165, &[dst(TEMP, 0, "xyzw"), imm(0), src(UAV, 0, "xyzw")]),
        ins(165, &[dst(TEMP, 3, "xyzw"), imm(16), src(UAV, 0, "xyzw")]),
        ins(
            57,
            &[dst(TEMP, 1, "x"), one(TEMP, 0, "x"), one(TEMP, 0, "x")],
        ), // ne
        ins(
            52,
            &[dst(TEMP, 1, "y"), one(TEMP, 0, "x"), one(TEMP, 0, "z")],
        ), // max
        ins(
            51,
            &[dst(TEMP, 1, "z"), one(TEMP, 0, "z"), one(TEMP, 0, "x")],
        ), // min
        ins(54 | 1 << 13, &[dst(TEMP, 1, "w"), one(TEMP, 0, "x")]), // mov_sat
        ins(
            14,
            &[dst(TEMP, 2, "x"), one(TEMP, 0, "z"), one(TEMP, 0, "w")],
        ), // div 1 / 0
        // add r2.y, r0.y, -r3.y
        ins(
            0,
            &[
                dst(TEMP, 2, "y"),
                one(TEMP, 0, "y"),
                negate(one(TEMP, 3, "y")),
            ],
        ),
        ins(
            49,
            &[dst(TEMP, 2, "z"), one(TEMP, 0, "x"), one(TEMP, 0, "z")],
        ), // lt
        ins(
            50,
            &[
                dst(TEMP, 2, "w"),
                one(TEMP, 0, "z"),
                one(TEMP, 0, "z"),
                one(TEMP, 0, "z"),
            ],
        ), // mad
        ins(
            24,
            &[dst(TEMP, 4, "x"), one(TEMP, 0, "x"), one(TEMP, 0, "x")],
        ), // eq
        ins(
            24,
            &[
                dst(TEMP, 4, "y"),
                absolute(one(TEMP, 3, "x")),
                imm(infinity),
            ],
        ), // eq |x|, inf
        ins(
            49,
            &[
                dst(TEMP, 4, "z"),
                absolute(one(TEMP, 0, "y")),
                imm(infinity),
            ],
        ), // lt |x|, inf
        ins(
            49,
            &[
                dst(TEMP, 4, "w"),
                absolute(one(TEMP, 0, "z")),
                imm(infinity),
            ],
        ),
        ins(26, &[dst(TEMP, 5, "x"), one(TEMP, 0, "y")]), // frc
        ins(26, &[dst(TEMP, 5, "y"), one(TEMP, 3, "x")]),
        ins(
            29,
            &[dst(TEMP, 5, "z"), one(TEMP, 0, "x"), one(TEMP, 0, "x")],
        ), // ge
        ins(28, &[dst(TEMP, 5, "w"), one(TEMP, 0, "x")]), // ftou
        ins(166, &[dst(UAV, 0, "xyzw"), imm(32), src(TEMP, 1, "xyzw")]),
        ins(166, &[dst(UAV, 0, "xyzw"), imm(48), src(TEMP, 2, "xyzw")]),
        ins(166, &[dst(UAV, 0, "xyzw"), imm(64), src(TEMP, 4, "xyzw")]),
        ins(166, &[dst(UAV, 0, "xyzw"), imm(80), src(TEMP, 5, "xyzw")]),
        ins(26, &[dst(TEMP, 6, "x"), one(TEMP, 3, "z")]), // frc
        ins(
            14,
            &[dst(TEMP, 6, "y"), one(TEMP, 0, "x"), one(TEMP, 0, "x")],
        ), // div NaN / NaN
        ins(
            14,
            &[dst(TEMP, 6, "z"), one(TEMP, 0, "z"), one(TEMP, 0, "z")],
        ), // div 1 / 1
        ins(166, &[dst(UAV, 0, "xyz"), imm(96), src(TEMP, 6, "xyzw")]),
        ins(62, &[]),
    ];
    let one = 1.0f32.to_bits();
    let mut sizes = vec![0; 256];
    sizes[128] = 108;
    let mut start = vec![0; 27];
    start[..8].copy_from_slice(&[
        0x7fc0_0000,
        infinity,
        one,
        0,
        f32::NEG_INFINITY.to_bits(),
        infinity,
        (-2.0f32.powi(-31)).to_bits(),
        0,
    ]);
    let buffers = [(Buffer::Uav(0), start), (Buffer::Sizes, sizes)];
    let result = run_kernel(&container(5, &program), [1, 1, 1], &buffers)
        .remove(&Buffer::Uav(0))
        .unwrap();
    let nan = |at: usize| f32::from_bits(result[at]).is_nan();
    assert_eq!(result[8], u32::MAX, "NaN != NaN");
    assert_eq!(result[9], one, "max(NaN, 1)");
    assert_eq!(result[10], one, "min(1, NaN)");
    assert_eq!(result[11], 0, "saturate(NaN)");
    assert_eq!(result[12], infinity, "1 / 0");
    assert!(nan(13), "infinity - infinity");
    assert_eq!(result[14], 0, "NaN < 1");
    assert_eq!(result[15], 2.0f32.to_bits(), "1 * 1 + 1");
    assert_eq!(result[16], 0, "NaN == NaN");
    assert_eq!(result[17], u32::MAX, "|-infinity| == infinity");
    assert_eq!(result[18], 0, "|infinity| < infinity");
    assert_eq!(result[19], u32::MAX, "|1| < infinity");
    assert!(nan(20), "frc(infinity)");
    assert!(nan(21), "frc(-infinity)");
    assert_eq!(result[22], 0, "NaN >= NaN");
    assert_eq!(result[23], 0, "ftou(NaN)");
    // x - floor(x) rounds to 1 here, which frc never gives.
    assert_eq!(result[24], 0x3f7f_ffff, "frc(-2^-31)");
    assert!(nan(25), "NaN / NaN");
    assert_eq!(result[26], one, "1 / 1");
}

/// A `precise` mad is a multiply and then an add, each rounded, whatever
/// Metal would fuse. Here that gives 0, and a fused one doesn't. So do
/// precise dot products, which are multiplies and adds too.
#[test]
fn precise_mads_are_not_fused() {
    const PRECISE: u32 = 1 << 19;
    let program = vec![
        ins(157, &[vec![UAV << 12 | 1 << 20, 0]]), // dcl_uav_raw u0
        vec![104 | 2 << 24, 4],                    // dcl_temps 4
        vec![155 | 4 << 24, 1, 1, 1],              // dcl_thread_group 1, 1, 1
        ins(165, &[dst(TEMP, 0, "xyzw"), imm(0), src(UAV, 0, "xyzw")]),
        ins(
            50 | PRECISE,
            &[
                dst(TEMP, 1, "x"),
                one(TEMP, 0, "x"),
                one(TEMP, 0, "y"),
                one(TEMP, 0, "z"),
            ],
        ),
        ins(
            50,
            &[
                dst(TEMP, 1, "y"),
                one(TEMP, 0, "x"),
                one(TEMP, 0, "y"),
                one(TEMP, 0, "z"),
            ],
        ),
        // A precise mul and then an add, which mustn't be fused either.
        ins(
            56 | PRECISE,
            &[dst(TEMP, 1, "z"), one(TEMP, 0, "x"), one(TEMP, 0, "y")],
        ),
        // add
        ins(
            PRECISE,
            &[dst(TEMP, 1, "z"), one(TEMP, 1, "z"), one(TEMP, 0, "z")],
        ),
        ins(166, &[dst(UAV, 0, "xyz"), imm(16), src(TEMP, 1, "xyzw")]),
        // r2 = (x, -x, 0, 0), so each dot product with y is x y - x y.
        ins(54, &[dst(TEMP, 2, "xy"), src(TEMP, 0, "xwxx")]),
        ins(54, &[dst(TEMP, 2, "zw"), imm4([0; 4])]),
        ins(
            15 | PRECISE,
            &[
                dst(TEMP, 3, "x"),
                src(TEMP, 2, "xyxx"),
                src(TEMP, 0, "yyyy"),
            ],
        ),
        ins(
            16 | PRECISE,
            &[
                dst(TEMP, 3, "y"),
                src(TEMP, 2, "xyzx"),
                src(TEMP, 0, "yyyy"),
            ],
        ),
        ins(
            17 | PRECISE,
            &[
                dst(TEMP, 3, "z"),
                src(TEMP, 2, "xyzw"),
                src(TEMP, 0, "yyyy"),
            ],
        ),
        ins(166, &[dst(UAV, 0, "xyz"), imm(32), src(TEMP, 3, "xyzw")]),
        ins(62, &[]),
    ];
    let mut sizes = vec![0; 256];
    sizes[128] = 48;
    let mut start = vec![0; 12];
    start[..4].copy_from_slice(&[0x3f80_0001, 0x3f7f_ffff, 0xbf80_0000, 0xbf80_0001]);
    let buffers = [(Buffer::Uav(0), start), (Buffer::Sizes, sizes)];
    let dxbc = container(5, &program);
    // Also with safe math, which would fuse them.
    for safe in [false, true] {
        SAFE_MATH.set(safe);
        let result = run_kernel(&dxbc, [1, 1, 1], &buffers)
            .remove(&Buffer::Uav(0))
            .unwrap();
        SAFE_MATH.set(false);
        assert_eq!(result[4], 0, "precise mad, safe math {safe}");
        assert_eq!(result[5], 0x337f_fffe, "mad, which may be fused");
        assert_eq!(result[6], 0, "precise mul and add, safe math {safe}");
        assert_eq!(
            result[8..11],
            [0; 3],
            "precise dp2, dp3, dp4, safe math {safe}"
        );
    }
}

#[repr(C)]
struct Region(usize, usize, usize, usize, usize, usize);

/// Draws one triangle that covers a 4 × 4 target with a vertex and pixel
/// shader, and returns every pixel of each of two RGBA32Float targets, row
/// by row.
fn draw(vertex: &[u8], pixel: &[u8], positions: &[[f32; 4]; 3]) -> [[[f32; 4]; 16]; 2] {
    let vertex = shaders::translate(vertex).unwrap();
    let pixel = shaders::translate(pixel).unwrap();
    let device = device();
    let vertex_library = compile(&device, &vertex)
        .unwrap_or_else(|error| panic!("{error}\n{}", numbered(&vertex.msl)));
    let pixel_library = compile(&device, &pixel)
        .unwrap_or_else(|error| panic!("{error}\n{}", numbered(&pixel.msl)));
    autoreleasepool(|| unsafe {
        let descriptor = send!(send!(class("MTLRenderPipelineDescriptor"), "alloc"), "init");
        let vertex_function =
            send!(vertex_library, "newFunctionWithName:", objc::string(&vertex.entry) => Id);
        let pixel_function =
            send!(pixel_library, "newFunctionWithName:", objc::string(&pixel.entry) => Id);
        send!(descriptor, "setVertexFunction:", vertex_function => Id; ());
        send!(descriptor, "setFragmentFunction:", pixel_function => Id; ());
        let layout = send!(descriptor, "vertexDescriptor");
        let attribute =
            send!(send!(layout, "attributes"), "objectAtIndexedSubscript:", 0usize => usize);
        send!(attribute, "setFormat:", 31usize => usize; ());
        send!(attribute, "setBufferIndex:", shaders::VERTEX_BUFFERS as usize => usize; ());
        let buffer = send!(send!(layout, "layouts"), "objectAtIndexedSubscript:", shaders::VERTEX_BUFFERS as usize => usize);
        send!(buffer, "setStride:", 16usize => usize; ());
        let pass = send!(class("MTLRenderPassDescriptor"), "renderPassDescriptor");
        let mut targets = Vec::new();
        for number in 0..2usize {
            let attachment = send!(send!(descriptor, "colorAttachments"), "objectAtIndexedSubscript:", number => usize);
            send!(attachment, "setPixelFormat:", 125usize => usize; ());
            let texture_descriptor = send!(class("MTLTextureDescriptor"),
                "texture2DDescriptorWithPixelFormat:width:height:mipmapped:",
                125usize => usize, 4usize => usize, 4usize => usize, false => bool);
            send!(texture_descriptor, "setUsage:", 5usize => usize; ());
            send!(texture_descriptor, "setStorageMode:", 0usize => usize; ());
            let texture = send!(device.0, "newTextureWithDescriptor:", texture_descriptor => Id);
            let target = send!(send!(pass, "colorAttachments"), "objectAtIndexedSubscript:", number => usize);
            send!(target, "setTexture:", texture => Id; ());
            send!(target, "setLoadAction:", 2usize => usize; ());
            send!(target, "setStoreAction:", 1usize => usize; ());
            targets.push(texture);
        }
        let mut error: Id = null_mut();
        let pipeline = send!(device.0, "newRenderPipelineStateWithDescriptor:error:",
            descriptor => Id, &mut error => *mut Id);
        assert!(!pipeline.is_null(), "{}", error_text(error));
        let queue = send!(device.0, "newCommandQueue");
        let commands = send!(queue, "commandBuffer");
        let encoder = send!(commands, "renderCommandEncoderWithDescriptor:", pass => Id);
        send!(encoder, "setRenderPipelineState:", pipeline => Id; ());
        send!(encoder, "setVertexBytes:length:atIndex:", positions.as_ptr() => *const [f32; 4],
            size_of_val(positions) => usize, shaders::VERTEX_BUFFERS as usize => usize; ());
        send!(encoder, "drawPrimitives:vertexStart:vertexCount:", 3usize => usize, 0usize => usize, 3usize => usize; ());
        send!(encoder, "endEncoding"; ());
        send!(commands, "commit"; ());
        send!(commands, "waitUntilCompleted"; ());
        let mut pixels = [[[0f32; 4]; 16]; 2];
        for (number, texture) in targets.into_iter().enumerate() {
            send!(texture, "getBytes:bytesPerRow:fromRegion:mipmapLevel:",
                pixels[number].as_mut_ptr() => *mut [f32; 4], 64usize => usize,
                Region(0, 0, 0, 4, 4, 1) => Region, 0usize => usize; ());
            send!(texture, "release"; ());
        }
        for object in [
            pipeline,
            queue,
            vertex_function,
            pixel_function,
            descriptor,
            vertex_library,
            pixel_library,
        ] {
            send!(object, "release"; ());
        }
        pixels
    })
}

#[test]
fn values_pass_from_vertex_to_pixel_shaders_by_semantic() {
    const INPUT: u32 = 1;
    const OUTPUT: u32 = 2;
    // The vertex shader packs TEXCOORD0 and TEXCOORD1 into o1, and the pixel
    // shader reads them from different registers.
    let vertex = container_with(
        1,
        &[("POSITION", 0, 0, 3, 0, 0xf)],
        &[
            ("SV_Position", 0, 1, 3, 0, 0xf),
            ("TEXCOORD", 0, 0, 3, 1, 0x3),
            ("TEXCOORD", 1, 0, 3, 1, 0xc),
        ],
        &[
            ins(95, &[dst(INPUT, 0, "xyzw")]),
            ins(103, &[dst(OUTPUT, 0, "xyzw"), vec![1]]),
            ins(101, &[dst(OUTPUT, 1, "xy")]),
            ins(101, &[dst(OUTPUT, 1, "zw")]),
            ins(54, &[dst(OUTPUT, 0, "xyzw"), src(INPUT, 0, "xyzw")]),
            ins(
                54,
                &[
                    dst(OUTPUT, 1, "xyzw"),
                    imm4([0.25f32, 0.5, 0.75, 0.125].map(f32::to_bits)),
                ],
            ),
            ins(62, &[]),
        ],
    );
    let pixel = container_with(
        0,
        &[
            ("SV_Position", 0, 1, 3, 0, 0xf),
            ("TEXCOORD", 0, 0, 3, 1, 0x3),
            ("TEXCOORD", 1, 0, 3, 2, 0x3),
        ],
        &[
            ("SV_Target", 0, 0, 3, 0, 0xf),
            ("SV_Target", 1, 0, 3, 1, 0xf),
        ],
        &[
            ins(100 | 4 << 11, &[dst(INPUT, 0, "xyzw"), vec![1]]),
            ins(98 | 2 << 11, &[dst(INPUT, 1, "xy")]),
            ins(98 | 2 << 11, &[dst(INPUT, 2, "xy")]),
            ins(101, &[dst(OUTPUT, 0, "xyzw")]),
            ins(101, &[dst(OUTPUT, 1, "xyzw")]),
            ins(54, &[dst(OUTPUT, 0, "xy"), src(INPUT, 1, "xyxx")]),
            ins(54, &[dst(OUTPUT, 0, "zw"), src(INPUT, 2, "xxxy")]),
            ins(54, &[dst(OUTPUT, 1, "xyzw"), src(INPUT, 0, "wzxy")]),
            ins(62, &[]),
        ],
    );
    // A triangle that covers the whole target, with w = 2.
    let positions = [
        [-2.0, -2.0, 1.0, 2.0],
        [6.0, -2.0, 1.0, 2.0],
        [-2.0, 6.0, 1.0, 2.0],
    ];
    let [colors, positions] = draw(&vertex, &pixel, &positions);
    // The pixel at (2, 2).
    let (color, position) = (colors[10], positions[10]);
    assert_eq!(color, [0.25, 0.5, 0.75, 0.125]);
    // Direct3D's SV_Position has w, not 1 / w, and the pixel's center.
    assert_eq!(position, [2.0, 0.5, 2.5, 2.5]);
}

#[test]
fn coarse_derivatives_have_one_value_for_each_quad() {
    const INPUT: u32 = 1;
    const OUTPUT: u32 = 2;
    let vertex = container_with(
        1,
        &[("POSITION", 0, 0, 3, 0, 0xf)],
        &[("SV_Position", 0, 1, 3, 0, 0xf)],
        &[
            ins(95, &[dst(INPUT, 0, "xyzw")]),
            ins(103, &[dst(OUTPUT, 0, "xyzw"), vec![1]]),
            ins(54, &[dst(OUTPUT, 0, "xyzw"), src(INPUT, 0, "xyzw")]),
            ins(62, &[]),
        ],
    );
    // Both targets get the derivatives of x * y: coarse, then fine.
    let pixel = container_with(
        0,
        &[("SV_Position", 0, 1, 3, 0, 0xf)],
        &[
            ("SV_Target", 0, 0, 3, 0, 0xf),
            ("SV_Target", 1, 0, 3, 1, 0xf),
        ],
        &[
            ins(100 | 4 << 11, &[dst(INPUT, 0, "xy"), vec![1]]),
            ins(101, &[dst(OUTPUT, 0, "xyzw")]),
            ins(101, &[dst(OUTPUT, 1, "xyzw")]),
            vec![104 | 2 << 24, 2],
            ins(
                56,
                &[dst(TEMP, 0, "x"), one(INPUT, 0, "x"), one(INPUT, 0, "y")],
            ),
            ins(122, &[dst(TEMP, 1, "x"), one(TEMP, 0, "x")]),
            ins(124, &[dst(TEMP, 1, "y"), one(TEMP, 0, "x")]),
            ins(123, &[dst(TEMP, 1, "z"), one(TEMP, 0, "x")]),
            ins(125, &[dst(TEMP, 1, "w"), one(TEMP, 0, "x")]),
            ins(54, &[dst(OUTPUT, 0, "xyzw"), src(TEMP, 1, "xyzw")]),
            ins(54, &[dst(OUTPUT, 1, "xyzw"), src(TEMP, 1, "xyzw")]),
            ins(62, &[]),
        ],
    );
    let positions = [
        [-1.0, -1.0, 0.5, 1.0],
        [3.0, -1.0, 0.5, 1.0],
        [-1.0, 3.0, 0.5, 1.0],
    ];
    let [pixels, _] = draw(&vertex, &pixel, &positions);
    for (at, &[coarse_x, coarse_y, fine_x, fine_y]) in pixels.iter().enumerate() {
        let (x, y) = ((at % 4) as f32 + 0.5, (at / 4) as f32 + 0.5);
        // The quad's top left pixel.
        let (left, top) = ((at % 4 / 2 * 2) as f32 + 0.5, (at / 4 / 2 * 2) as f32 + 0.5);
        assert_eq!(
            [coarse_x, coarse_y, fine_x, fine_y],
            [top, left, y, x],
            "pixel ({x}, {y})"
        );
    }
}

/// A `StageParams` as the uints a buffer holds.
fn params(params: StageParams) -> Vec<u32> {
    let StageParams {
        input_stride,
        index_size,
        first,
        base_vertex,
        count,
        vertices,
        instances,
        patch_stride,
        strip,
    } = params;
    vec![
        input_stride,
        index_size,
        first,
        base_vertex as u32,
        count,
        vertices,
        instances,
        patch_stride,
        strip,
    ]
}

/// `v[vertex][register]`, as geometry and hull shaders read their inputs.
fn vertex_input(file: u32, vertex: u32, register: u32) -> Vec<u32> {
    vec![
        2 | (1 << 2) | (swizzle_bits("xyzw") << 4) | (file << 12) | (2 << 20),
        vertex,
        register,
    ]
}

#[test]
fn geometry_shaders_write_strips_as_lists() {
    const INPUT: u32 = 1;
    const OUTPUT: u32 = 2;
    let position = [("SV_Position", 0, 1, 3, 0, 0xf)];
    let geometry = container_with(
        2,
        &position,
        &position,
        &[
            vec![93 | 3 << 11 | 1 << 24], // dcl_inputprimitive triangle
            vec![92 | 5 << 11 | 1 << 24], // dcl_outputtopology trianglestrip
            vec![94 | 2 << 24, 5],        // dcl_maxout 5
            ins(54, &[dst(OUTPUT, 0, "xyzw"), vertex_input(INPUT, 0, 0)]),
            ins(19, &[]),
            ins(54, &[dst(OUTPUT, 0, "xyzw"), vertex_input(INPUT, 1, 0)]),
            ins(19, &[]),
            ins(54, &[dst(OUTPUT, 0, "xyzw"), vertex_input(INPUT, 2, 0)]),
            ins(19, &[]),
            ins(54, &[dst(OUTPUT, 0, "xyzw"), imm4([9; 4])]),
            ins(19, &[]),
            // A strip of one vertex draws nothing.
            ins(9, &[]),
            ins(54, &[dst(OUTPUT, 0, "xyzw"), imm4([7; 4])]),
            ins(19, &[]),
            ins(62, &[]),
        ],
    );
    let translated = shaders::translate(&geometry).unwrap();
    let info = translated.geometry.unwrap();
    assert_eq!(
        (info.input_vertices, info.output_primitive, info.vertices),
        (3, 3, 9)
    );
    // One triangle, from vertices 4, 6 and 8 of the draw's index buffer.
    let mut vertices = vec![0u32; 9 * 4];
    for (slot, value) in [(4, 1), (6, 2), (8, 3)] {
        vertices[slot * 4..slot * 4 + 4].copy_from_slice(&[value; 4]);
    }
    let indices = vec![4 | 6 << 16, 8];
    let setup = StageParams {
        input_stride: 1,
        index_size: 2,
        count: 1,
        vertices: 9,
        instances: 1,
        ..StageParams::default()
    };
    let results = run_kernel(
        &geometry,
        [1, 1, 1],
        &[
            (Buffer::Params, params(setup)),
            (Buffer::Indices, indices),
            (Buffer::StageIn, vertices),
            (Buffer::StageOut, vec![0; 9 * 4]),
            (Buffer::Counts, vec![0]),
        ],
    );
    assert_eq!(results[&Buffer::Counts], [6]);
    let written: Vec<u32> = results[&Buffer::StageOut].chunks(4).map(|v| v[0]).collect();
    // The second triangle swaps its first two vertices to face the same way.
    assert_eq!(written, [1, 2, 3, 3, 2, 9, 0, 0, 0]);
}

#[test]
fn hull_shaders_write_control_points_and_factors() {
    const PATCH_CONSTANT: u32 = 27;
    const INPUT_CONTROL_POINT: u32 = 25;
    const OUTPUT: u32 = 2;
    let point = [("POSITION", 0, 0, 3, 0, 0xf)];
    let factors = [
        ("SV_TessFactor", 0, 13, 3, 0, 1),
        ("SV_TessFactor", 1, 13, 3, 1, 1),
        ("SV_TessFactor", 2, 13, 3, 2, 1),
        ("SV_InsideTessFactor", 0, 14, 3, 3, 1),
    ];
    let hull = container_with_patch(
        3,
        &point,
        &point,
        &factors,
        &[
            ins(113, &[]),                 // hs_decls
            vec![147 | 3 << 11 | 1 << 24], // dcl_input_control_point_count 3
            vec![148 | 3 << 11 | 1 << 24], // dcl_output_control_point_count 3
            vec![149 | 2 << 11 | 1 << 24], // dcl_tessellator_domain domain_tri
            vec![150 | 1 << 11 | 1 << 24], // dcl_tessellator_partitioning integer
            vec![151 | 3 << 11 | 1 << 24], // dcl_tessellator_output_primitive triangle_cw
            // No control point phase, so the control points pass through.
            ins(115, &[]), // hs_fork_phase
            ins(54, &[dst(OUTPUT, 0, "x"), imm(2.0f32.to_bits())]),
            ins(54, &[dst(OUTPUT, 1, "x"), imm(3.0f32.to_bits())]),
            ins(54, &[dst(OUTPUT, 2, "x"), imm(4.0f32.to_bits())]),
            ins(62, &[]),
            ins(116, &[]), // hs_join_phase
            ins(
                54,
                &[
                    dst(OUTPUT, 3, "x"),
                    [
                        vec![2 | 2 << 2 | 1 << 4 | INPUT_CONTROL_POINT << 12 | 2 << 20],
                        vec![2, 0],
                    ]
                    .concat(),
                ],
            ),
            ins(
                56,
                &[
                    dst(OUTPUT, 3, "x"),
                    one(OUTPUT, 3, "x"),
                    one(PATCH_CONSTANT, 0, "x"),
                ],
            ),
            ins(62, &[]),
        ],
    );
    let translated = shaders::translate(&hull).unwrap();
    let tessellation = translated.tessellation.unwrap();
    assert_eq!((tessellation.domain, tessellation.output_points), (2, 3));
    assert_eq!(
        (translated.output_registers, tessellation.patch_registers),
        (1, 4)
    );
    // Two patches; the second's control points are 3, 4 and 5.
    let vertices: Vec<u32> = (0..6u32)
        .flat_map(|v| [(v as f32 + 0.5).to_bits(); 4])
        .collect();
    let setup = StageParams {
        input_stride: 1,
        count: 2,
        vertices: 6,
        instances: 1,
        ..StageParams::default()
    };
    let results = run_kernel(
        &hull,
        [2, 1, 1],
        &[
            (Buffer::Params, params(setup)),
            (Buffer::StageIn, vertices.clone()),
            (Buffer::StageOut, vec![0; 6 * 4]),
            (Buffer::Patches, vec![0; 2 * 4 * 4]),
            (Buffer::TessFactors, vec![0; 2 * 2]),
        ],
    );
    assert_eq!(results[&Buffer::StageOut], vertices);
    let halves: Vec<u16> = results[&Buffer::TessFactors]
        .iter()
        .flat_map(|w| [*w as u16, (*w >> 16) as u16])
        .collect();
    // 2, 3, 4, then control point 2 times factor 0: 2.5 × 2 and 5.5 × 2.
    assert_eq!(
        halves,
        [
            0x4000, 0x4200, 0x4400, 0x4500, 0x4000, 0x4200, 0x4400, 0x4980
        ]
    );
}

#[test]
fn typed_uav_atomics_compile() {
    let program = vec![
        ins(156 | 3 << 11, &[vec![UAV << 12 | 1 << 20, 0], vec![0x4444]]), // dcl_uav_typed_texture2d (uint) u0
        vec![104 | 2 << 24, 1],
        vec![155 | 4 << 24, 1, 1, 1],
        ins(173, &[dst(UAV, 0, "x"), imm4([1, 2, 0, 0]), imm(1)]),
        ins(
            180,
            &[
                dst(TEMP, 0, "x"),
                dst(UAV, 0, "x"),
                imm4([1, 2, 0, 0]),
                imm(1),
            ],
        ),
        ins(
            184,
            &[
                dst(TEMP, 0, "y"),
                dst(UAV, 0, "x"),
                imm4([1, 2, 0, 0]),
                imm(5),
            ],
        ),
        ins(
            185,
            &[
                dst(TEMP, 0, "z"),
                dst(UAV, 0, "x"),
                imm4([1, 2, 0, 0]),
                imm(5),
                imm(6),
            ],
        ),
        ins(
            164,
            &[
                dst(UAV, 0, "xyzw"),
                imm4([0, 0, 0, 0]),
                src(TEMP, 0, "xyzw"),
            ],
        ),
        ins(62, &[]),
    ];
    let translated = shaders::translate(&container(5, &program)).unwrap();
    compile(&device(), &translated)
        .unwrap_or_else(|error| panic!("{error}\n{}", numbered(&translated.msl)));
}

#[test]
fn structured_atomics_take_the_structure_and_byte_from_one_operand() {
    let program = vec![
        // dcl_uav_structured u0, 8 and dcl_tgsm_structured g0, 8, 4
        ins(158, &[vec![UAV << 12 | 1 << 20, 0], vec![8]]),
        ins(160, &[vec![SHARED << 12 | 1 << 20, 0], vec![8], vec![4]]),
        vec![104 | 2 << 24, 3],       // dcl_temps 3
        vec![155 | 4 << 24, 1, 1, 1], // dcl_thread_group 1, 1, 1
        // Structure 1, byte 4: the fourth uint.
        ins(54, &[dst(TEMP, 0, "xy"), imm4([1, 4, 0, 0])]),
        ins(168, &[dst(SHARED, 0, "x"), imm(1), imm(4), imm(0)]),
        ins(173, &[dst(UAV, 0, "x"), src(TEMP, 0, "xyxx"), imm(100)]),
        ins(
            180,
            &[
                dst(TEMP, 1, "x"),
                dst(UAV, 0, "x"),
                src(TEMP, 0, "xyxx"),
                imm(7),
            ],
        ),
        ins(173, &[dst(SHARED, 0, "x"), src(TEMP, 0, "xyxx"), imm(50)]),
        ins(
            167,
            &[dst(TEMP, 2, "x"), imm(1), imm(4), src(SHARED, 0, "xxxx")],
        ),
        ins(
            168,
            &[dst(UAV, 0, "x"), imm(0), imm(0), src(TEMP, 1, "xxxx")],
        ),
        ins(
            168,
            &[dst(UAV, 0, "x"), imm(0), imm(4), src(TEMP, 2, "xxxx")],
        ),
        ins(62, &[]),
    ];
    let result = run_compute(&container(5, &program), 64);
    assert_eq!(&result[..4], [100, 50, 0, 107]);
}

#[test]
fn memory_fences_without_barriers_are_kept() {
    const OUTPUT: u32 = 2;
    // sync_uglobal in a pixel shader, and sync_ugroup in a kernel.
    let pixel = container_with(
        0,
        &[],
        &[("SV_Target", 0, 0, 3, 0, 0xf)],
        &[
            ins(101, &[dst(OUTPUT, 0, "xyzw")]),
            vec![190 | 8 << 11 | 1 << 24],
            ins(54, &[dst(OUTPUT, 0, "xyzw"), imm4([0; 4])]),
            ins(62, &[]),
        ],
    );
    let kernel = container(
        5,
        &[
            vec![155 | 4 << 24, 1, 1, 1],
            vec![190 | 4 << 11 | 1 << 24],
            ins(62, &[]),
        ],
    );
    let device = device();
    for (dxbc, scope) in [
        (pixel, "thread_scope_device"),
        (kernel, "thread_scope_threadgroup"),
    ] {
        let translated = shaders::translate(&dxbc).unwrap();
        let fence =
            format!("atomic_thread_fence(mem_flags::mem_device, memory_order_seq_cst, {scope});");
        assert!(
            translated.msl.contains(&fence),
            "{}",
            numbered(&translated.msl)
        );
        let library = compile(&device, &translated)
            .unwrap_or_else(|error| panic!("{error}\n{}", numbered(&translated.msl)));
        unsafe { send!(library, "release"; ()) };
    }
}

#[test]
fn typed_buffers_skip_what_their_texture_starts_with() {
    const RESOURCE: u32 = 7;
    let program = vec![
        // dcl_resource_buffer (float) t0 and dcl_uav_typed_buffer (float) u1
        ins(
            88 | 1 << 11,
            &[vec![RESOURCE << 12 | 1 << 20, 0], vec![0x5555]],
        ),
        ins(156 | 1 << 11, &[vec![UAV << 12 | 1 << 20, 1], vec![0x5555]]),
        vec![104 | 2 << 24, 2],
        vec![155 | 4 << 24, 1, 1, 1],
        ins(
            45,
            &[
                dst(TEMP, 0, "xyzw"),
                imm4([2, 0, 0, 0]),
                src(RESOURCE, 0, "xyzw"),
            ],
        ),
        ins(121, &[dst(TEMP, 1, "x"), src(RESOURCE, 0, "xxxx")]),
        ins(
            164,
            &[
                dst(UAV, 1, "xyzw"),
                imm4([1, 0, 0, 0]),
                src(TEMP, 0, "xyzw"),
            ],
        ),
        ins(62, &[]),
    ];
    let translated = shaders::translate(&container(5, &program)).unwrap();
    let msl = &translated.msl;
    assert!(
        translated.buffers.contains(&(Buffer::Sizes, 30)),
        "{:?}",
        translated.buffers
    );
    for wanted in [
        "d3d_buffer_index(2u, sizes[0], t0.get_width())",
        "d3d_buffer_index(1u, sizes[129], u1.get_width())",
        "get_width() - sizes[0])",
    ] {
        assert!(msl.contains(wanted), "no {wanted} in\n{}", numbered(msl));
    }
    let library = compile(&device(), &translated)
        .unwrap_or_else(|error| panic!("{error}\n{}", numbered(msl)));
    unsafe { send!(library, "release"; ()) };
}

#[test]
fn typed_buffer_elements_outside_the_view_miss_what_their_texture_starts_with() {
    const RESOURCE: u32 = 7;
    let far = 0xffff_ffff;
    let program = vec![
        // dcl_uav_raw u0, dcl_resource_buffer (uint) t0 and
        // dcl_uav_typed_buffer (uint) u1
        ins(157, &[vec![UAV << 12 | 1 << 20, 0]]),
        ins(
            88 | 1 << 11,
            &[vec![RESOURCE << 12 | 1 << 20, 0], vec![0x4444]],
        ),
        ins(156 | 1 << 11, &[vec![UAV << 12 | 1 << 20, 1], vec![0x4444]]),
        vec![104 | 2 << 24, 3],
        vec![155 | 4 << 24, 1, 1, 1],
        // Element -1, which plus the skipped element is the texture's first.
        ins(
            45,
            &[
                dst(TEMP, 0, "xyzw"),
                imm4([far, 0, 0, 0]),
                src(RESOURCE, 0, "xyzw"),
            ],
        ),
        ins(
            45,
            &[
                dst(TEMP, 1, "xyzw"),
                imm4([1, 0, 0, 0]),
                src(RESOURCE, 0, "xyzw"),
            ],
        ),
        ins(
            163,
            &[
                dst(TEMP, 2, "xyzw"),
                imm4([far, 0, 0, 0]),
                src(UAV, 1, "xyzw"),
            ],
        ),
        ins(
            164,
            &[dst(UAV, 1, "xyzw"), imm4([far, 0, 0, 0]), imm4([99; 4])],
        ),
        ins(166, &[dst(UAV, 0, "x"), imm(0), one(TEMP, 0, "x")]),
        ins(166, &[dst(UAV, 0, "x"), imm(4), one(TEMP, 1, "x")]),
        ins(166, &[dst(UAV, 0, "x"), imm(8), one(TEMP, 2, "x")]),
        ins(62, &[]),
    ];
    // Both views skip one element.
    let mut sizes = vec![0; 256];
    sizes[0] = 1;
    sizes[128] = 16;
    sizes[129] = 1;
    let buffers = [(Buffer::Uav(0), vec![0; 4]), (Buffer::Sizes, sizes)];
    let textures = [
        (0, vec![7, 8, 9, 10]),
        (shaders::UAVS + 1, vec![5, 6, 7, 8]),
    ];
    let (mut results, typed) =
        run_kernel_with_textures(&container(5, &program), [1, 1, 1], &buffers, &textures);
    assert_eq!(results.remove(&Buffer::Uav(0)).unwrap()[..3], [0, 9, 0]);
    assert_eq!(typed[1], [5, 6, 7, 8]);
}

/// A loop of the float instructions games use most, for timing.
fn math_benchmark() -> Vec<u8> {
    let neg = |operand: Vec<u32>| vec![operand[0] | 1 << 31, 1 | 1 << 6, operand[1]];
    let f = |value: f32| imm4([value.to_bits(); 4]);
    let all = |index| src(TEMP, index, "xyzw");
    let to = |index| dst(TEMP, index, "xyzw");
    const SATURATE: u32 = 1 << 13;
    const NONZERO: u32 = 1 << 18;
    let program = vec![
        ins(157, &[vec![UAV << 12 | 1 << 20, 0]]), // dcl_uav_raw u0
        vec![104 | 2 << 24, 8],                    // dcl_temps 8
        vec![155 | 4 << 24, 64, 1, 1],             // dcl_thread_group 64, 1, 1
        ins(165, &[to(0), imm(0), src(UAV, 0, "xyzw")]), // ld_raw
        ins(54, &[dst(TEMP, 5, "x"), imm(0)]),
        ins(48, &[]),                                                // loop
        ins(80, &[dst(TEMP, 5, "y"), one(TEMP, 5, "x"), imm(2000)]), // uge
        ins(3 | NONZERO, &[one(TEMP, 5, "y")]),                      // breakc_nz
        ins(
            50,
            &[to(1), all(0), src(TEMP, 0, "yzwx"), src(TEMP, 0, "zwxy")],
        ), // mad
        ins(26, &[to(1), all(1)]),                                   // frc
        ins(
            56,
            &[
                to(2),
                all(1),
                imm4([1.7f32, 1.3, 1.1, 1.9].map(f32::to_bits)),
            ],
        ), // mul
        ins(52, &[to(2), all(2), all(0)]),                           // max
        ins(51, &[to(3), all(2), src(TEMP, 1, "wzyx")]),             // min
        ins(50 | SATURATE, &[to(3), all(3), all(2), neg(all(1))]),   // mad_sat
        ins(0, &[to(4), all(3), f(1.0)]),                            // add
        ins(68, &[to(4), all(4)]),                                   // rsq
        ins(50, &[to(4), all(4), all(2), all(1)]),
        ins(57, &[to(6), all(4), all(4)]),         // ne, as isnan
        ins(29, &[to(7), all(4), all(3)]),         // ge
        ins(55, &[to(4), all(6), all(1), all(4)]), // movc
        ins(55, &[to(3), all(7), all(3), all(2)]),
        ins(49, &[to(6), all(3), all(2)]), // lt
        ins(24, &[to(7), all(1), all(2)]), // eq
        ins(1, &[to(6), all(6), all(7)]),  // and
        ins(55, &[to(0), all(6), all(2), all(4)]),
        ins(50, &[to(0), all(0), f(1.3), f(0.1)]),
        ins(26, &[to(0), all(0)]),
        ins(0, &[to(4), all(4), f(1.0)]),
        ins(14, &[to(1), all(3), all(4)]), // div
        ins(25, &[to(2), neg(all(1))]),    // exp
        ins(47, &[to(3), all(4)]),         // log
        ins(75, &[to(4), all(3)]),         // sqrt
        ins(
            16,
            &[
                dst(TEMP, 1, "x"),
                src(TEMP, 2, "xyzx"),
                src(TEMP, 3, "xyzx"),
            ],
        ), // dp3
        ins(50, &[to(0), src(TEMP, 1, "xxxx"), f(0.01), all(0)]),
        ins(50, &[to(0), all(2), f(0.001), all(0)]),
        ins(54 | SATURATE, &[to(0), all(0)]),
        ins(30, &[dst(TEMP, 5, "x"), one(TEMP, 5, "x"), imm(1)]), // iadd
        ins(22, &[]),                                             // endloop
        ins(166, &[dst(UAV, 0, "xyzw"), imm(16), all(0)]),
        ins(62, &[]),
    ];
    container(5, &program)
}

/// The GPU time of one run of `msl`'s kernel, in milliseconds.
unsafe fn time_kernel(device: Id, pipeline: Id, translated: &Translated, groups: usize) -> f64 {
    autoreleasepool(|| unsafe {
        let queue = send!(device, "newCommandQueue");
        let commands = send!(queue, "commandBuffer");
        let encoder = send!(commands, "computeCommandEncoder");
        send!(encoder, "setComputePipelineState:", pipeline => Id; ());
        let mut made = Vec::new();
        for (kind, slot) in &translated.buffers {
            let mut data = vec![0u32; 64];
            match kind {
                Buffer::Sizes => data[128 % 64] = 0,
                _ => data[..4].copy_from_slice(&[0.25f32, 0.5, 0.75, 0.125].map(f32::to_bits)),
            }
            if *kind == Buffer::Sizes {
                data = vec![0; 256];
                data[128] = 32;
            }
            let buffer = send!(device, "newBufferWithBytes:length:options:",
                data.as_ptr() => *const u32, data.len() * 4 => usize, 0usize => usize);
            send!(encoder, "setBuffer:offset:atIndex:", buffer => Id, 0usize => usize, *slot as usize => usize; ());
            made.push(buffer);
        }
        let [x, y, z] = translated.threads.map(|n| n as usize);
        send!(encoder, "dispatchThreadgroups:threadsPerThreadgroup:", Size(groups, 1, 1) => Size, Size(x, y, z) => Size; ());
        send!(encoder, "endEncoding"; ());
        send!(commands, "commit"; ());
        send!(commands, "waitUntilCompleted"; ());
        let time = send!(commands, "GPUEndTime"; f64) - send!(commands, "GPUStartTime"; f64);
        for buffer in made {
            send!(buffer, "release"; ());
        }
        send!(queue, "release"; ());
        time * 1000.0
    })
}

/// Times the translated benchmark with the compile options games get, and
/// with Metal's safe math and with fast math off, for comparison. Files
/// named in JUSTONMAC_BENCH_MSL, split by `:`, are timed too, as other
/// translations of the same program. JUSTONMAC_BENCH_OUT saves this one.
#[test]
#[ignore = "a benchmark"]
fn float_instructions_are_fast() {
    let translated = shaders::translate(&math_benchmark()).unwrap();
    if let Some(path) = env::var_os("JUSTONMAC_BENCH_OUT") {
        fs::write(path, &translated.msl).unwrap();
    }
    let device = device();
    let mut kinds: Vec<(String, String, u32)> = vec![
        ("ours".into(), translated.msl.clone(), 0),
        ("ours, safe math".into(), translated.msl.clone(), 1),
        ("ours, fast math off".into(), translated.msl.clone(), 2),
    ];
    for path in env::var("JUSTONMAC_BENCH_MSL")
        .unwrap_or_default()
        .split(':')
    {
        if !path.is_empty() {
            kinds.push((path.into(), fs::read_to_string(path).unwrap(), 0));
        }
    }
    let pipelines: Vec<Id> = kinds
        .iter()
        .map(|(_, msl, mode)| unsafe {
            autoreleasepool(|| {
                let options = d3d11::compile_options();
                match mode {
                    1 => send!(options, "setMathMode:", 0u64 => u64; ()),
                    2 => send!(options, "setFastMathEnabled:", false => bool; ()),
                    _ => {}
                }
                let mut error: Id = null_mut();
                let library = send!(device.0, "newLibraryWithSource:options:error:",
                    objc::string(msl) => Id, options => Id, &mut error => *mut Id);
                assert!(!library.is_null(), "{}", error_text(error));
                let function =
                    send!(library, "newFunctionWithName:", objc::string(&translated.entry) => Id);
                let pipeline = send!(device.0, "newComputePipelineStateWithFunction:error:",
                    function => Id, &mut error => *mut Id);
                assert!(!pipeline.is_null(), "{}", error_text(error));
                pipeline
            })
        })
        .collect();
    let rounds = 15;
    let mut times = vec![Vec::new(); kinds.len()];
    for round in 0..rounds + 3 {
        // Taking turns, so a busy GPU slows them all alike.
        for (which, &pipeline) in pipelines.iter().enumerate() {
            let time = unsafe { time_kernel(device.0, pipeline, &translated, 1024) };
            if round >= 3 {
                times[which].push(time);
            }
        }
    }
    let median = |list: &mut Vec<f64>| {
        list.sort_by(f64::total_cmp);
        list[list.len() / 2]
    };
    let base = median(&mut times[0].clone());
    for ((name, _, _), list) in kinds.iter().zip(&mut times) {
        let time = median(list);
        eprintln!("{name:40} {time:8.3} ms  {:.3}x", time / base);
    }
}
