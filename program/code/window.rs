//! The app's window. There's only one, and it shows questions, progress and
//! the result. It uses AppKit, which is part of macOS, so it needs no
//! libraries. AppKit is written in Objective-C, so this calls it by name.

use std::ffi::{CString, c_char, c_void};
use std::mem::transmute;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use std::{panic, process, ptr, thread};

use just_on_mac::Message;

/// An Objective-C object, class or method name.
type Id = *mut c_void;

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Id;
    fn objc_allocateClassPair(parent: Id, name: *const c_char, extra: usize) -> Id;
    fn objc_registerClassPair(class: Id);
    fn class_addMethod(class: Id, name: Id, method: *const c_void, types: *const c_char) -> bool;
    fn sel_registerName(name: *const c_char) -> Id;
    fn objc_msgSend();
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    static NSFontAttributeName: Id;
    static NSForegroundColorAttributeName: Id;
    static NSLinkAttributeName: Id;
}

unsafe extern "C" {
    static _dispatch_main_q: c_void;
    fn dispatch_sync_f(queue: *const c_void, context: Id, work: extern "C" fn(Id));
}

#[repr(C)]
struct Size(f64, f64);
#[repr(C)]
struct Rect(f64, f64, f64, f64);
#[repr(C)]
struct Insets(f64, f64, f64, f64);
#[repr(C)]
struct Range(usize, usize);

/// Calls an Objective-C method. Each argument and the result need the exact
/// types from Apple's documentation, because nothing else checks them.
macro_rules! send {
    ($object:expr, $name:expr $(, $argument:expr => $type:ty)*) => {
        send!($object, $name $(, $argument => $type)*; Id)
    };
    ($object:expr, $name:expr $(, $argument:expr => $type:ty)*; $result:ty) => {{
        let method: unsafe extern "C" fn(Id, Id $(, $type)*) -> $result =
            transmute(objc_msgSend as *const ());
        method($object, selector($name) $(, $argument)*)
    }};
}

const WIDTH: f64 = 520.0;
const MARGIN: f64 = 24.0;

/// The window and the parts of it that change.
struct Window {
    window: Id,
    content: Id,
    heading: Id,
    text: Id,
    bar: Id,
    progress: Id,
    buttons: Id,
    no: Id,
    yes: Id,
}

// SAFETY: these are only used on the main thread, as AppKit requires.
unsafe impl Send for Window {}
unsafe impl Sync for Window {}

static WINDOW: OnceLock<Window> = OnceLock::new();

/// When the current question was asked, and where to send its answer.
static QUESTION: Mutex<Option<(Instant, Sender<bool>)>> = Mutex::new(None);

/// The names of the no button and, if there is one, the yes button.
type Buttons<'a> = (&'a str, Option<&'a str>);

/// Opens the window and runs `work` in the background, then closes the app.
/// Call this on the main thread.
pub fn run(work: fn()) -> ! {
    // SAFETY: this is the main thread, and each call matches its documentation.
    unsafe {
        let app = send!(class("NSApplication"), "sharedApplication");
        // A regular app, with an icon in the Dock.
        send!(app, "setActivationPolicy:", 0 => isize; bool);
        let window = WINDOW.get_or_init(|| create_window());
        thread::spawn(move || {
            let finished = panic::catch_unwind(work).is_ok();
            process::exit(if finished { 0 } else { 1 })
        });
        send!(window.window, "makeKeyAndOrderFront:", ptr::null_mut() => Id; ());
        send!(app, "activateIgnoringOtherApps:", true => bool; ());
        send!(app, "run"; ());
    }
    process::exit(0)
}

/// Shows what's happening, with a moving bar.
pub fn show(heading: &str, message: Message) {
    on_main_thread(|window| match message {
        // SAFETY: this is the main thread.
        Message::Status(text) => unsafe { fill(window, heading, text, None) },
        Message::Progress(text) => unsafe {
            send!(window.progress, "setStringValue:", string(text) => Id; ());
        },
    });
}

/// Asks a question and waits for the answer. Closing the window means no.
/// Return doesn't press either button, so yes always needs a click.
pub fn ask(heading: &str, text: &str, no: &str, yes: &str) -> bool {
    wait_for_answer(heading, text, (no, Some(yes)))
}

/// Shows a message with one button, and waits for the user to close it.
pub fn tell(heading: &str, text: &str, close: &str) {
    wait_for_answer(heading, text, (close, None));
}

