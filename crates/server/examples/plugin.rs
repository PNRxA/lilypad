//! Stands for a game's library: tests/unload.rs loads it, uses it and unloads it, as an engine does.

use lilypad::{Config, HostOptions, HostStatus, Hosting, Lilypad};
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
    hosting: Hosting,
    lily: Lilypad,
}

/// # Safety
/// `server` has to be the address of the lilypad server, `len` bytes long.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn start(server: *const u8, len: usize) -> *mut Game {
    let server = unsafe { std::slice::from_raw_parts(server, len) };
    let server = std::str::from_utf8(server).unwrap().parse().unwrap();
    let lily = Lilypad::new(Config { server, game: "a".into(), version: "1".into() }).unwrap();
    let hosting = lily.host("127.0.0.1:9".parse().unwrap(), HostOptions::default());
    Box::into_raw(Box::new(Game { hosting, lily }))
}

/// # Safety
/// `game` has to be from `start`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn is_online(game: *const Game) -> bool {
    unsafe { &*game }.hosting.status() == HostStatus::Online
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
