//! Keeps the library with this code in memory until the program ends.
//!
//! Engines unload the libraries of a game when it quits. A thread that is still in there then crashes the program, and
//! some cannot be stopped in time: a name lookup, for example, takes as long as the system lets it take.

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn stay_loaded() {
    // SAFETY: `info` is written by `dladdr` and only read if that succeeded. The name is that of a library that is
    // loaded, as this function is part of it. `RTLD_NOLOAD` finds it again and loads nothing, so nothing is run. For
    // the main program it finds nothing, which is as well.
    unsafe {
        let mut info: libc::Dl_info = std::mem::zeroed();
        if libc::dladdr(stay_loaded as fn() as *const libc::c_void, &mut info) != 0
            && !info.dli_fname.is_null()
        {
            libc::dlopen(info.dli_fname, libc::RTLD_LAZY | libc::RTLD_NOLOAD | libc::RTLD_NODELETE);
        }
    }
}

#[cfg(windows)]
pub fn stay_loaded() {
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_PIN, GetModuleHandleExW,
    };
    let flags = GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN;
    let mut module = std::ptr::null_mut();
    // SAFETY: with these flags the second argument is any address in the module, not a name.
    unsafe { GetModuleHandleExW(flags, stay_loaded as fn() as *const u16, &mut module) };
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn stay_loaded() {}