fn wait_for_answer(heading: &str, text: &str, buttons: Buttons) -> bool {
    let (sender, answer) = channel();
    on_main_thread(|window| {
        // SAFETY: this is the main thread.
        unsafe { fill(window, heading, text, Some(buttons)) }
        *QUESTION.lock().unwrap() = Some((Instant::now(), sender));
    });
    answer.recv().unwrap_or(false)
}

fn answer(yes: bool) {
    let mut question = QUESTION.lock().unwrap();
    // The buttons stay in the same place, so a double click could also agree
    // to the next question. Ignore yes until there's been time to see it.
    let too_soon = |asked: &Instant| yes && asked.elapsed() < Duration::from_secs(1);
    if let Some((_, sender)) = question.take_if(|(asked, _)| !too_soon(asked)) {
        let _ = sender.send(yes);
    }
}

extern "C" fn no_clicked(_: Id, _: Id, _: Id) {
    answer(false);
}

extern "C" fn yes_clicked(_: Id, _: Id, _: Id) {
    answer(true);
}

/// The app closes the window itself, when it quits.
extern "C" fn window_should_close(_: Id, _: Id, _: Id) -> bool {
    answer(false);
    false
}

/// Runs `work` on the main thread and waits for it. AppKit only works there.
fn on_main_thread<F: FnOnce(&Window)>(work: F) {
    extern "C" fn run<F: FnOnce(&Window)>(context: Id) {
        // SAFETY: `context` is `work` below, and this only runs once.
        let work = unsafe { (*context.cast::<Option<F>>()).take() };
        if let (Some(work), Some(window)) = (work, WINDOW.get()) {
            work(window);
        }
    }
    let mut work = Some(work);
    // SAFETY: `work` lives until this returns, because this waits for `run`.
    // It must not be called on the main thread, where it would wait forever.
    unsafe {
        dispatch_sync_f(
            &raw const _dispatch_main_q,
            (&raw mut work).cast(),
            run::<F>,
        )
    }
}

/// Creates the window. Nothing here is ever released, because it's all needed
/// until the app quits.
unsafe fn create_window() -> Window {
    unsafe {
        let buttons_class =
            objc_allocateClassPair(class("NSObject"), c"JustOnMacButtons".as_ptr(), 0);
        for (name, method) in [
            ("no:", no_clicked as *const c_void),
            ("yes:", yes_clicked as *const c_void),
        ] {
            class_addMethod(buttons_class, selector(name), method, c"v@:@".as_ptr());
        }
        class_addMethod(
            buttons_class,
            selector("windowShouldClose:"),
            window_should_close as *const c_void,
            c"B@:@".as_ptr(),
        );
        objc_registerClassPair(buttons_class);
        let target = send!(buttons_class, "new");

        let content_width = WIDTH - 2.0 * MARGIN;
        let label = |width: f64| {
            let label = send!(class("NSTextField"), "wrappingLabelWithString:", string("") => Id);
            send!(label, "setPreferredMaxLayoutWidth:", width => f64; ());
            send!(label, "retain")
        };
        let heading = label(content_width);
        let font = send!(class("NSFont"), "boldSystemFontOfSize:", 17.0 => f64);
        send!(heading, "setFont:", font => Id; ());
        let text = label(content_width);
        // Links only work if the text can be selected and has its own styles.
        send!(text, "setAllowsEditingTextAttributes:", true => bool; ());
        let progress = label(content_width);
        let gray = send!(class("NSColor"), "secondaryLabelColor");
        send!(progress, "setTextColor:", gray => Id; ());

        let bar = send!(class("NSProgressIndicator"), "new");
        send!(bar, "setIndeterminate:", true => bool; ());
        set_width(bar, content_width);

        let button = |action: &str| {
            let button = send!(
                class("NSButton"),
                "buttonWithTitle:target:action:",
                string("") => Id,
                target => Id,
                selector(action) => Id
            );
            send!(button, "retain")
        };
        let (no, yes) = (button("no:"), button("yes:"));
        let buttons = send!(class("NSStackView"), "new");
        set_width(buttons, content_width);
        for button in [no, yes] {
            // 3 is the right-hand side.
            send!(buttons, "addView:inGravity:", button => Id, 3 => isize; ());
        }

        let content = send!(class("NSStackView"), "new");
        // 1 is top to bottom, and 5 lines everything up on the left.
        send!(content, "setOrientation:", 1 => isize; ());
        send!(content, "setAlignment:", 5 => isize; ());
        send!(content, "setSpacing:", 14.0 => f64; ());
        let margins = Insets(MARGIN, MARGIN, MARGIN, MARGIN);
        send!(content, "setEdgeInsets:", margins => Insets; ());
        for view in [heading, text, bar, progress, buttons] {
            send!(content, "addArrangedSubview:", view => Id; ());
        }
        set_width(content, WIDTH);

        let window = send!(
            send!(class("NSWindow"), "alloc"),
            "initWithContentRect:styleMask:backing:defer:",
            Rect(0.0, 0.0, WIDTH, 100.0) => Rect,
            1 => usize, // A title bar
            2 => usize, // Buffered, the only kind that's still supported
            false => bool
        );
        send!(window, "setReleasedWhenClosed:", false => bool; ());
        send!(window, "setTitle:", string("justOnMac") => Id; ());
        send!(window, "setDelegate:", target => Id; ());
        send!(window, "setContentView:", content => Id; ());
        let window = Window {
            window,
            content,
            heading,
            text,
            bar,
            progress,
            buttons,
            no,
            yes,
        };
        fill(&window, "Just Cause 3", "Starting...", None);
        send!(window.window, "center"; ());
        window
    }
}

