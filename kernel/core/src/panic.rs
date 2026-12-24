// SPDX-License-Identifier: MPL-2.0

//! Kernel panic handling.
//!
//! A Rust panic in the kernel is fatal:
//! the panic handler reports the panic and aborts the system.
//!
//! The kernel does not try to recover from a panic
//! by unwinding the stack of the panicking thread.
//! Kernel code is not written to be unwound:
//! locks are not poisoned,
//! multi-step updates of shared states are not rolled back,
//! and a normal build of the kernel contains no landing pads.
//! Errors that the kernel is expected to recover from
//! must be reported with [`Result`].
//!
//! Kernel-mode unit tests are the exception.
//! They are built with unwinding and use the panic handler of the test kernel,
//! so that the test runner can catch the panic of a failing test.

use ostd::{cpu::PinCurrentCpu, panic, task::disable_preempt, util::id_set::Id};

use crate::thread::Thread;

#[ostd::panic_handler]
fn panic_handler(info: &core::panic::PanicInfo) -> ! {
    let message = info.message();

    let preempt_guard = disable_preempt();
    let thread = Thread::current();
    let cpu = preempt_guard.current_cpu();

    if let Some(location) = info.location() {
        ostd::error!(
            "Uncaught panic:\n\t{}\n\tat {}:{}\n\ton CPU {} by thread {:?}",
            message,
            location.file(),
            location.line(),
            cpu.as_usize(),
            thread,
        );
    } else {
        ostd::error!(
            "Uncaught panic:\n\t{}\n\ton CPU {} by thread {:?}",
            message,
            cpu.as_usize(),
            thread,
        );
    }

    if info.can_unwind() {
        panic::print_stack_trace();
    } else {
        ostd::error!("Backtrace is disabled.");
    }

    panic::abort();
}
