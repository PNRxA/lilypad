//! Keeps SIGPIPE from ending the game.
//!
//! Whoever writes to a connection that is gone gets this signal, unless each write asks not to. Without a handler it
//! ends the whole program. Rust programs ignore it from the start, but in a library, inside a game engine for example,
//! nobody has done that, and TLS writes with `writev`, which cannot ask.

/// Blocks the signal for the thread that calls this. Linux and the BSDs give it to the thread that writes, so for ours
/// that is enough, and what the game does with the signal is left alone. On macOS all sockets of tokio and hyper have
/// `SO_NOSIGPIPE`, so there is none in the first place.
#[cfg(unix)]
pub fn block() {
    // SAFETY: `set` is initialized by `sigemptyset` before anything else uses it.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGPIPE);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }
}

#[cfg(not(unix))]
pub fn block() {}
