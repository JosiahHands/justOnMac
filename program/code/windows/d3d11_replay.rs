//! Passes encoded on a thread of their own.
//!
//! Metal's encoders cost about half of the encoding thread's time. So the
//! encoding thread records each pass of its main command buffer: it gets a
//! recorder in place of the render, blit or compute encoder, which takes the
//! same messages and keeps them. Another thread then makes the real encoder
//! and sends it those messages, in order, into the same command buffer. The
//! encoding thread waits for the replays before it puts anything else into
//! that command buffer itself or sends it to the GPU. So the GPU sees
//! exactly what one thread would have encoded, in the same order.
//!
//! The recorder retains the objects it's given and copies the bytes, as the
//! game may let go of them before the pass is replayed. The same thread
//! then sends the command buffers to the GPU, in order, so the encoding
//! thread never waits for it to flush.
//!
//! It's off unless JUSTONMAC_D3D11_REPLAY is 1. Under Rosetta, recording
//! and replaying cost about a third more in all than encoding directly,
//! and the extra step made Just Cause 3's frames later, so it ran slower.

use std::collections::VecDeque;
use std::ffi::{CStr, c_void};
use std::mem::transmute;
use std::ptr::null_mut;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicPtr, AtomicU64};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use super::{MTLOrigin, MTLScissorRect, MTLSize, MTLViewport, Mtl, lock, log_once};
use crate::objc::{
    Id, autoreleasepool, class, class_addIvar, class_addMethod, class_getInstanceVariable,
    ivar_getOffset, objc_allocateClassPair, objc_msgSend, objc_registerClassPair, sel_registerName,
    selector,
};

unsafe extern "C" {
    fn objc_retain(object: Id) -> Id;
    fn objc_release(object: Id);
}

/// What sort of encoder a pass has.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Kind {
    Render,
    Blit,
    Compute,
}

const VERTEX: u8 = 0;
const FRAGMENT: u8 = 1;
const COMPUTE: u8 = 2;

/// A message to an encoder.
#[derive(Clone, Copy)]
enum Op {
    Pipeline(Id),
    DepthStencil(Id),
    Buffer {
        stage: u8,
        buffer: Id,
        offset: usize,
        index: usize,
    },
    /// Bytes `start..start + length` of the record's `bytes`.
    Bytes {
        stage: u8,
        start: usize,
        length: usize,
        index: usize,
    },
    Texture {
        stage: u8,
        texture: Id,
        index: usize,
    },
    Sampler {
        stage: u8,
        sampler: Id,
        index: usize,
    },
    Viewport(MTLViewport),
    Scissor(MTLScissorRect),
    FillMode(u64),
    Cull(u64),
    Winding(u64),
    DepthClip(u64),
    StencilReference(u32),
    BlendColor([f32; 4]),
    DepthBias([f32; 3]),
    Visibility(u64, usize),
    TessellationFactors(Id, usize, usize),
    Draw {
        primitive: u64,
        start: usize,
        count: usize,
    },
    DrawInstanced {
        primitive: u64,
        start: usize,
        count: usize,
        instances: usize,
        base_instance: usize,
    },
    DrawIndexed {
        primitive: u64,
        count: usize,
        ty: u64,
        buffer: Id,
        offset: usize,
        instances: usize,
        base_vertex: isize,
        base_instance: usize,
    },
    DrawIndirect {
        primitive: u64,
        arguments: Id,
        offset: usize,
    },
    DrawIndexedIndirect {
        primitive: u64,
        ty: u64,
        buffer: Id,
        offset: usize,
        arguments: Id,
        arguments_offset: usize,
    },
    DrawPatches {
        points: usize,
        start: usize,
        count: usize,
        indices: Id,
        indices_offset: usize,
        instances: usize,
        base_instance: usize,
    },
    ComputePipeline(Id),
    DispatchThreads(MTLSize, MTLSize),
    DispatchGroups(MTLSize, MTLSize),
    DispatchIndirect(Id, usize, MTLSize),
    /// Copies are rare, and big, so they're kept apart.
    Copy(usize),
    GenerateMipmaps(Id),
}

/// A blit encoder's copy.
enum Copy {
    Buffers {
        from: Id,
        from_offset: usize,
        to: Id,
        to_offset: usize,
        size: usize,
    },
    BufferToTexture {
        from: Id,
        offset: usize,
        row: usize,
        image: usize,
        size: MTLSize,
        to: Id,
        slice: usize,
        level: usize,
        origin: MTLOrigin,
        options: Option<u64>,
    },
    Textures {
        from: Id,
        from_slice: usize,
        from_level: usize,
        from_origin: MTLOrigin,
        size: MTLSize,
        to: Id,
        to_slice: usize,
        to_level: usize,
        to_origin: MTLOrigin,
    },
    TextureToBuffer {
        from: Id,
        slice: usize,
        level: usize,
        origin: MTLOrigin,
        size: MTLSize,
        to: Id,
        offset: usize,
        row: usize,
        image: usize,
        options: Option<u64>,
    },
}

/// A pass to encode: its command buffer, its descriptor if it renders, and
/// the messages for its encoder.
struct PassRecord {
    kind: Kind,
    commands: Mtl,
    desc: Option<Mtl>,
    ops: Vec<Op>,
    copies: Vec<Copy>,
    bytes: Vec<u8>,
    /// The objects the messages name, retained until they're sent.
    kept: Vec<Id>,
}

// The objects it names are retained, and Metal's can be used from any
// thread.
unsafe impl Send for PassRecord {}