/// Replaces everything in the window, then makes the window fit. With
/// `buttons`, it asks a question. Otherwise, it shows progress, and can't be
/// closed partway through setup.
unsafe fn fill(window: &Window, heading: &str, text: &str, buttons: Option<Buttons>) {
    unsafe {
        send!(window.heading, "setStringValue:", string(heading) => Id; ());
        send!(window.text, "setAttributedStringValue:", text_with_links(text) => Id; ());
        send!(window.progress, "setStringValue:", string("") => Id; ());
        if let Some((no, yes)) = buttons {
            send!(window.no, "setTitle:", string(no) => Id; ());
            send!(window.yes, "setTitle:", string(yes.unwrap_or_default()) => Id; ());
            send!(window.yes, "setHidden:", yes.is_none() => bool; ());
            send!(window.bar, "stopAnimation:", ptr::null_mut() => Id; ());
        } else {
            send!(window.bar, "startAnimation:", ptr::null_mut() => Id; ());
        }
        let asking = buttons.is_some();
        for (view, hidden) in [
            (window.bar, asking),
            (window.progress, asking),
            (window.buttons, !asking),
        ] {
            send!(view, "setHidden:", hidden => bool; ());
        }
        // 1 is a title bar, and 2 adds a close button.
        let style = if asking { 1 | 2 } else { 1 };
        send!(window.window, "setStyleMask:", style => usize; ());

        let size = send!(window.content, "fittingSize"; Size);
        send!(window.window, "setContentSize:", Size(WIDTH, size.1) => Size; ());
    }
}

/// Makes every web address in the text a link.
unsafe fn text_with_links(text: &str) -> Id {
    unsafe {
        let styled = send!(
            send!(class("NSMutableAttributedString"), "alloc"),
            "initWithString:",
            string(text) => Id
        );
        let font = send!(class("NSFont"), "systemFontOfSize:", 13.0 => f64);
        let color = send!(class("NSColor"), "labelColor");
        let add = |name: Id, value: Id, range: Range| {
            send!(
                styled,
                "addAttribute:value:range:",
                name => Id,
                value => Id,
                range => Range;
                ()
            );
        };
        // Apple counts text in UTF-16.
        let length = |text: &str| text.encode_utf16().count();
        add(NSFontAttributeName, font, Range(0, length(text)));
        add(
            NSForegroundColorAttributeName,
            color,
            Range(0, length(text)),
        );
        for (start, _) in text.match_indices("https://") {
            let address = text[start..].split_whitespace().next().unwrap_or_default();
            let range = Range(length(&text[..start]), length(address));
            add(NSLinkAttributeName, string(address), range);
        }
        send!(styled, "autorelease")
    }
}

unsafe fn set_width(view: Id, width: f64) {
    unsafe {
        let anchor = send!(view, "widthAnchor");
        let rule = send!(anchor, "constraintEqualToConstant:", width => f64);
        send!(rule, "setActive:", true => bool; ());
    }
}

unsafe fn string(text: &str) -> Id {
    unsafe {
        let text = c_string(text);
        send!(class("NSString"), "stringWithUTF8String:", text.as_ptr() => *const c_char)
    }
}

unsafe fn class(name: &str) -> Id {
    unsafe { objc_getClass(c_string(name).as_ptr()) }
}

unsafe fn selector(name: &str) -> Id {
    unsafe { sel_registerName(c_string(name).as_ptr()) }
}

/// C marks the end of text with a NUL, so it can't contain any.
fn c_string(text: &str) -> CString {
    CString::new(text.replace('\0', "")).unwrap_or_default()
}
