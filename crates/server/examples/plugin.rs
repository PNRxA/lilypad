//! Stands for a game's library: tests/unload.rs loads it, uses it and unloads it, as an engine does.

use lilypad::{Config, HostOptions, HostStatus, Hosting, JoinOptions, JoinStatus, Joining, Lilypad};
use std::time::Duration;

// What godot-rust does in debug builds. Without it, glibc keeps a library loaded as long as there are threads with
// destructors in it, and hides what the test is about.
#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
std::arch::global_asm!(
    ".pushsection .text",
    ".globl __cxa_thread_atexit_impl",
    ".hidden __cxa_thread_atexit_impl",
    ".type __cxa_thread_atexit_impl, %function",
    "__cxa_thread_atexit_impl:",
    "ret",
    ".popsection",
);

pub struct Game {
    session: Session,
    lily: Lilypad,
}

enum Session {
    Host(Hosting),
    Guest(Joining),
}

/// Joins with this code, or hosts without one.
///
/// # Safety
/// `server` has to be the address of the lilypad server, `len` bytes long; the same for the code.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn start(server: *const u8, len: usize, code: *const u8, code_len: usize) -> *mut Game {
    let code = std::str::from_utf8(unsafe { std::slice::from_raw_parts(code, code_len) }).unwrap();
    let server = unsafe { std::slice::from_raw_parts(server, len) };
    let server = std::str::from_utf8(server).unwrap().parse().unwrap();
    let lily = Lilypad::new(Config { server, game: "a".into(), version: "1".into() }).unwrap();
    let session = if code.is_empty() {
        Session::Host(lily.host("127.0.0.1:9".parse().unwrap(), HostOptions::default()))
    } else {
        Session::Guest(lily.join(code, JoinOptions::default()).unwrap())
    };
    Box::into_raw(Box::new(Game { session, lily }))
}

/// # Safety
/// `game` has to be from `start`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn is_online(game: *const Game) -> bool {
    match &unsafe { &*game }.session {
        Session::Host(h) => h.status() == HostStatus::Online,
        Session::Guest(j) => matches!(j.status(), JoinStatus::Connected { .. }),
    }
}

/// # Safety
/// `game` has to be from `start`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn shut_down(game: *const Game, ms: u64) {
    unsafe { &*game }.lily.shut_down(Duration::from_millis(ms));
}

/// # Safety
/// `game` has to be from `start`, and is gone afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn forget(game: *mut Game) {
    drop(unsafe { Box::from_raw(game) });
}