impl PassRecord {
    /// Keeps `object` for the replay, and gives it back.
    fn keep(&mut self, object: Id) -> Id {
        if !object.is_null() {
            unsafe { objc_retain(object) };
            self.kept.push(object);
        }
        object
    }

    fn bytes(&mut self, data: *const c_void, length: usize) -> usize {
        let start = self.bytes.len();
        if !data.is_null() && length > 0 {
            let data = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), length) };
            self.bytes.extend_from_slice(data);
        }
        start
    }

    fn copy(&mut self, copy: Copy) -> Op {
        self.copies.push(copy);
        Op::Copy(self.copies.len() - 1)
    }
}

impl Drop for PassRecord {
    fn drop(&mut self) {
        for object in self.kept.drain(..) {
            unsafe { objc_release(object) };
        }
    }
}

/// The thread that encodes recorded passes, and its queue.
struct Replayer {
    queue: Mutex<Queue>,
    /// Wakes the thread when jobs come.
    work: Condvar,
    /// Wakes the encoding thread waiting for the replays.
    caught_up: Condvar,
    /// Jobs queued so far, so the thread can look without the lock.
    queued: AtomicU64,
    /// Jobs done so far.
    done: AtomicU64,
}

/// Something for the thread to do, in the order it was sent.
enum Job {
    Pass(Box<PassRecord>),
    /// Work that has to come after the passes before it, such as sending
    /// their command buffer to the GPU.
    Run(Box<dyn FnOnce() + Send>),
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    sleeping: bool,
    waiting: bool,
    stop: bool,
}

/// How long the thread looks for another job before it sleeps. Jobs come
/// tens of microseconds apart while a frame is encoded.
const SPIN: Duration = Duration::from_micros(300);

impl Replayer {
    fn start() -> Option<Arc<Replayer>> {
        let replayer = Arc::new(Replayer {
            queue: Mutex::default(),
            work: Condvar::new(),
            caught_up: Condvar::new(),
            queued: AtomicU64::new(0),
            done: AtomicU64::new(0),
        });
        let serving = replayer.clone();
        let started = std::thread::Builder::new()
            .name("d3d11 replay".into())
            .spawn(move || {
                unsafe extern "C" {
                    fn pthread_set_qos_class_self_np(class: u32, priority: i32) -> i32;
                }
                const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
                unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
                serving.serve();
            });
        match started {
            Ok(_) => Some(replayer),
            Err(error) => {
                log_once(&format!(
                    "the replay thread didn't start ({error}), so passes are encoded as they \
                     come"
                ));
                None
            }
        }
    }

    fn serve(&self) {
        let mut done = 0;
        loop {
            let Some(job) = self.next(done) else { return };
            autoreleasepool(|| match job {
                Job::Pass(pass) => unsafe { replay(&pass) },
                Job::Run(work) => work(),
            });
            done += 1;
            self.done.store(done, Release);
            let mut queue = lock(&self.queue);
            if queue.waiting {
                queue.waiting = false;
                self.caught_up.notify_all();
            }
        }
    }

    /// The next job after the first `done`, or None once it's told to stop.
    fn next(&self, done: u64) -> Option<Job> {
        let start = Instant::now();
        let mut spins = 0u32;
        loop {
            let ready = self.queued.load(Acquire) > done;
            if ready || spins.is_multiple_of(64) {
                let mut queue = lock(&self.queue);
                if let Some(job) = queue.jobs.pop_front() {
                    return Some(job);
                }
                if queue.stop {
                    return None;
                }
                if start.elapsed() >= SPIN {
                    queue.sleeping = true;
                    while queue.jobs.is_empty() && !queue.stop {
                        queue = self
                            .work
                            .wait(queue)
                            .unwrap_or_else(PoisonError::into_inner);
                    }
                    queue.sleeping = false;
                    continue;
                }
            }
            spins = spins.wrapping_add(1);
            std::hint::spin_loop();
        }
    }

    fn send(&self, job: Job) {
        let mut queue = lock(&self.queue);
        queue.jobs.push_back(job);
        self.queued.fetch_add(1, Release);
        if queue.sleeping {
            self.work.notify_one();
        }
    }

