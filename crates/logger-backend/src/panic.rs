//! Logs panics.

use std::backtrace::Backtrace;
use std::{fmt, panic};

use log::{Level, Record};

use crate::entry::Entry;
use crate::writer::Msg;
use crate::{enqueue, flush};

/// Has every panic logged with its backtrace, in place of the message std prints.
///
/// The thread that panics only takes down the addresses. To turn them into names, somebody has to
/// read the executable and its libraries, which not every thread is allowed to, so the writer
/// thread does.
pub fn install_panic_hook() {
    panic::set_hook(Box::new(|info| {
        if log::max_level() >= Level::Error {
            let message = format_args!("Panic occurred: {info}");
            enqueue(|dropped| Msg::Entry(entry(message, dropped)));
            let backtrace = Backtrace::force_capture();
            enqueue(|dropped| Msg::Backtrace(entry(format_args!(""), dropped), backtrace));
        }
        // A panic can be the last thing this process does, and the records are still sitting in the
        // queue.
        flush();
    }));
}

fn entry(message: fmt::Arguments<'_>, dropped: u64) -> Entry {
    let mut record = Record::builder();
    record.level(Level::Error).target(module_path!());
    Entry::new(&record.args(message).build(), dropped)
}
