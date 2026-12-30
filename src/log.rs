//! Logs to the console of the VM, like the runner's start script.

use std::io::Write;

pub fn log(message: &str) {
    // One write, so that lines of several threads aren't mixed
    _ = std::io::stdout().write_all(format!("[agent] {message}\n").as_bytes());
}

#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => { $crate::log::log(&format!($($arg)*)) };
}