    /// Waits until the thread has done `sent` jobs.
    fn wait(&self, sent: u64) {
        if self.done.load(Acquire) >= sent {
            return;
        }
        let start = Instant::now();
        let mut spins = 0u32;
        loop {
            if self.done.load(Acquire) >= sent {
                return;
            }
            if spins.is_multiple_of(64) && start.elapsed() >= SPIN {
                break;
            }
            spins = spins.wrapping_add(1);
            std::hint::spin_loop();
        }
        let mut queue = lock(&self.queue);
        while self.done.load(Acquire) < sent {
            queue.waiting = true;
            queue = self
                .caught_up
                .wait_timeout(queue, Duration::from_millis(1))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    fn stop(&self) {
        let mut queue = lock(&self.queue);
        queue.stop = true;
        self.work.notify_one();
    }
}

/// An Exec's way of recording passes, and the thread that encodes them.
pub(super) struct Replay {
    replayer: Arc<Replayer>,
    recorder: Mtl,
    /// The pass being recorded, which the recorder points to.
    pass: Option<Box<PassRecord>>,
    /// Jobs sent to the thread.
    sent: u64,
}

impl Replay {
    /// Starts a thread for passes, if they're encoded on one.
    pub(super) fn new() -> Option<Replay> {
        if !super::replay_on() {
            return None;
        }
        let recorder = unsafe { Mtl::owned(msg!(msg!(recorder_class(), "alloc"), "init"))? };
        Some(Replay {
            replayer: Replayer::start()?,
            recorder,
            pass: None,
            sent: 0,
        })
    }

    /// Starts recording a pass for `commands`, with `desc` if it renders,
    /// and gives the recorder to send its messages to.
    pub(super) unsafe fn begin(&mut self, commands: Id, kind: Kind, desc: Id) -> Option<Mtl> {
        let commands = unsafe { Mtl::retain(commands)? };
        let desc = unsafe { Mtl::retain(desc) };
        if kind == Kind::Render && desc.is_none() {
            return None;
        }
        let mut pass = Box::new(PassRecord {
            kind,
            commands,
            desc,
            ops: Vec::with_capacity(if kind == Kind::Render { 256 } else { 16 }),
            copies: Vec::new(),
            bytes: Vec::new(),
            kept: Vec::with_capacity(if kind == Kind::Render { 256 } else { 16 }),
        });
        unsafe { *recording(self.recorder.id()) = &mut *pass };
        self.pass = Some(pass);
        Some(self.recorder.clone())
    }

    /// Sends the pass being recorded to the thread, if `encoder` is the
    /// recorder.
    pub(super) fn end(&mut self, encoder: Id) {
        if encoder != self.recorder.id() {
            return;
        }
        unsafe { *recording(self.recorder.id()) = null_mut() };
        if let Some(pass) = self.pass.take() {
            self.replayer.send(Job::Pass(pass));
            self.sent += 1;
        }
    }

    /// Has the thread do `work` once the passes sent so far are encoded.
    pub(super) fn run(&mut self, work: Box<dyn FnOnce() + Send>) {
        self.replayer.send(Job::Run(work));
        self.sent += 1;
    }

    /// Waits until everything sent is done, before the encoding thread uses
    /// the command buffer itself, or waits for what it sent.
    pub(super) fn sync(&self) {
        self.replayer.wait(self.sent);
    }
}

impl Drop for Replay {
    fn drop(&mut self) {
        unsafe { *recording(self.recorder.id()) = null_mut() };
        self.pass = None;
        self.sync();
        self.replayer.stop();
    }
}

/// Sends a recorded pass's messages to a real encoder.
unsafe fn replay(pass: &PassRecord) {
    let commands = pass.commands.id();
    let encoder = match (pass.kind, &pass.desc) {
        (Kind::Render, Some(desc)) => {
            msg!(commands, "renderCommandEncoderWithDescriptor:", desc.id() => Id)
        }
        (Kind::Blit, _) => msg!(commands, "blitCommandEncoder"),
        (Kind::Compute, _) => msg!(commands, "computeCommandEncoder"),
        (Kind::Render, None) => null_mut(),
    };
    if encoder.is_null() {
        log_once(&format!(
            "Metal didn't make a {:?} encoder for a recorded pass",
            pass.kind
        ));
        return;
    }
    for op in &pass.ops {
        unsafe { send(encoder, pass, *op) };
    }
    msg!(encoder, "endEncoding"; ());
}

/// Sends one recorded message to `encoder`.
unsafe fn send(encoder: Id, pass: &PassRecord, op: Op) {
    match op {
        Op::Pipeline(state) => msg!(encoder, "setRenderPipelineState:", state => Id; ()),
        Op::DepthStencil(state) => msg!(encoder, "setDepthStencilState:", state => Id; ()),
        Op::Buffer {
            stage,
            buffer,
            offset,
            index,
        } => match stage {
            VERTEX => {
                msg!(encoder, "setVertexBuffer:offset:atIndex:", buffer => Id, offset => usize, index => usize; ())
            }
            FRAGMENT => {
                msg!(encoder, "setFragmentBuffer:offset:atIndex:", buffer => Id, offset => usize, index => usize; ())
            }
            _ => {
                msg!(encoder, "setBuffer:offset:atIndex:", buffer => Id, offset => usize, index => usize; ())
            }
        },
        Op::Bytes {
            stage,
            start,
            length,
            index,
        } => {
            let data = pass.bytes[start..].as_ptr().cast::<c_void>();
            match stage {
                VERTEX => {
                    msg!(encoder, "setVertexBytes:length:atIndex:", data => *const c_void, length => usize, index => usize; ())
                }
                FRAGMENT => {
                    msg!(encoder, "setFragmentBytes:length:atIndex:", data => *const c_void, length => usize, index => usize; ())
                }
                _ => {
                    msg!(encoder, "setBytes:length:atIndex:", data => *const c_void, length => usize, index => usize; ())
                }
            }
        }
        Op::Texture {
            stage,
            texture,
            index,
        } => match stage {
            VERTEX => msg!(encoder, "setVertexTexture:atIndex:", texture => Id, index => usize; ()),
            FRAGMENT => {
                msg!(encoder, "setFragmentTexture:atIndex:", texture => Id, index => usize; ())
            }
            _ => msg!(encoder, "setTexture:atIndex:", texture => Id, index => usize; ()),
        },
        Op::Sampler {
            stage,
            sampler,
            index,
        } => match stage {
            VERTEX => {
                msg!(encoder, "setVertexSamplerState:atIndex:", sampler => Id, index => usize; ())
            }
            FRAGMENT => {
                msg!(encoder, "setFragmentSamplerState:atIndex:", sampler => Id, index => usize; ())
            }
            _ => msg!(encoder, "setSamplerState:atIndex:", sampler => Id, index => usize; ()),
        },
        Op::Viewport(viewport) => msg!(encoder, "setViewport:", viewport => MTLViewport; ()),
        Op::Scissor(rect) => msg!(encoder, "setScissorRect:", rect => MTLScissorRect; ()),
        Op::FillMode(mode) => msg!(encoder, "setTriangleFillMode:", mode => u64; ()),
        Op::Cull(mode) => msg!(encoder, "setCullMode:", mode => u64; ()),
        Op::Winding(winding) => msg!(encoder, "setFrontFacingWinding:", winding => u64; ()),
        Op::DepthClip(mode) => msg!(encoder, "setDepthClipMode:", mode => u64; ()),
        Op::StencilReference(value) => {
            msg!(encoder, "setStencilReferenceValue:", value => u32; ())
        }
        Op::BlendColor([r, g, b, a]) => {
            msg!(encoder, "setBlendColorRed:green:blue:alpha:", r => f32, g => f32, b => f32, a => f32; ())
        }
        Op::DepthBias([bias, slope, clamp]) => {
            msg!(encoder, "setDepthBias:slopeScale:clamp:", bias => f32, slope => f32, clamp => f32; ())
        }
        Op::Visibility(mode, offset) => {
            msg!(encoder, "setVisibilityResultMode:offset:", mode => u64, offset => usize; ())
        }
        Op::TessellationFactors(buffer, offset, stride) => {
            msg!(encoder, "setTessellationFactorBuffer:offset:instanceStride:", buffer => Id, offset => usize, stride => usize; ())
        }
        Op::Draw {
            primitive,
            start,
            count,
        } => {
            msg!(encoder, "drawPrimitives:vertexStart:vertexCount:", primitive => u64, start => usize, count => usize; ())
        }
        Op::DrawInstanced {
            primitive,
            start,
            count,
            instances,
            base_instance,
        } => {
            msg!(encoder, "drawPrimitives:vertexStart:vertexCount:instanceCount:baseInstance:",
                primitive => u64, start => usize, count => usize, instances => usize, base_instance => usize; ())
        }
        Op::DrawIndexed {
            primitive,
            count,
            ty,
            buffer,
            offset,
            instances,
            base_vertex,
            base_instance,
        } => {
            msg!(encoder, "drawIndexedPrimitives:indexCount:indexType:indexBuffer:indexBufferOffset:instanceCount:baseVertex:baseInstance:",
                primitive => u64, count => usize, ty => u64, buffer => Id, offset => usize,
                instances => usize, base_vertex => isize, base_instance => usize; ())
        }
        Op::DrawIndirect {
            primitive,
            arguments,
            offset,
        } => {
            msg!(encoder, "drawPrimitives:indirectBuffer:indirectBufferOffset:",
                primitive => u64, arguments => Id, offset => usize; ())
        }
        Op::DrawIndexedIndirect {
            primitive,
            ty,
            buffer,
            offset,
            arguments,
            arguments_offset,
        } => {
            msg!(encoder, "drawIndexedPrimitives:indexType:indexBuffer:indexBufferOffset:indirectBuffer:indirectBufferOffset:",
                primitive => u64, ty => u64, buffer => Id, offset => usize, arguments => Id, arguments_offset => usize; ())
        }
        Op::DrawPatches {
            points,
            start,
            count,
            indices,
            indices_offset,
            instances,
            base_instance,
        } => {
            msg!(encoder, "drawPatches:patchStart:patchCount:patchIndexBuffer:patchIndexBufferOffset:instanceCount:baseInstance:",
                points => usize, start => usize, count => usize, indices => Id, indices_offset => usize,
                instances => usize, base_instance => usize; ())
        }
        Op::ComputePipeline(state) => {
            msg!(encoder, "setComputePipelineState:", state => Id; ())
        }
        Op::DispatchThreads(grid, group) => {
            msg!(encoder, "dispatchThreads:threadsPerThreadgroup:", grid => MTLSize, group => MTLSize; ())
        }
        Op::DispatchGroups(groups, group) => {
            msg!(encoder, "dispatchThreadgroups:threadsPerThreadgroup:", groups => MTLSize, group => MTLSize; ())
        }
        Op::DispatchIndirect(arguments, offset, group) => {
            msg!(encoder, "dispatchThreadgroupsWithIndirectBuffer:indirectBufferOffset:threadsPerThreadgroup:",
                arguments => Id, offset => usize, group => MTLSize; ())
        }
        Op::GenerateMipmaps(texture) => {
            msg!(encoder, "generateMipmapsForTexture:", texture => Id; ())
        }
        Op::Copy(i) => unsafe { send_copy(encoder, &pass.copies[i]) },
    }
}

unsafe fn send_copy(encoder: Id, copy: &Copy) {
    match *copy {
        Copy::Buffers {
            from,
            from_offset,
            to,
            to_offset,
            size,
        } => {
            msg!(encoder, "copyFromBuffer:sourceOffset:toBuffer:destinationOffset:size:",
                from => Id, from_offset => usize, to => Id, to_offset => usize, size => usize; ())
        }
        Copy::BufferToTexture {
            from,
            offset,
            row,
            image,
            size,
            to,
            slice,
            level,
            origin,
            options,
        } => match options {
            Some(options) => {
                msg!(encoder, "copyFromBuffer:sourceOffset:sourceBytesPerRow:sourceBytesPerImage:sourceSize:toTexture:destinationSlice:destinationLevel:destinationOrigin:options:",
                    from => Id, offset => usize, row => usize, image => usize, size => MTLSize,
                    to => Id, slice => usize, level => usize, origin => MTLOrigin, options => u64; ())
            }
            None => {
                msg!(encoder, "copyFromBuffer:sourceOffset:sourceBytesPerRow:sourceBytesPerImage:sourceSize:toTexture:destinationSlice:destinationLevel:destinationOrigin:",
                    from => Id, offset => usize, row => usize, image => usize, size => MTLSize,
                    to => Id, slice => usize, level => usize, origin => MTLOrigin; ())
            }
        },
        Copy::Textures {
            from,
            from_slice,
            from_level,
            from_origin,
            size,
            to,
            to_slice,
            to_level,
            to_origin,
        } => {
            msg!(encoder, "copyFromTexture:sourceSlice:sourceLevel:sourceOrigin:sourceSize:toTexture:destinationSlice:destinationLevel:destinationOrigin:",
                from => Id, from_slice => usize, from_level => usize, from_origin => MTLOrigin, size => MTLSize,
                to => Id, to_slice => usize, to_level => usize, to_origin => MTLOrigin; ())
        }
        Copy::TextureToBuffer {
            from,
            slice,
            level,
            origin,
            size,
            to,
            offset,
            row,
            image,
            options,
        } => match options {
            Some(options) => {
                msg!(encoder, "copyFromTexture:sourceSlice:sourceLevel:sourceOrigin:sourceSize:toBuffer:destinationOffset:destinationBytesPerRow:destinationBytesPerImage:options:",
                    from => Id, slice => usize, level => usize, origin => MTLOrigin, size => MTLSize,
                    to => Id, offset => usize, row => usize, image => usize, options => u64; ())
            }
            None => {
                msg!(encoder, "copyFromTexture:sourceSlice:sourceLevel:sourceOrigin:sourceSize:toBuffer:destinationOffset:destinationBytesPerRow:destinationBytesPerImage:",
                    from => Id, slice => usize, level => usize, origin => MTLOrigin, size => MTLSize,
                    to => Id, offset => usize, row => usize, image => usize; ())
            }
        },
    }
}

// ---- The recorder ----

/// Where a recorder keeps the pass it records into.
unsafe fn recording(recorder: Id) -> *mut *mut PassRecord {
    static OFFSET: OnceLock<isize> = OnceLock::new();
    let offset = *OFFSET.get_or_init(|| unsafe {
        let ivar = class_getInstanceVariable(recorder_class(), c"pass".as_ptr());
        ivar_getOffset(ivar)
    });
    unsafe { recorder.byte_offset(offset).cast() }
}

fn push(recorder: Id, op: impl FnOnce(&mut PassRecord) -> Op) {
    match unsafe { (*recording(recorder)).as_mut() } {
        Some(pass) => {
            let op = op(pass);
            pass.ops.push(op);
        }
        None => log_once("an encoder message came with no pass recording"),
    }
}

extern "C" fn set_pipeline(this: Id, _: Id, state: Id) {
    push(this, |p| Op::Pipeline(p.keep(state)));
}

extern "C" fn set_depth_stencil(this: Id, _: Id, state: Id) {
    push(this, |p| Op::DepthStencil(p.keep(state)));
}

fn buffer(this: Id, stage: u8, buffer: Id, offset: usize, index: usize) {
    push(this, |p| Op::Buffer {
        stage,
        buffer: p.keep(buffer),
        offset,
        index,
    });
}

extern "C" fn set_vertex_buffer(this: Id, _: Id, b: Id, offset: usize, index: usize) {
    buffer(this, VERTEX, b, offset, index);
}

extern "C" fn set_fragment_buffer(this: Id, _: Id, b: Id, offset: usize, index: usize) {
    buffer(this, FRAGMENT, b, offset, index);
}

extern "C" fn set_buffer(this: Id, _: Id, b: Id, offset: usize, index: usize) {
    buffer(this, COMPUTE, b, offset, index);
}

fn bytes(this: Id, stage: u8, data: *const c_void, length: usize, index: usize) {
    push(this, |p| Op::Bytes {
        stage,
        start: p.bytes(data, length),
        length,
        index,
    });
}

extern "C" fn set_vertex_bytes(this: Id, _: Id, data: *const c_void, length: usize, index: usize) {
    bytes(this, VERTEX, data, length, index);
}

extern "C" fn set_fragment_bytes(
    this: Id,
    _: Id,
    data: *const c_void,
    length: usize,
    index: usize,
) {
    bytes(this, FRAGMENT, data, length, index);
}

extern "C" fn set_bytes(this: Id, _: Id, data: *const c_void, length: usize, index: usize) {
    bytes(this, COMPUTE, data, length, index);
}

fn texture(this: Id, stage: u8, texture: Id, index: usize) {
    push(this, |p| Op::Texture {
        stage,
        texture: p.keep(texture),
        index,
    });
}

extern "C" fn set_vertex_texture(this: Id, _: Id, t: Id, index: usize) {
    texture(this, VERTEX, t, index);
}

extern "C" fn set_fragment_texture(this: Id, _: Id, t: Id, index: usize) {
    texture(this, FRAGMENT, t, index);
}

extern "C" fn set_texture(this: Id, _: Id, t: Id, index: usize) {
    texture(this, COMPUTE, t, index);
}

fn sampler(this: Id, stage: u8, sampler: Id, index: usize) {
    push(this, |p| Op::Sampler {
        stage,
        sampler: p.keep(sampler),
        index,
    });
}

extern "C" fn set_vertex_sampler(this: Id, _: Id, s: Id, index: usize) {
    sampler(this, VERTEX, s, index);
}

extern "C" fn set_fragment_sampler(this: Id, _: Id, s: Id, index: usize) {
    sampler(this, FRAGMENT, s, index);
}

extern "C" fn set_sampler(this: Id, _: Id, s: Id, index: usize) {
    sampler(this, COMPUTE, s, index);
}

extern "C" fn set_viewport(this: Id, _: Id, viewport: MTLViewport) {
    push(this, |_| Op::Viewport(viewport));
}

extern "C" fn set_scissor(this: Id, _: Id, rect: MTLScissorRect) {
    push(this, |_| Op::Scissor(rect));
}

extern "C" fn set_fill_mode(this: Id, _: Id, mode: u64) {
    push(this, |_| Op::FillMode(mode));
}

extern "C" fn set_cull(this: Id, _: Id, mode: u64) {
    push(this, |_| Op::Cull(mode));
}

extern "C" fn set_winding(this: Id, _: Id, winding: u64) {
    push(this, |_| Op::Winding(winding));
}

extern "C" fn set_depth_clip(this: Id, _: Id, mode: u64) {
    push(this, |_| Op::DepthClip(mode));
}

extern "C" fn set_stencil_reference(this: Id, _: Id, value: u32) {
    push(this, |_| Op::StencilReference(value));
}

extern "C" fn set_blend_color(this: Id, _: Id, r: f32, g: f32, b: f32, a: f32) {
    push(this, |_| Op::BlendColor([r, g, b, a]));
}

extern "C" fn set_depth_bias(this: Id, _: Id, bias: f32, slope: f32, clamp: f32) {
    push(this, |_| Op::DepthBias([bias, slope, clamp]));
}

extern "C" fn set_visibility(this: Id, _: Id, mode: u64, offset: usize) {
    push(this, |_| Op::Visibility(mode, offset));
}

extern "C" fn set_tessellation_factors(this: Id, _: Id, b: Id, offset: usize, stride: usize) {
    push(this, |p| Op::TessellationFactors(p.keep(b), offset, stride));
}

extern "C" fn draw(this: Id, _: Id, primitive: u64, start: usize, count: usize) {
    push(this, |_| Op::Draw {
        primitive,
        start,
        count,
    });
}

extern "C" fn draw_instanced(
    this: Id,
    _: Id,
    primitive: u64,
    start: usize,
    count: usize,
    instances: usize,
    base_instance: usize,
) {
    push(this, |_| Op::DrawInstanced {
        primitive,
        start,
        count,
        instances,
        base_instance,
    });
}

#[allow(clippy::too_many_arguments)]
extern "C" fn draw_indexed(
    this: Id,
    _: Id,
    primitive: u64,
    count: usize,
    ty: u64,
    buffer: Id,
    offset: usize,
    instances: usize,
    base_vertex: isize,
    base_instance: usize,
) {
    push(this, |p| Op::DrawIndexed {
        primitive,
        count,
        ty,
        buffer: p.keep(buffer),
        offset,
        instances,
        base_vertex,
        base_instance,
    });
}

extern "C" fn draw_indirect(this: Id, _: Id, primitive: u64, arguments: Id, offset: usize) {
    push(this, |p| Op::DrawIndirect {
        primitive,
        arguments: p.keep(arguments),
        offset,
    });
}

extern "C" fn draw_indexed_indirect(
    this: Id,
    _: Id,
    primitive: u64,
    ty: u64,
    buffer: Id,
    offset: usize,
    arguments: Id,
    arguments_offset: usize,
) {
    push(this, |p| Op::DrawIndexedIndirect {
        primitive,
        ty,
        buffer: p.keep(buffer),
        offset,
        arguments: p.keep(arguments),
        arguments_offset,
    });
}

#[allow(clippy::too_many_arguments)]
extern "C" fn draw_patches(
    this: Id,
    _: Id,
    points: usize,
    start: usize,
    count: usize,
    indices: Id,
    indices_offset: usize,
    instances: usize,
    base_instance: usize,
) {
    push(this, |p| Op::DrawPatches {
        points,
        start,
        count,
        indices: p.keep(indices),
        indices_offset,
        instances,
        base_instance,
    });
}

extern "C" fn set_compute_pipeline(this: Id, _: Id, state: Id) {
    push(this, |p| Op::ComputePipeline(p.keep(state)));
}

extern "C" fn dispatch_threads(this: Id, _: Id, grid: MTLSize, group: MTLSize) {
    push(this, |_| Op::DispatchThreads(grid, group));
}

extern "C" fn dispatch_groups(this: Id, _: Id, groups: MTLSize, group: MTLSize) {
    push(this, |_| Op::DispatchGroups(groups, group));
}

extern "C" fn dispatch_indirect(this: Id, _: Id, arguments: Id, offset: usize, group: MTLSize) {
    push(this, |p| {
        Op::DispatchIndirect(p.keep(arguments), offset, group)
    });
}

extern "C" fn generate_mipmaps(this: Id, _: Id, texture: Id) {
    push(this, |p| Op::GenerateMipmaps(p.keep(texture)));
}

extern "C" fn copy_buffers(
    this: Id,
    _: Id,
    from: Id,
    from_offset: usize,
    to: Id,
    to_offset: usize,
    size: usize,
) {
    push(this, |p| {
        let copy = Copy::Buffers {
            from: p.keep(from),
            from_offset,
            to: p.keep(to),
            to_offset,
            size,
        };
        p.copy(copy)
    });
}

#[allow(clippy::too_many_arguments)]
fn buffer_to_texture(
    this: Id,
    (from, offset, row, image, size): (Id, usize, usize, usize, MTLSize),
    (to, slice, level, origin): (Id, usize, usize, MTLOrigin),
    options: Option<u64>,
) {
    push(this, |p| {
        let copy = Copy::BufferToTexture {
            from: p.keep(from),
            offset,
            row,
            image,
            size,
            to: p.keep(to),
            slice,
            level,
            origin,
            options,
        };
        p.copy(copy)
    });
}

#[allow(clippy::too_many_arguments)]
extern "C" fn copy_buffer_to_texture(
    this: Id,
    _: Id,
    from: Id,
    offset: usize,
    row: usize,
    image: usize,
    size: MTLSize,
    to: Id,
    slice: usize,
    level: usize,
    origin: MTLOrigin,
) {
    buffer_to_texture(
        this,
        (from, offset, row, image, size),
        (to, slice, level, origin),
        None,
    );
}

#[allow(clippy::too_many_arguments)]
extern "C" fn copy_buffer_to_texture_with(
    this: Id,
    _: Id,
    from: Id,
    offset: usize,
    row: usize,
    image: usize,
    size: MTLSize,
    to: Id,
    slice: usize,
    level: usize,
    origin: MTLOrigin,
    options: u64,
) {
    buffer_to_texture(
        this,
        (from, offset, row, image, size),
        (to, slice, level, origin),
        Some(options),
    );
}

#[allow(clippy::too_many_arguments)]
extern "C" fn copy_textures(
    this: Id,
    _: Id,
    from: Id,
    from_slice: usize,
    from_level: usize,
    from_origin: MTLOrigin,
    size: MTLSize,
    to: Id,
    to_slice: usize,
    to_level: usize,
    to_origin: MTLOrigin,
) {
    push(this, |p| {
        let copy = Copy::Textures {
            from: p.keep(from),
            from_slice,
            from_level,
            from_origin,
            size,
            to: p.keep(to),
            to_slice,
            to_level,
            to_origin,
        };
        p.copy(copy)
    });
}

fn texture_to_buffer(
    this: Id,
    (from, slice, level, origin, size): (Id, usize, usize, MTLOrigin, MTLSize),
    (to, offset, row, image): (Id, usize, usize, usize),
    options: Option<u64>,
) {
    push(this, |p| {
        let copy = Copy::TextureToBuffer {
            from: p.keep(from),
            slice,
            level,
            origin,
            size,
            to: p.keep(to),
            offset,
            row,
            image,
            options,
        };
        p.copy(copy)
    });
}

#[allow(clippy::too_many_arguments)]
extern "C" fn copy_texture_to_buffer(
    this: Id,
    _: Id,
    from: Id,
    slice: usize,
    level: usize,
    origin: MTLOrigin,
    size: MTLSize,
    to: Id,
    offset: usize,
    row: usize,
    image: usize,
) {
    texture_to_buffer(
        this,
        (from, slice, level, origin, size),
        (to, offset, row, image),
        None,
    );
}

#[allow(clippy::too_many_arguments)]
extern "C" fn copy_texture_to_buffer_with(
    this: Id,
    _: Id,
    from: Id,
    slice: usize,
    level: usize,
    origin: MTLOrigin,
    size: MTLSize,
    to: Id,
    offset: usize,
    row: usize,
    image: usize,
    options: u64,
) {
    texture_to_buffer(
        this,
        (from, slice, level, origin, size),
        (to, offset, row, image),
        Some(options),
    );
}

/// The pass ends when the encoding thread sends it, not here.
extern "C" fn end_encoding(_: Id, _: Id) {}

/// The recorder's class, made the first time it's needed. It answers the
/// encoder messages the encoding thread sends, with their types.
fn recorder_class() -> Id {
    static CLASS: OnceLock<usize> = OnceLock::new();
    // SAFETY: each method's type is the one the encoding thread sends its
    // message with.
    *CLASS.get_or_init(|| unsafe {
        let new = objc_allocateClassPair(class("NSObject"), c"JustOnMacRecorder".as_ptr(), 0);
        let size = size_of::<*mut PassRecord>();
        class_addIvar(
            new,
            c"pass".as_ptr(),
            size,
            size.trailing_zeros() as u8,
            c"^v".as_ptr(),
        );
        let methods: &[(&str, *const c_void, &CStr)] = &[
            ("setRenderPipelineState:", set_pipeline as *const c_void, c"v@:@"),
            ("setDepthStencilState:", set_depth_stencil as *const c_void, c"v@:@"),
            ("setVertexBuffer:offset:atIndex:", set_vertex_buffer as *const c_void, c"v@:@QQ"),
            ("setFragmentBuffer:offset:atIndex:", set_fragment_buffer as *const c_void, c"v@:@QQ"),
            ("setBuffer:offset:atIndex:", set_buffer as *const c_void, c"v@:@QQ"),
            ("setVertexBytes:length:atIndex:", set_vertex_bytes as *const c_void, c"v@:^vQQ"),
            ("setFragmentBytes:length:atIndex:", set_fragment_bytes as *const c_void, c"v@:^vQQ"),
            ("setBytes:length:atIndex:", set_bytes as *const c_void, c"v@:^vQQ"),
            ("setVertexTexture:atIndex:", set_vertex_texture as *const c_void, c"v@:@Q"),
            ("setFragmentTexture:atIndex:", set_fragment_texture as *const c_void, c"v@:@Q"),
            ("setTexture:atIndex:", set_texture as *const c_void, c"v@:@Q"),
            ("setVertexSamplerState:atIndex:", set_vertex_sampler as *const c_void, c"v@:@Q"),
            ("setFragmentSamplerState:atIndex:", set_fragment_sampler as *const c_void, c"v@:@Q"),
            ("setSamplerState:atIndex:", set_sampler as *const c_void, c"v@:@Q"),
            ("setViewport:", set_viewport as *const c_void, c"v@:{MTLViewport=dddddd}"),
            ("setScissorRect:", set_scissor as *const c_void, c"v@:{MTLScissorRect=QQQQ}"),
            ("setTriangleFillMode:", set_fill_mode as *const c_void, c"v@:Q"),
            ("setCullMode:", set_cull as *const c_void, c"v@:Q"),
            ("setFrontFacingWinding:", set_winding as *const c_void, c"v@:Q"),
            ("setDepthClipMode:", set_depth_clip as *const c_void, c"v@:Q"),
            ("setStencilReferenceValue:", set_stencil_reference as *const c_void, c"v@:I"),
            ("setBlendColorRed:green:blue:alpha:", set_blend_color as *const c_void, c"v@:ffff"),
            ("setDepthBias:slopeScale:clamp:", set_depth_bias as *const c_void, c"v@:fff"),
            ("setVisibilityResultMode:offset:", set_visibility as *const c_void, c"v@:QQ"),
            (
                "setTessellationFactorBuffer:offset:instanceStride:",
                set_tessellation_factors as *const c_void,
                c"v@:@QQ",
            ),
            ("drawPrimitives:vertexStart:vertexCount:", draw as *const c_void, c"v@:QQQ"),
            (
                "drawPrimitives:vertexStart:vertexCount:instanceCount:baseInstance:",
                draw_instanced as *const c_void,
                c"v@:QQQQQ",
            ),
            (
                "drawIndexedPrimitives:indexCount:indexType:indexBuffer:indexBufferOffset:instanceCount:baseVertex:baseInstance:",
                draw_indexed as *const c_void,
                c"v@:QQQ@QQqQ",
            ),
            (
                "drawPrimitives:indirectBuffer:indirectBufferOffset:",
                draw_indirect as *const c_void,
                c"v@:Q@Q",
            ),
            (
                "drawIndexedPrimitives:indexType:indexBuffer:indexBufferOffset:indirectBuffer:indirectBufferOffset:",
                draw_indexed_indirect as *const c_void,
                c"v@:QQ@Q@Q",
            ),
            (
                "drawPatches:patchStart:patchCount:patchIndexBuffer:patchIndexBufferOffset:instanceCount:baseInstance:",
                draw_patches as *const c_void,
                c"v@:QQQ@QQQ",
            ),
            ("setComputePipelineState:", set_compute_pipeline as *const c_void, c"v@:@"),
            (
                "dispatchThreads:threadsPerThreadgroup:",
                dispatch_threads as *const c_void,
                c"v@:{MTLSize=QQQ}{MTLSize=QQQ}",
            ),
            (
                "dispatchThreadgroups:threadsPerThreadgroup:",
                dispatch_groups as *const c_void,
                c"v@:{MTLSize=QQQ}{MTLSize=QQQ}",
            ),
            (
                "dispatchThreadgroupsWithIndirectBuffer:indirectBufferOffset:threadsPerThreadgroup:",
                dispatch_indirect as *const c_void,
                c"v@:@Q{MTLSize=QQQ}",
            ),
            ("generateMipmapsForTexture:", generate_mipmaps as *const c_void, c"v@:@"),
            (
                "copyFromBuffer:sourceOffset:toBuffer:destinationOffset:size:",
                copy_buffers as *const c_void,
                c"v@:@Q@QQ",
            ),
            (
                "copyFromBuffer:sourceOffset:sourceBytesPerRow:sourceBytesPerImage:sourceSize:toTexture:destinationSlice:destinationLevel:destinationOrigin:",
                copy_buffer_to_texture as *const c_void,
                c"v@:@QQQ{MTLSize=QQQ}@QQ{MTLOrigin=QQQ}",
            ),
            (
                "copyFromBuffer:sourceOffset:sourceBytesPerRow:sourceBytesPerImage:sourceSize:toTexture:destinationSlice:destinationLevel:destinationOrigin:options:",
                copy_buffer_to_texture_with as *const c_void,
                c"v@:@QQQ{MTLSize=QQQ}@QQ{MTLOrigin=QQQ}Q",
            ),
            (
                "copyFromTexture:sourceSlice:sourceLevel:sourceOrigin:sourceSize:toTexture:destinationSlice:destinationLevel:destinationOrigin:",
                copy_textures as *const c_void,
                c"v@:@QQ{MTLOrigin=QQQ}{MTLSize=QQQ}@QQ{MTLOrigin=QQQ}",
            ),
            (
                "copyFromTexture:sourceSlice:sourceLevel:sourceOrigin:sourceSize:toBuffer:destinationOffset:destinationBytesPerRow:destinationBytesPerImage:",
                copy_texture_to_buffer as *const c_void,
                c"v@:@QQ{MTLOrigin=QQQ}{MTLSize=QQQ}@QQQ",
            ),
            (
                "copyFromTexture:sourceSlice:sourceLevel:sourceOrigin:sourceSize:toBuffer:destinationOffset:destinationBytesPerRow:destinationBytesPerImage:options:",
                copy_texture_to_buffer_with as *const c_void,
                c"v@:@QQ{MTLOrigin=QQQ}{MTLSize=QQQ}@QQQQ",
            ),
            ("endEncoding", end_encoding as *const c_void, c"v@:"),
        ];
        for &(name, method, types) in methods {
            class_addMethod(new, selector(name), method, types.as_ptr());
        }
        objc_registerClassPair(new);
        new as usize
    }) as Id
}
