//! C interface between the daemon and transcribe.cpp for Cohere Transcribe 2.
//!
//! This is a separate library for two reasons:
//! - transcribe.cpp and whisper.cpp (linked into the daemon) each bring their
//!   own version of ggml; in one binary their symbols collide.
//! - it needs `libvulkan.so.1`. As a load-time dependency of the daemon that
//!   would stop dictation from starting on a machine without it.
//!
//! The daemon side is `src/always/cohere2.rs`. Bump [`ABI`] in both files when
//! a signature here changes.

use std::ffi::{CStr, CString, c_char, c_int};

use transcribe_cpp::{Model, RunOptions, Session, TranscriptStyle};

const ABI: u32 = 1;

fn c_string(text: impl Into<Vec<u8>>) -> *mut c_char {
    let mut bytes = text.into();
    bytes.retain(|&b| b != 0);
    CString::new(bytes).unwrap_or_default().into_raw()
}

#[unsafe(no_mangle)]
pub extern "C" fn always_cohere2_abi() -> u32 {
    ABI
}

/// Load the weights at `path`. On success `message` is the backend in use
/// ("Vulkan0", "CPU"), on failure (null returned) it is the error.
///
/// # Safety
/// `path` is a NUL-terminated string and `message` a valid pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn always_cohere2_load(
    path: *const c_char,
    message: *mut *mut c_char,
) -> *mut Session {
    transcribe_cpp::disable_logging();
    let path = unsafe { CStr::from_ptr(path) }.to_string_lossy();
    let loaded = Model::load(&*path).and_then(|m| Ok((m.backend(), m.session()?)));
    match loaded {
        Ok((backend, session)) => {
            unsafe { *message = c_string(backend) };
            Box::into_raw(Box::new(session))
        }
        Err(e) => {
            unsafe { *message = c_string(e.to_string()) };
            std::ptr::null_mut()
        }
    }
}

/// Transcribe 16 kHz mono samples. `language` is an ISO 639-1 code, or null to
/// let the model detect it. Returns 0 with the transcript in `text`, or 1 with
/// the error in `text`.
///
/// # Safety
/// `session` comes from [`always_cohere2_load`] and is used by one thread at a
/// time; `samples` points to `count` floats; `text` is a valid pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn always_cohere2_run(
    session: *mut Session,
    samples: *const f32,
    count: usize,
    language: *const c_char,
    text: *mut *mut c_char,
) -> c_int {
    let session = unsafe { &mut *session };
    let samples = unsafe { std::slice::from_raw_parts(samples, count) };
    let language = (!language.is_null()).then(|| {
        unsafe { CStr::from_ptr(language) }
            .to_string_lossy()
            .into_owned()
    });
    let options = RunOptions {
        language,
        // The model's default is verbatim ("um", "uh", false starts);
        // dictation wants the sentence.
        transcript_style: TranscriptStyle::Clean,
        ..Default::default()
    };
    let (status, out) = match session.run(samples, &options) {
        Ok(result) => (0, result.text),
        Err(e) => (1, e.to_string()),
    };
    unsafe { *text = c_string(out) };
    status
}

/// # Safety
/// `text` comes from this library and is not used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn always_cohere2_free_text(text: *mut c_char) {
    if !text.is_null() {
        drop(unsafe { CString::from_raw(text) });
    }
}

/// # Safety
/// `session` comes from [`always_cohere2_load`] and is not used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn always_cohere2_free(session: *mut Session) {
    if !session.is_null() {
        drop(unsafe { Box::from_raw(session) });
    }
}
