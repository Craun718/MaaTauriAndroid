//! MaaFwApp a276e7a0: Android NCNN bundles static libomp. When the last root
//! exits with a Tasker, the next initialization can abort. Keep a root on the
//! preparation worker until the process exits. Revisit when NCNN ships shared
//! or fixed libomp and repeated Tasker rebuilds pass without this workaround.

use std::ffi::CStr;

struct NcnnHandle(*mut libc::c_void);

impl Drop for NcnnHandle {
    fn drop(&mut self) {
        // SAFETY: Release only our successful dlopen reference. MaaRuntime.load()
        // retains the original System.loadLibrary reference for the process.
        unsafe { libc::dlclose(self.0) };
    }
}

fn linker_error() -> String {
    // SAFETY: Copy the thread-local, NUL-terminated error before any other linker call.
    let error = unsafe { libc::dlerror() };
    if error.is_null() {
        return "unknown dynamic linker error".to_string();
    }
    unsafe { CStr::from_ptr(error) }
        .to_string_lossy()
        .into_owned()
}

pub(super) fn pin_current_thread() -> Result<(), String> {
    // SAFETY: The SONAME is NUL-terminated. Only borrow the already loaded NCNN
    // library, so this cannot accidentally initialize a second OpenMP runtime.
    let handle =
        unsafe { libc::dlopen(c"libncnn.so".as_ptr(), libc::RTLD_NOW | libc::RTLD_NOLOAD) };
    if handle.is_null() {
        return Err(format!("dlopen(libncnn.so) failed: {}", linker_error()));
    }
    let library = NcnnHandle(handle);
    // SAFETY: This handle stays open through the call. Resolve against NCNN
    // specifically because other native libraries may have their own libomp.
    let symbol = unsafe { libc::dlsym(library.0, c"omp_get_max_threads".as_ptr()) };
    if symbol.is_null() {
        return Err(format!(
            "dlsym(omp_get_max_threads) failed: {}",
            linker_error()
        ));
    }

    // SAFETY: The OpenMP C API exports int omp_get_max_threads(void). Calling
    // it registers this thread as a root without changing inference settings.
    let max_threads: unsafe extern "C" fn() -> libc::c_int = unsafe { std::mem::transmute(symbol) };
    let count = unsafe { max_threads() };
    if count <= 0 {
        return Err(format!("omp_get_max_threads returned {count}"));
    }
    Ok(())
}
