//! Cohere Transcribe 2, run by transcribe.cpp on the graphics chip (Vulkan)
//! with the processor as fallback.
//!
//! The engine is an optional library (`crates/cohere2`) opened at run time, so
//! a missing library or Vulkan driver never stops the daemon: the model is
//! then absent from the catalog.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};
use libloading::Library;

const LIBRARY: &str = "libalways_cohere2.so";
/// Must equal `ABI` in `crates/cohere2/src/lib.rs`.
const ABI: u32 = 1;

struct Api {
    load: unsafe extern "C" fn(*const c_char, *mut *mut c_char) -> *mut c_void,
    run: unsafe extern "C" fn(
        *mut c_void,
        *const f32,
        usize,
        *const c_char,
        *mut *mut c_char,
    ) -> c_int,
    free_text: unsafe extern "C" fn(*mut c_char),
    free: unsafe extern "C" fn(*mut c_void),
    /// Keeps the function pointers above valid.
    _library: Library,
}

impl Api {
    fn open(path: &Path) -> Result<Self> {
        // SAFETY: the library is ours; `ABI` pins the signatures.
        unsafe {
            let library = Library::new(path)?;
            let abi = library.get::<unsafe extern "C" fn() -> u32>(b"always_cohere2_abi")?();
            if abi != ABI {
                bail!("interface version {abi}, expected {ABI}");
            }
            Ok(Self {
                load: *library.get(b"always_cohere2_load")?,
                run: *library.get(b"always_cohere2_run")?,
                free_text: *library.get(b"always_cohere2_free_text")?,
                free: *library.get(b"always_cohere2_free")?,
                _library: library,
            })
        }
    }

    /// Copy a string the library returned, then give it back.
    fn take(&self, text: *mut c_char) -> String {
        if text.is_null() {
            return String::new();
        }
        // SAFETY: NUL-terminated and owned by the library until freed here.
        unsafe {
            let copy = CStr::from_ptr(text).to_string_lossy().into_owned();
            (self.free_text)(text);
            copy
        }
    }
}

/// `scripts/build-cohere2.sh` compiles the x86-64 library for these.
fn cpu_supported() -> bool {
    #[cfg(target_arch = "x86_64")]
    return std::arch::is_x86_feature_detected!("avx2")
        && std::arch::is_x86_feature_detected!("fma")
        && std::arch::is_x86_feature_detected!("f16c")
        && std::arch::is_x86_feature_detected!("bmi2");
    #[cfg(not(target_arch = "x86_64"))]
    true
}

/// Where the library can be: `$ALWAYS_COHERE2_LIB`, `<prefix>/lib/always/`
/// (tarball, .deb, .rpm), or next to the daemon (desktop app, `target/`).
fn candidates(exe: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(dir) = exe.parent() {
        if let Some(prefix) = dir.parent() {
            paths.push(prefix.join("lib/always").join(LIBRARY));
        }
        paths.push(dir.join(LIBRARY));
    }
    paths
}

fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| {
        if !cpu_supported() {
            tracing::info!("cohere2_unavailable: processor lacks AVX2");
            return None;
        }
        let paths = match std::env::var_os("ALWAYS_COHERE2_LIB") {
            Some(path) => vec![PathBuf::from(path)],
            None => std::env::current_exe()
                .and_then(std::fs::canonicalize)
                .map(|exe| candidates(&exe))
                .unwrap_or_default(),
        };
        let path = paths.into_iter().find(|p| p.is_file())?;
        Api::open(&path)
            .inspect_err(|e| {
                tracing::warn!(path = %path.display(), error = %e, "cohere2_unavailable");
            })
            .ok()
    })
    .as_ref()
}

/// Whether this install can run the model.
pub fn available() -> bool {
    api().is_some()
}

/// A loaded model.
pub struct Cohere2 {
    api: &'static Api,
    session: NonNull<c_void>,
}

// SAFETY: transcribe.cpp sessions may move between threads; `&mut self` in
// `transcribe` keeps use to one thread at a time.
unsafe impl Send for Cohere2 {}

impl Cohere2 {
    pub fn load(path: &Path) -> Result<Self> {
        let api = api().context("the Cohere Transcribe 2 engine is not installed")?;
        let path = CString::new(path.as_os_str().as_encoded_bytes())?;
        let mut message = std::ptr::null_mut();
        // SAFETY: both pointers are valid for the call.
        let session = unsafe { (api.load)(path.as_ptr(), &mut message) };
        let message = api.take(message);
        let Some(session) = NonNull::new(session) else {
            bail!("{message}");
        };
        tracing::info!(backend = %message, "cohere2_loaded");
        Ok(Self { api, session })
    }

    /// `None` lets the model detect the language.
    pub fn transcribe(&mut self, samples: &[f32], language: Option<&str>) -> Result<String> {
        let language = language.map(CString::new).transpose()?;
        let mut text = std::ptr::null_mut();
        // SAFETY: every pointer is valid for the call.
        let status = unsafe {
            (self.api.run)(
                self.session.as_ptr(),
                samples.as_ptr(),
                samples.len(),
                language.as_ref().map_or(std::ptr::null(), |l| l.as_ptr()),
                &mut text,
            )
        };
        let text = self.api.take(text);
        if status != 0 {
            bail!("{text}");
        }
        Ok(text)
    }
}

impl Drop for Cohere2 {
    fn drop(&mut self) {
        // SAFETY: created by `load`, freed once.
        unsafe { (self.api.free)(self.session.as_ptr()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_is_searched_where_each_package_puts_it() {
        let has = |exe: &str, lib: &str| candidates(Path::new(exe)).contains(&PathBuf::from(lib));
        assert!(has(
            "/usr/bin/always",
            "/usr/lib/always/libalways_cohere2.so"
        ));
        assert!(has(
            "/home/u/.local/bin/always",
            "/home/u/.local/lib/always/libalways_cohere2.so"
        ));
        assert!(has(
            "/usr/lib/Always GUI/daemon/always",
            "/usr/lib/Always GUI/daemon/libalways_cohere2.so"
        ));
    }

    #[test]
    fn a_broken_library_is_an_error_not_a_crash() {
        let file = std::env::temp_dir().join(format!("always-cohere2-{}.so", std::process::id()));
        std::fs::write(&file, b"not a library").unwrap();
        assert!(Api::open(&file).is_err());
        std::fs::remove_file(&file).unwrap();
    }
}
