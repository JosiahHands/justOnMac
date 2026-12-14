//! A Windows program that checks exceptions and unwinding: RaiseException,
//! crashes turned into exceptions, frame handlers found through the unwind
//! tables, RtlUnwindEx, termination handlers, vectored handlers, stack walks,
//! the C++-style "consolidate" unwind, and the unhandled exception filter.
//! It exits with 0 if everything is right, or the number of the first wrong
//! check. Its last argument chooses what it does.

#![no_std]
#![no_main]

mod common;

use common::*;
use core::arch::global_asm;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering::SeqCst};

// Functions with Windows unwind information, written by hand so the tests
// control exactly what the unwinder sees.
global_asm!(
    r#"
    .text

    # u64 seh_try(fn(usize) -> u64, usize): calls the function. Its handler,
    # seh_test_handler, can catch an exception by unwinding to seh_try_done.
    .globl seh_try
    .def seh_try; .scl 2; .type 32; .endef
    .seh_proc seh_try
seh_try:
    push %rbp
    .seh_pushreg %rbp
    push %rbx
    .seh_pushreg %rbx
    sub $40, %rsp
    .seh_stackalloc 40
    .seh_endprologue
    mov %rcx, %rax
    mov %rdx, %rcx
    call *%rax
    nop
    .globl seh_try_done
seh_try_done:
    add $40, %rsp
    pop %rbx
    pop %rbp
    ret
    .seh_handler seh_test_handler, @except, @unwind
    .seh_handlerdata
    .rva seh_try_done
    .text
    .seh_endproc

    # u64 seh_finally(fn(usize) -> u64, usize): its handler only runs while
    # unwinding, like a __finally block.
    .globl seh_finally
    .def seh_finally; .scl 2; .type 32; .endef
    .seh_proc seh_finally
seh_finally:
    push %rbp
    .seh_pushreg %rbp
    sub $32, %rsp
    .seh_stackalloc 32
    .seh_endprologue
    mov %rcx, %rax
    mov %rdx, %rcx
    call *%rax
    nop
    add $32, %rsp
    pop %rbp
    ret
    .seh_handler seh_finally_handler, @unwind
    .seh_endproc

    # u64 check_nonvolatile(fn, arg): sets every callee-saved register, calls
    # seh_try(fn, arg), and returns a bit for each register that changed.
    .globl check_nonvolatile
    .def check_nonvolatile; .scl 2; .type 32; .endef
    .seh_proc check_nonvolatile
check_nonvolatile:
    push %rbx
    .seh_pushreg %rbx
    push %rsi
    .seh_pushreg %rsi
    push %rdi
    .seh_pushreg %rdi
    push %r12
    .seh_pushreg %r12
    push %r13
    .seh_pushreg %r13
    push %r14
    .seh_pushreg %r14
    push %r15
    .seh_pushreg %r15
    sub $48, %rsp
    .seh_stackalloc 48
    movaps %xmm6, 32(%rsp)
    .seh_savexmm %xmm6, 32
    .seh_endprologue
    mov $0x1111, %rbx
    mov $0x2222, %rsi
    mov $0x3333, %rdi
    mov $0x4444, %r12
    mov $0x5555, %r13
    mov $0x6666, %r14
    mov $0x7777, %r15
    mov $0x8888, %eax
    movq %rax, %xmm6
    call seh_try
    xor %r8d, %r8d
    cmp $0x1111, %rbx
    je 1f
    or $1, %r8
1:  cmp $0x2222, %rsi
    je 1f
    or $2, %r8
1:  cmp $0x3333, %rdi
    je 1f
    or $4, %r8
1:  cmp $0x4444, %r12
    je 1f
    or $8, %r8
1:  cmp $0x5555, %r13
    je 1f
    or $16, %r8
1:  cmp $0x6666, %r14
    je 1f
    or $32, %r8
1:  cmp $0x7777, %r15
    je 1f
    or $64, %r8
1:  movq %xmm6, %r9
    cmp $0x8888, %r9
    je 1f
    or $128, %r8
1:  mov %r8, %rax
    movaps 32(%rsp), %xmm6
    add $48, %rsp
    pop %r15
    pop %r14
    pop %r13
    pop %r12
    pop %rdi
    pop %rsi
    pop %rbx
    ret
    .seh_endproc

    # Saves and changes every callee-saved register, then raises an
    # exception. Unwinding has to put them back from where this saved them.
    .globl clobber_and_raise
    .def clobber_and_raise; .scl 2; .type 32; .endef
    .seh_proc clobber_and_raise
clobber_and_raise:
    push %rbx
    .seh_pushreg %rbx
    push %rsi
    .seh_pushreg %rsi
    push %rdi
    .seh_pushreg %rdi
    push %r12
    .seh_pushreg %r12
    push %r13
    .seh_pushreg %r13
    push %r14
    .seh_pushreg %r14
    push %r15
    .seh_pushreg %r15
    sub $48, %rsp
    .seh_stackalloc 48
    movaps %xmm6, 32(%rsp)
    .seh_savexmm %xmm6, 32
    .seh_endprologue
    mov $-1, %rbx
    mov $-1, %rsi
    mov $-1, %rdi
    mov $-1, %r12
    mov $-1, %r13
    mov $-1, %r14
    mov $-1, %r15
    pcmpeqd %xmm6, %xmm6
    mov $0xe0000001, %ecx
    xor %edx, %edx
    xor %r8d, %r8d
    xor %r9d, %r9d
    call *__imp_RaiseException(%rip)
    nop
    movaps 32(%rsp), %xmm6
    add $48, %rsp
    pop %r15
    pop %r14
    pop %r13
    pop %r12
    pop %rdi
    pop %rsi
    pop %rbx
    ret
    .seh_endproc

    # Crashes, in functions without unwind information (leaf functions).
    .globl av_read
av_read:
    .globl av_read_at
av_read_at:
    movq 0x10, %rax
    ret

    .globl av_write
av_write:
    .globl av_write_at
av_write_at:
    movq $1, 0x20
    ret

    .globl divide_by_zero
divide_by_zero:
    xor %edx, %edx
    mov $1, %eax
    xor %ecx, %ecx
    .globl divide_at
divide_at:
    div %ecx
    ret

    .globl breakpoint
breakpoint:
    .globl breakpoint_at
breakpoint_at:
    int3
    ret

    .globl illegal
illegal:
    .globl illegal_at
illegal_at:
    ud2
    ret

    # Calls a null function pointer.
    .globl call_null
call_null:
    xor %eax, %eax
    call *%rax
    ret

    # A thread's start function that jumps to a null function pointer, as
    # a tail call does.
    .globl jump_null
jump_null:
    xor %eax, %eax
    jmp *%rax

    # Returns what's at address 0x10; a vectored handler makes that 99.
    .globl av_fixed
av_fixed:
    .globl av_fixed_at
av_fixed_at:
    movq 0x10, %rax
    ret

    # u64 c_try(fn(usize) -> u64, usize): like C's __try around fn(arg),
    # with __except (EXCEPTION_EXECUTE_HANDLER), using the C runtime's __C_specific_handler, which is Rust code. It
    # returns the exception's code if it catches one.
    .globl c_try
    .def c_try; .scl 2; .type 32; .endef
    .seh_proc c_try
c_try:
    push %rbp
    .seh_pushreg %rbp
    sub $32, %rsp
    .seh_stackalloc 32
    .seh_endprologue
    mov %rcx, %rax
    mov %rdx, %rcx
c_try_begin:
    call *%rax
    nop
c_try_end:
    add $32, %rsp
    pop %rbp
    ret
c_try_except:
    add $32, %rsp
    pop %rbp
    ret
    .seh_handler __C_specific_handler, @except
    .seh_handlerdata
    .long 1
    .rva c_try_begin
    .rva c_try_end
    .long 1
    .rva c_try_except
    .text
    .seh_endproc
"#,
    options(att_syntax)
);

