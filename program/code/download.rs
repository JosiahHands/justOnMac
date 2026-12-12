//! Downloads a file with NSURLSession, which is part of macOS, so this needs
//! neither curl nor any libraries. NSURLSession is written in Objective-C, so
//! this calls it by name.
//!
//! NSURLSession tells a delegate object what happens, on a queue of its own,
//! so this works on any thread and needs no run loop. The delegate writes each
//! piece to the file as it arrives, and the calling thread waits, reports the
//! progress and watches for a download that's too slow.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use crate::objc::{
    Id, autoreleasing, class, class_addIvar, class_addMethod, ivar, objc_allocateClassPair,
    objc_registerClassPair, rust_string, selector, string,
};
use crate::{call_block, send};

/// How long connecting may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// A download fails if it gets less than this many bytes a second...
const SPEED_LIMIT: u64 = 1024;
/// ...for this long.
const SPEED_TIME: Duration = Duration::from_secs(60);

/// Why a download failed, and what to do about it. Each has a message to show
/// the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// Try again. The next try continues from what this one saved.
    Retry(String),
    /// Delete the file, then try again from the start.
    StartOver(String),
    /// Trying again won't help.
    GiveUp(String),
}

impl Failure {
    pub fn message(&self) -> &str {
        match self {
            Failure::Retry(message) | Failure::StartOver(message) | Failure::GiveUp(message) => {
                message
            }
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str(self.message())
    }
}

/// Downloads `url` into `file` once. Only uses HTTPS, even when redirected.
/// If `file` already has part of the download, continues from its end, or
/// starts it again if the server can't continue it.
///
/// Calls `progress` with how much of the file is downloaded, and its size if
/// the server says. Returns once the download has finished or failed, and
/// leaves nothing running.
pub fn download(
    url: &str,
    file: &Path,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<(), Failure> {
    let lowercase = url.to_ascii_lowercase();
    if !lowercase.starts_with("https://") {
        return Err(Failure::GiveUp(format!(
            "{url} was not downloaded, because it doesn't use HTTPS."
        )));
    }
    let saving = |error: std::io::Error| {
        Failure::GiveUp(format!("Could not save {}: {error}", file.display()))
    };
    let mut output = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(file)
        .map_err(saving)?;
    let start = output.seek(SeekFrom::End(0)).map_err(saving)?;

    let (events, receiver) = channel();
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            file: Some(output),
            written: start,
            size: None,
            failure: None,
            finished_early: false,
            result: None,
            events,
        }),
        start,
        received: AtomicU64::new(0),
        connected: AtomicBool::new(false),
    });
    // SAFETY: each call uses the types in Apple's documentation, and every
    // object made here is released before returning.
    unsafe {
        autoreleasing(|| {
            let Some(task) = start_task(url, &shared) else {
                return Err(Failure::GiveUp(format!(
                    "{url} was not downloaded, because it isn't a valid address."
                )));
            };
            wait(&shared, &receiver, task, progress);
            send!(task, "release"; ());
            lock(&shared.state)
                .result
                .take()
                .unwrap_or_else(|| Err(Failure::Retry("The download stopped.".into())))
        })
    }
}

/// What the delegate and the waiting thread share.
struct Shared {
    state: Mutex<State>,
    /// How much of the file was there before.
    start: u64,
    /// How much this try has downloaded, to check its speed.
    received: AtomicU64,
    connected: AtomicBool,
}

struct State {
    /// Closed once the download stops.
    file: Option<File>,
    /// How much of the file is saved.
    written: u64,
    /// The size of the whole file, if the server says.
    size: Option<u64>,
    /// Why the download was stopped, if it was.
    failure: Option<Failure>,
    /// The file was already complete, so the download was stopped early.
    finished_early: bool,
    result: Option<Result<(), Failure>>,
    events: Sender<Event>,
}

