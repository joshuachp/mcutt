//! Signals received while waiting for the socket.

#![cfg(unix)]

mod common;

use mcutt_sync::Receiver;
use nix::sys::pthread::{pthread_kill, pthread_self};
use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};

use self::common::*;

extern "C" fn ignore(_: nix::libc::c_int) {}

/// A signal interrupts the poll, but the connection is still open.
#[test]
fn signal_does_not_close_the_connection() {
    timed(|| {
        // Not ignored by the system, or the poll would not be interrupted
        let handler = SigHandler::Handler(ignore);
        let action = SigAction::new(handler, SaFlags::SA_RESTART, SigSet::empty());
        // SAFETY: the handler does nothing
        unsafe { sigaction(Signal::SIGUSR1, &action) }.unwrap();

        let (_broker, mut client, mut peer) = default_client();

        let (sender, thread) = std::sync::mpsc::channel();
        let recv = std::thread::spawn(move || {
            sender.send(pthread_self()).unwrap();

            client.recv().map(|packet| packet.to_string())
        });
        let thread = thread.recv().unwrap();

        for _ in 0..5 {
            std::thread::sleep(SHORT);
            assert!(!recv.is_finished(), "{:?}", recv.join());
            pthread_kill(thread, Signal::SIGUSR1).unwrap();
        }

        std::thread::sleep(SHORT);
        peer.send(&pingresp());
        recv.join().unwrap().unwrap();
    });
}