#[link(name = "kernel32", kind = "raw-dylib")]
unsafe extern "system" {
    // These are kernel32.rs's, not the loader's.
    fn CreateThread(
        attributes: usize,
        stack: usize,
        start: unsafe extern "system" fn(usize) -> u32,
        parameter: usize,
        flags: u32,
        id: *mut u32,
    ) -> usize;
    fn WaitForSingleObject(handle: usize, timeout: u32) -> u32;
}

#[link(name = "msvcrt", kind = "raw-dylib")]
unsafe extern "C" {
    /// The C runtime's handler for `__try`, which c_try uses.
    fn __C_specific_handler();
}

#[used]
static C_SPECIFIC_HANDLER: unsafe extern "C" fn() = __C_specific_handler;

unsafe extern "system" {
    fn seh_try(function: unsafe extern "system" fn(usize) -> u64, argument: usize) -> u64;
    fn c_try(function: unsafe extern "system" fn(usize) -> u64, argument: usize) -> u64;
    fn seh_finally(function: unsafe extern "system" fn(usize) -> u64, argument: usize) -> u64;
    fn check_nonvolatile(function: unsafe extern "system" fn(usize) -> u64, argument: usize)
    -> u64;
    fn clobber_and_raise(argument: usize) -> u64;
    fn av_read(argument: usize) -> u64;
    fn av_write(argument: usize) -> u64;
    fn divide_by_zero(argument: usize) -> u64;
    fn breakpoint(argument: usize) -> u64;
    fn illegal(argument: usize) -> u64;
    fn av_fixed(argument: usize) -> u64;
    fn call_null(argument: usize) -> u64;
    fn jump_null(argument: usize) -> u32;
    static seh_try_done: u8;
    static av_read_at: u8;
    static av_write_at: u8;
    static divide_at: u8;
    static breakpoint_at: u8;
    static illegal_at: u8;
    static av_fixed_at: u8;
}