enum Event {
    Progress(u64, Option<u64>),
    /// NSURLSession has finished with the delegate.
    Finished,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl State {
    /// Remembers why the download stopped, unless it already stopped.
    fn fail(&mut self, failure: Failure) {
        if self.failure.is_none() {
            self.failure = Some(failure);
        }
    }
}

/// Makes a session with one task, and starts it. Returns the task, retained.
unsafe fn start_task(url: &str, shared: &Arc<Shared>) -> Option<Id> {
    unsafe {
        let address = send!(class("NSURL"), "URLWithString:", string(url) => Id);
        if address.is_null() || !is_https(address) {
            return None;
        }
        let request = send!(class("NSMutableURLRequest"), "requestWithURL:", address => Id);
        set_headers(request, shared.start);

        let configuration = send!(
            class("NSURLSessionConfiguration"),
            "ephemeralSessionConfiguration"
        );
        // NSURLRequestReloadIgnoringLocalCacheData
        send!(configuration, "setRequestCachePolicy:", 1 => usize; ());
        send!(configuration, "setURLCache:", ptr::null_mut() => Id; ());
        // Gives up if nothing arrives for this long. The speed check usually
        // stops it first.
        send!(configuration, "setTimeoutIntervalForRequest:", SPEED_TIME.as_secs_f64() => f64; ());

        let delegate = send!(delegate_class(), "new");
        let pointer: *mut *const Shared = ivar(delegate, delegate_class(), "shared");
        // The delegate keeps this until NSURLSession has finished with it.
        *pointer = Arc::into_raw(Arc::clone(shared));
        // The delegate's methods run here, one at a time.
        let queue = send!(class("NSOperationQueue"), "new");
        send!(queue, "setMaxConcurrentOperationCount:", 1 => isize; ());

        // The session keeps the delegate and queue until it's invalidated.
        let session = send!(
            class("NSURLSession"),
            "sessionWithConfiguration:delegate:delegateQueue:",
            configuration => Id,
            delegate => Id,
            queue => Id
        );
        send!(delegate, "release"; ());
        send!(queue, "release"; ());
        let task = send!(session, "dataTaskWithRequest:", request => Id);
        send!(task, "retain"; Id);
        send!(task, "resume"; ());
        // Ends the session once the task finishes. Then NSURLSession calls
        // URLSession:didBecomeInvalidWithError:, the delegate's last call.
        send!(session, "finishTasksAndInvalidate"; ());
        Some(task)
    }
}

/// Asks for the rest of the file, unchanged. NSURLSession would otherwise ask
/// for it compressed, so it wouldn't continue a partial file.
unsafe fn set_headers(request: Id, start: u64) {
    unsafe {
        let mut headers = vec![("Accept-Encoding", "identity".to_string())];
        if start > 0 {
            headers.push(("Range", format!("bytes={start}-")));
        }
        for (name, value) in headers {
            send!(request, "setValue:forHTTPHeaderField:", string(&value) => Id, string(name) => Id; ());
        }
    }
}

unsafe fn is_https(address: Id) -> bool {
    unsafe {
        rust_string(send!(address, "scheme"))
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https"))
    }
}

/// Waits for the task to finish, reporting progress and stopping it if it
/// can't connect or is too slow.
unsafe fn wait(
    shared: &Shared,
    events: &Receiver<Event>,
    task: Id,
    progress: &mut dyn FnMut(u64, Option<u64>),
) {
    let began = Instant::now();
    // The newest is last, and the first is the newest from SPEED_TIME ago.
    let mut samples = VecDeque::from([(began, 0)]);
    let mut stopped = false;
    loop {
        match events.recv_timeout(Duration::from_millis(250)) {
            Ok(Event::Progress(written, size)) => progress(written, size),
            Ok(Event::Finished) | Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {}
        }
        if stopped {
            continue;
        }
        let now = Instant::now();
        let received = shared.received.load(Ordering::Relaxed);
        if samples
            .back()
            .is_some_and(|(time, _)| now - *time >= Duration::from_secs(1))
        {
            samples.push_back((now, received));
        }
        while samples.len() > 1 && now - samples[1].0 >= SPEED_TIME {
            samples.pop_front();
        }
        let failure = if !shared.connected.load(Ordering::Relaxed) && now - began > CONNECT_TIMEOUT
        {
            Some("The server couldn't be reached.")
        } else if now - samples[0].0 >= SPEED_TIME
            && received - samples[0].1 < SPEED_LIMIT * SPEED_TIME.as_secs()
        {
            Some("The download was too slow.")
        } else {
            None
        };
        if let Some(message) = failure {
            lock(&shared.state).fail(Failure::Retry(message.into()));
            // SAFETY: tasks can be cancelled from any thread.
            unsafe { send!(task, "cancel"; ()) };
            stopped = true;
        }
    }
}

/// The class of delegate objects, made the first time it's needed.
fn delegate_class() -> Id {
    static CLASS: OnceLock<usize> = OnceLock::new();
    // SAFETY: the methods' types match what NSURLSession calls them with.
    *CLASS.get_or_init(|| unsafe {
        let new = objc_allocateClassPair(class("NSObject"), c"JustOnMacDownload".as_ptr(), 0);
        let size = size_of::<*const Shared>();
        class_addIvar(
            new,
            c"shared".as_ptr(),
            size,
            size.trailing_zeros() as u8,
            c"^v".as_ptr(),
        );
        let methods: [(&str, *const c_void, &std::ffi::CStr); 6] = [
            (
                "URLSession:didReceiveChallenge:completionHandler:",
                received_challenge as *const c_void,
                c"v@:@@@?",
            ),
            (
                "URLSession:task:willPerformHTTPRedirection:newRequest:completionHandler:",
                redirecting as *const c_void,
                c"v@:@@@@@?",
            ),
            (
                "URLSession:dataTask:didReceiveResponse:completionHandler:",
                received_response as *const c_void,
                c"v@:@@@@?",
            ),
            (
                "URLSession:dataTask:didReceiveData:",
                received_data as *const c_void,
                c"v@:@@@",
            ),
            (
                "URLSession:task:didCompleteWithError:",
                completed as *const c_void,
                c"v@:@@@",
            ),
            (
                "URLSession:didBecomeInvalidWithError:",
                became_invalid as *const c_void,
                c"v@:@@",
            ),
        ];
        for (name, method, types) in methods {
            class_addMethod(new, selector(name), method, types.as_ptr());
        }
        objc_registerClassPair(new);
        new as usize
    }) as Id
}

/// What the delegate shares with the waiting thread.
unsafe fn shared<'a>(delegate: Id) -> Option<&'a Shared> {
    unsafe { (*ivar::<*const Shared>(delegate, delegate_class(), "shared")).as_ref() }
}

/// Called while connecting, to check the server. Lets NSURLSession check it as
/// usual.
extern "C" fn received_challenge(delegate: Id, _: Id, _: Id, _: Id, handler: Id) {
    unsafe {
        if let Some(shared) = shared(delegate) {
            shared.connected.store(true, Ordering::Relaxed);
        }
        // NSURLSessionAuthChallengePerformDefaultHandling
        call_block!(handler, 1 => isize, ptr::null_mut() => Id);
    }
}

/// Follows redirects to HTTPS addresses only, still asking for the rest of the
/// file.
extern "C" fn redirecting(delegate: Id, _: Id, _: Id, task: Id, _: Id, request: Id, handler: Id) {
    unsafe {
        let Some(shared) = shared(delegate) else {
            return call_block!(handler, ptr::null_mut() => Id);
        };
        let address = send!(request, "URL");
        if address.is_null() || !is_https(address) {
            let to = rust_string(send!(address, "absoluteString")).unwrap_or_default();
            lock(&shared.state).fail(Failure::GiveUp(format!(
                "The download was not finished, because it was redirected to {to}, \
                 which doesn't use HTTPS."
            )));
            call_block!(handler, ptr::null_mut() => Id);
            send!(task, "cancel"; ());
            return;
        }
        let request = send!(request, "mutableCopy");
        set_headers(request, shared.start);
        call_block!(handler, request => Id);
        send!(request, "release"; ());
    }
}

/// Checks the server's answer, before any of the file arrives.
extern "C" fn received_response(delegate: Id, _: Id, _: Id, _: Id, response: Id, handler: Id) {
    // NSURLSessionResponseCancel and NSURLSessionResponseAllow
    let allow = unsafe {
        match shared(delegate) {
            Some(shared) => {
                shared.connected.store(true, Ordering::Relaxed);
                let mut state = lock(&shared.state);
                if let Err(failure) = check_response(&mut state, response) {
                    state.fail(failure);
                }
                state.failure.is_none() && !state.finished_early
            }
            None => false,
        }
    };
    unsafe { call_block!(handler, isize::from(allow) => isize) };
}

/// Decides whether to save what the server sends, and where in the file.
unsafe fn check_response(state: &mut State, response: Id) -> Result<(), Failure> {
    unsafe {
        let address = send!(response, "URL");
        let http = send!(response, "isKindOfClass:", class("NSHTTPURLResponse") => Id; bool);
        if address.is_null() || !is_https(address) || !http {
            return Err(Failure::GiveUp(
                "The download was not finished, because it didn't use HTTPS.".into(),
            ));
        }
        let status: isize = send!(response, "statusCode"; isize);
        let range = rust_string(send!(
            response,
            "valueForHTTPHeaderField:",
            string("Content-Range") => Id
        ))
        .and_then(|range| content_range(&range));
        let length: i64 = send!(response, "expectedContentLength"; i64);
        let start_over = || {
            Failure::StartOver("The download couldn't be continued, so it will start again.".into())
        };
        match status {
            200 => {
                // The server sent the whole file, so replace what's there.
                if state.written > 0 {
                    let file = state.file.as_mut().ok_or_else(start_over)?;
                    file.set_len(0)
                        .and_then(|()| file.rewind())
                        .map_err(|_| start_over())?;
                    state.written = 0;
                }
                state.size = u64::try_from(length).ok();
            }
            206 => match range {
                Some((Some(from), size)) if from == state.written => state.size = size,
                _ => return Err(start_over()),
            },
            // The file may already be complete.
            416 => match range {
                Some((None, Some(size))) if size == state.written && size > 0 => {
                    state.size = Some(size);
                    state.finished_early = true;
                }
                _ => return Err(start_over()),
            },
            408 | 429 | 500.. => {
                return Err(Failure::Retry(format!(
                    "The server had a problem (HTTP {status})."
                )));
            }
            _ => {
                let address = rust_string(send!(address, "absoluteString")).unwrap_or_default();
                return Err(Failure::GiveUp(format!(
                    "{address} could not be downloaded (HTTP {status})."
                )));
            }
        }
        let _ = state
            .events
            .send(Event::Progress(state.written, state.size));
        Ok(())
    }
}

/// Reads a Content-Range header, such as `bytes 100-199/1000` or `bytes */1000`,
/// into where the part starts and the size of the whole file.
fn content_range(header: &str) -> Option<(Option<u64>, Option<u64>)> {
    let (range, size) = header.trim().strip_prefix("bytes ")?.split_once('/')?;
    let size = match size.trim() {
        "*" => None,
        size => Some(size.parse().ok()?),
    };
    let start = match range.trim() {
        "*" => None,
        range => Some(range.split_once('-')?.0.parse().ok()?),
    };
    Some((start, size))
}

/// Saves the next piece of the file.
extern "C" fn received_data(delegate: Id, _: Id, _: Id, task: Id, data: Id) {
    unsafe {
        let Some(shared) = shared(delegate) else {
            return;
        };
        let length: usize = send!(data, "length"; usize);
        let bytes: *const u8 = send!(data, "bytes"; *const u8);
        if length == 0 || bytes.is_null() {
            return;
        }
        shared.received.fetch_add(length as u64, Ordering::Relaxed);
        let mut state = lock(&shared.state);
        let written = match state.file.as_mut() {
            Some(file) => file.write_all(std::slice::from_raw_parts(bytes, length)),
            None => return,
        };
        match written {
            Ok(()) => {
                state.written += length as u64;
                let _ = state
                    .events
                    .send(Event::Progress(state.written, state.size));
            }
            Err(error) => {
                state.fail(Failure::GiveUp(format!(
                    "Could not save the download: {error}"
                )));
                state.file = None;
                send!(task, "cancel"; ());
            }
        }
    }
}

/// Called once the task has finished, failed or been cancelled.
extern "C" fn completed(delegate: Id, _: Id, _: Id, _: Id, error: Id) {
    unsafe {
        let Some(shared) = shared(delegate) else {
            return;
        };
        let mut state = lock(&shared.state);
        // Closes the file.
        state.file = None;
        let result = if state.finished_early {
            Ok(())
        } else if let Some(failure) = state.failure.take() {
            Err(failure)
        } else if !error.is_null() {
            Err(error_failure(error))
        } else if state.size.is_some_and(|size| size != state.written) {
            Err(Failure::Retry("The download was interrupted.".into()))
        } else {
            Ok(())
        };
        state.result = Some(result);
    }
}

/// Decides whether trying again could fix an NSURLSession error.
unsafe fn error_failure(error: Id) -> Failure {
    unsafe {
        let code: isize = send!(error, "code"; isize);
        let domain = rust_string(send!(error, "domain")).unwrap_or_default();
        let description = rust_string(send!(error, "localizedDescription")).unwrap_or_default();
        let message = format!("The download failed: {description}");
        match code {
            // Bad addresses, too many redirects, blocked by macOS, and
            // certificate problems.
            -1002 | -1007 | -1022 | -1206..=-1200 if domain == "NSURLErrorDomain" => {
                Failure::GiveUp(message)
            }
            _ => Failure::Retry(message),
        }
    }
}

/// NSURLSession's last call. Lets go of what the delegate shares, and tells the
/// waiting thread that nothing will use it again.
extern "C" fn became_invalid(delegate: Id, _: Id, _: Id, _: Id) {
    unsafe {
        let pointer: *mut *const Shared = ivar(delegate, delegate_class(), "shared");
        if pointer.read().is_null() {
            return;
        }
        let shared = Arc::from_raw(pointer.replace(ptr::null()));
        let _ = lock(&shared.state).events.send(Event::Finished);
    }
}