unsafe extern "C" {
    static __ImageBase: u8;
}

/// What seh_test_handler does with an exception.
static ACTION: AtomicU32 = AtomicU32::new(CATCH);
const CATCH: u32 = 0;
const CONTINUE: u32 = 1;
const CONSOLIDATE: u32 = 2;

/// What the handlers saw.
static CODE: AtomicU32 = AtomicU32::new(0);
static FLAGS: AtomicU32 = AtomicU32::new(0);
static ADDRESS: AtomicUsize = AtomicUsize::new(0);
static COUNT: AtomicU32 = AtomicU32::new(0);
static INFO: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];
static UNWIND_CALLS: AtomicU32 = AtomicU32::new(0);
static UNWIND_FLAGS: AtomicU32 = AtomicU32::new(0);
static FINALLY_CALLS: AtomicU32 = AtomicU32::new(0);
static FINALLY_FLAGS: AtomicU32 = AtomicU32::new(0);
static CONSOLIDATED: AtomicU32 = AtomicU32::new(0);

const CAUGHT: usize = 0xca;

#[unsafe(no_mangle)]
pub unsafe extern "system" fn seh_test_handler(
    record: *mut ExceptionRecord,
    frame: usize,
    _context: *mut Context,
    dispatch: *mut DispatcherContext,
) -> u32 {
    unsafe {
        let record_ref = &*record;
        if record_ref.flags & EXCEPTION_UNWINDING != 0 {
            UNWIND_CALLS.fetch_add(1, SeqCst);
            UNWIND_FLAGS.store(record_ref.flags, SeqCst);
            return 1;
        }
        CODE.store(record_ref.code, SeqCst);
        FLAGS.store(record_ref.flags, SeqCst);
        ADDRESS.store(record_ref.address, SeqCst);
        COUNT.store(record_ref.count, SeqCst);
        INFO[0].store(record_ref.info[0], SeqCst);
        INFO[1].store(record_ref.info[1], SeqCst);
        let dispatch = &*dispatch;
        let target = dispatch.image_base + read::<u32>(dispatch.handler_data) as usize;
        match ACTION.load(SeqCst) {
            CONTINUE => 0,
            CONSOLIDATE => {
                let mut consolidate = ExceptionRecord {
                    code: 0x8000_0029,
                    flags: 0,
                    next: 0,
                    address: 0,
                    count: 2,
                    info: [0; 15],
                };
                consolidate.info[0] = consolidate_callback as *const () as usize;
                consolidate.info[1] = target;
                RtlUnwindEx(
                    frame,
                    target,
                    &mut consolidate,
                    CAUGHT,
                    dispatch.context_record,
                    dispatch.history_table,
                );
                ExitProcess(200)
            }
            _ => {
                RtlUnwindEx(
                    frame,
                    target,
                    record,
                    CAUGHT,
                    dispatch.context_record,
                    dispatch.history_table,
                );
                ExitProcess(201)
            }
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn seh_finally_handler(
    record: *mut ExceptionRecord,
    _frame: usize,
    _context: *mut Context,
    _dispatch: *mut DispatcherContext,
) -> u32 {
    unsafe {
        FINALLY_CALLS.fetch_add(1, SeqCst);
        FINALLY_FLAGS.store((*record).flags, SeqCst);
    }
    1
}

/// Runs the "catch block" for the consolidate test. The stack must unwind
/// from here to seh_try, as it would from a C++ catch block on Windows.
unsafe extern "system" fn consolidate_callback(record: *mut ExceptionRecord) -> usize {
    unsafe {
        CONSOLIDATED.fetch_add(1, SeqCst);
        if walk_finds(&raw const seh_try_done as usize) {
            CONSOLIDATED.fetch_add(10, SeqCst);
        }
        // An exception in a catch block works too.
        ACTION.store(CATCH, SeqCst);
        if seh_try(raise, 7) == CAUGHT as u64 {
            CONSOLIDATED.fetch_add(100, SeqCst);
        }
        (*record).info[1]
    }
}

unsafe extern "system" fn raise(argument: usize) -> u64 {
    let arguments = [argument, argument * 2];
    unsafe { RaiseException(0xe000_1234, 0, 2, arguments.as_ptr()) };
    0x5555
}

unsafe extern "system" fn no_exception(_: usize) -> u64 {
    0x77
}

unsafe extern "system" fn raise_inside_finally(argument: usize) -> u64 {
    unsafe { seh_finally(raise, argument) }
}

#[inline(never)]
unsafe extern "system" fn deep_crash(depth: usize) -> u64 {
    if core::hint::black_box(depth) == 0 {
        return unsafe { core::ptr::read_volatile(core::hint::black_box(0x30usize) as *const u64) };
    }
    unsafe { deep_crash(depth - 1) + 1 }
}

/// Whether walking the stack from here, with the unwind tables, reaches the
/// function containing `address`.
#[inline(never)]
unsafe fn walk_finds(address: usize) -> bool {
    unsafe {
        let mut base = 0;
        let wanted = RtlLookupFunctionEntry(address, &mut base, 0);
        let mut context: Context = core::mem::zeroed();
        RtlCaptureContext(&mut context);
        for _ in 0..64 {
            let mut image = 0;
            let function = RtlLookupFunctionEntry(context.rip as usize, &mut image, 0);
            if function == 0 {
                return false;
            }
            if function == wanted {
                return true;
            }
            let mut data = 0;
            let mut frame = 0;
            RtlVirtualUnwind(
                0,
                image,
                context.rip as usize,
                function,
                &mut context,
                &mut data,
                &mut frame,
                0,
            );
            if context.rip == 0 {
                return false;
            }
        }
        false
    }
}

unsafe extern "system" fn walk_test(_: usize) -> u64 {
    unsafe {
        let mut trace = [0usize; 16];
        let found = RtlCaptureStackBackTrace(0, 16, trace.as_mut_ptr(), core::ptr::null_mut());
        let mut base = 0;
        let in_program = RtlPcToFileHeader(trace[0], &mut base) == &raw const __ImageBase as usize;
        let finds = walk_finds(&raw const seh_try_done as usize);
        (found as u64) << 8 | u64::from(in_program) << 1 | u64::from(finds)
    }
}

/// Catches an exception and checks what the handler saw.
unsafe fn expect_caught(
    function: unsafe extern "system" fn(usize) -> u64,
    code: u32,
    address: usize,
    failure: u32,
) {
    unsafe {
        CODE.store(0, SeqCst);
        ACTION.store(CATCH, SeqCst);
        check(seh_try(function, 0) == CAUGHT as u64, failure);
        check(CODE.load(SeqCst) == code, failure + 1);
        check(ADDRESS.load(SeqCst) == address, failure + 2);
    }
}

static VECTORED_CALLS: AtomicU32 = AtomicU32::new(0);

unsafe extern "system" fn fix_crash(pointers: *mut ExceptionPointers) -> i32 {
    unsafe {
        let record = &*(*pointers).record;
        let context = &mut *(*pointers).context;
        if record.code != STATUS_ACCESS_VIOLATION
            || record.address != &raw const av_fixed_at as usize
        {
            return 0;
        }
        VECTORED_CALLS.fetch_add(1, SeqCst);
        // `movq 0x10, %rax` is 8 bytes.
        context.rip += 8;
        context.regs[RAX] = 99;
        -1
    }
}

unsafe extern "system" fn continue_raise(pointers: *mut ExceptionPointers) -> i32 {
    unsafe {
        if (*(*pointers).record).code != 0xe000_5555 {
            return 0;
        }
    }
    VECTORED_CALLS.fetch_add(1, SeqCst);
    -1
}

unsafe extern "system" fn filter_exits(pointers: *mut ExceptionPointers) -> i32 {
    unsafe {
        if (*(*pointers).record).code == 0xe000_9999 {
            ExitProcess(77);
        }
    }
    1
}

unsafe extern "system" fn filter_sees_null(pointers: *mut ExceptionPointers) -> i32 {
    unsafe {
        let record = &*(*pointers).record;
        if record.code == STATUS_ACCESS_VIOLATION && record.address == 0 {
            ExitProcess(79);
        }
        ExitProcess(2)
    }
}

unsafe extern "system" fn filter_continues(_: *mut ExceptionPointers) -> i32 {
    -1
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn start(_peb: usize) -> u32 {
    unsafe {
        if last_argument_is("unhandled") {
            SetUnhandledExceptionFilter(Some(filter_exits));
            RaiseException(0xe000_9999, 1, 0, core::ptr::null());
            return 1;
        }
        if last_argument_is("thread-null") {
            // A crash in a thread with no handlers reaches the filter.
            SetUnhandledExceptionFilter(Some(filter_sees_null));
            let thread = CreateThread(0, 0, jump_null, 0, 0, core::ptr::null_mut());
            check(thread != 0, 3);
            WaitForSingleObject(thread, 10_000);
            return 4;
        }
        if last_argument_is("unhandled-continue") {
            SetUnhandledExceptionFilter(Some(filter_continues));
            RaiseException(0xe000_8888, 0, 0, core::ptr::null());
            ExitProcess(78);
        }
        if last_argument_is("c-handler") {
            // The C runtime's handler, which is Rust, catches the exception
            // and unwinds to the __except block.
            check(c_try(raise, 4) == 0xe000_1234, 2);
            check(c_try(deep_crash, 3) == STATUS_ACCESS_VIOLATION as u64, 3);
            // Nothing to catch.
            check(c_try(no_exception, 0) == 0x77, 4);
            return 0;
        }
        if last_argument_is("crash") {
            return core::ptr::read_volatile(core::hint::black_box(8usize) as *const u32);
        }
        check(last_argument_is("seh"), 1);

        // RaiseException, caught by a frame handler that unwinds to its
        // frame. On the way, the target frame's handler is told.
        ACTION.store(CATCH, SeqCst);
        check(seh_try(raise, 21) == CAUGHT as u64, 10);
        check(
            CODE.load(SeqCst) == 0xe000_1234 && FLAGS.load(SeqCst) == 0,
            11,
        );
        check(COUNT.load(SeqCst) == 2, 12);
        check(INFO[0].load(SeqCst) == 21 && INFO[1].load(SeqCst) == 42, 13);
        check(UNWIND_CALLS.load(SeqCst) == 1, 14);
        check(
            UNWIND_FLAGS.load(SeqCst) & (EXCEPTION_UNWINDING | EXCEPTION_TARGET_UNWIND) == 0x22,
            15,
        );

        // Unwinding puts back the registers that inner functions saved.
        check(check_nonvolatile(clobber_and_raise, 0) == 0, 20);
        check(CODE.load(SeqCst) == 0xe000_0001, 21);

        // A termination handler between the two runs only while unwinding.
        check(seh_try(raise_inside_finally, 5) == CAUGHT as u64, 30);
        check(FINALLY_CALLS.load(SeqCst) == 1, 31);
        check(FINALLY_FLAGS.load(SeqCst) & EXCEPTION_UNWINDING != 0, 32);
        check(
            FINALLY_FLAGS.load(SeqCst) & EXCEPTION_TARGET_UNWIND == 0,
            33,
        );

        // A frame handler can continue after RaiseException.
        ACTION.store(CONTINUE, SeqCst);
        check(seh_try(raise, 1) == 0x5555, 40);
        ACTION.store(CATCH, SeqCst);

        // Crashes become exceptions, with Windows' details.
        expect_caught(
            av_read,
            STATUS_ACCESS_VIOLATION,
            &raw const av_read_at as usize,
            50,
        );
        check(
            INFO[0].load(SeqCst) == 0 && INFO[1].load(SeqCst) == 0x10,
            53,
        );
        expect_caught(
            av_write,
            STATUS_ACCESS_VIOLATION,
            &raw const av_write_at as usize,
            54,
        );
        check(
            INFO[0].load(SeqCst) == 1 && INFO[1].load(SeqCst) == 0x20,
            57,
        );
        expect_caught(
            divide_by_zero,
            0xc000_0094,
            &raw const divide_at as usize,
            58,
        );
        expect_caught(
            breakpoint,
            0x8000_0003,
            &raw const breakpoint_at as usize,
            61,
        );
        expect_caught(illegal, 0xc000_001d, &raw const illegal_at as usize, 64);
        // Through frames that Rust made, too.
        check(seh_try(deep_crash, 5) == CAUGHT as u64, 67);
        check(
            CODE.load(SeqCst) == STATUS_ACCESS_VIOLATION && INFO[1].load(SeqCst) == 0x30,
            68,
        );

        // So is a call through a null pointer, which Windows reports as
        // running code at address 0.
        expect_caught(call_null, STATUS_ACCESS_VIOLATION, 0, 76);
        check(INFO[0].load(SeqCst) == 8 && INFO[1].load(SeqCst) == 0, 79);

        // Vectored handlers come first, and can fix a crash.
        let fixer = AddVectoredExceptionHandler(1, fix_crash);
        check(fixer != 0, 70);
        check(av_fixed(0) == 99, 71);
        let continuer = AddVectoredExceptionHandler(0, continue_raise);
        RaiseException(0xe000_5555, 0, 0, core::ptr::null());
        check(VECTORED_CALLS.load(SeqCst) == 2, 72);
        check(RemoveVectoredExceptionHandler(fixer) != 0, 73);
        check(RemoveVectoredExceptionHandler(continuer) != 0, 74);
        check(RemoveVectoredExceptionHandler(continuer) == 0, 75);

        // Walking the stack with the unwind tables.
        let walk = seh_try(walk_test, 0);
        check(walk & 1 == 1, 80);
        check(walk & 2 == 2, 81);
        check(walk >> 8 >= 3, 82);

        // A C++-style catch: the unwind calls a function at the target frame,
        // which says where to continue.
        ACTION.store(CONSOLIDATE, SeqCst);
        check(seh_try(raise, 3) == CAUGHT as u64, 90);
        check(CONSOLIDATED.load(SeqCst) == 111, 91);

        ExitProcess(0)
    }
}
