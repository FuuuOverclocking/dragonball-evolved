//! Host side of the guest console: a bounded queue and the `console` thread that writes it out.
//!
//! Nothing guarantees that anyone reads the VMM's stdout, and a full pipe or a stopped terminal
//! blocks its writer for as long as that lasts. Only the `console` thread may wait for it. The
//! device side never does: output that finds the queue full is dropped, as a UART's is when the
//! other end of the line does not listen.
//!
//! Making stdout non-blocking would not do instead. That flag belongs to the open file, which the
//! VMM shares with the shell and any other process on the same terminal.

use std::io::{self, Write};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use std::{mem, thread};

use logger::{error, warn};

/// Bytes that may wait for the `console` thread, not counting the batch it is writing.
const QUEUE_CAPACITY: usize = 1 << 20;

#[derive(Default)]
struct Queue {
    bytes: Vec<u8>,
    /// Bytes dropped since the `console` thread last took a batch.
    dropped: u64,
    /// Set once the writer is gone, so nothing more will be queued.
    closed: bool,
}

/// The lock is only held to move bytes in memory, never across I/O.
#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    /// Signalled when an empty queue gets its first byte or closes.
    ready: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits for output and swaps it into the empty `batch`. Returns the number of bytes dropped
    /// after it, or `None` once the queue is closed and empty.
    fn take(&self, batch: &mut Vec<u8>) -> Option<u64> {
        let mut queue = self
            .ready
            .wait_while(self.lock(), |queue| queue.bytes.is_empty() && !queue.closed)
            .unwrap_or_else(PoisonError::into_inner);
        if queue.bytes.is_empty() {
            return None;
        }
        mem::swap(&mut queue.bytes, batch);
        Some(mem::take(&mut queue.dropped))
    }
}

/// Queues console output without ever blocking. Dropping it lets the `console` thread end once
/// everything queued is written.
pub(crate) struct ConsoleWriter(Arc<Shared>);

impl Write for ConsoleWriter {
    /// Always accepts all of `buf`; what does not fit into the queue is dropped.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut queue = self.0.lock();
        let (queued, dropped) = buf.split_at(buf.len().min(QUEUE_CAPACITY - queue.bytes.len()));
        let was_empty = queue.bytes.is_empty();
        let first_drop = queue.dropped == 0 && !dropped.is_empty();
        queue.bytes.extend_from_slice(queued);
        queue.dropped += dropped.len() as u64;
        drop(queue);

        if was_empty {
            self.0.ready.notify_one();
        }
        if first_drop {
            warn!("Nobody reads the guest console; dropping its output");
        }
        Ok(buf.len())
    }

    /// Does nothing: the `console` thread flushes every batch.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for ConsoleWriter {
    fn drop(&mut self) {
        self.0.lock().closed = true;
        self.0.ready.notify_one();
    }
}

/// The running `console` thread. Dropping it detaches the thread.
pub(crate) struct ConsoleThread {
    /// Disconnects when the thread ends.
    ended: mpsc::Receiver<()>,
}

impl ConsoleThread {
    /// Waits until everything queued is written, which takes the [`ConsoleWriter`] being dropped.
    /// Gives up after `timeout` and returns false: the thread may be stuck in a write that never
    /// ends, and then only the end of the process ends it.
    pub(crate) fn wait(self, timeout: Duration) -> bool {
        self.ended.recv_timeout(timeout) == Err(RecvTimeoutError::Disconnected)
    }
}

/// Starts the `console` thread, which writes to `out` what is written to the [`ConsoleWriter`].
pub(crate) fn spawn(
    out: impl Write + Send + 'static,
) -> io::Result<(ConsoleWriter, ConsoleThread)> {
    let shared = Arc::new(Shared::default());
    let writer = ConsoleWriter(shared.clone());
    let (ended_tx, ended) = mpsc::channel();
    thread::Builder::new()
        .name("console".into())
        .spawn(move || {
            let _ended_tx = ended_tx;
            run(&shared, out);
        })?;
    Ok((writer, ConsoleThread { ended }))
}

fn run(shared: &Shared, mut out: impl Write) {
    let mut batch = Vec::new();
    while let Some(dropped) = shared.take(&mut batch) {
        // Later output may still get through, for example to a terminal that was busy.
        if let Err(error) = out.write_all(&batch).and_then(|()| out.flush()) {
            error!("Failed to write guest console output: {error}");
        }
        batch.clear();
        if dropped > 0 {
            warn!("Dropped {dropped} bytes of guest console output that nobody read in time");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, Read, Write};
    use std::time::Duration;

    use super::{QUEUE_CAPACITY, spawn};

    const TIMEOUT: Duration = Duration::from_secs(10);

    #[test]
    fn everything_queued_is_written_before_the_thread_ends() {
        let (mut reader, pipe) = io::pipe().unwrap();
        let (mut writer, thread) = spawn(pipe).unwrap();
        for byte in b"hello" {
            writer.write_all(&[*byte]).unwrap();
        }
        writer.write_all(b", world").unwrap();
        drop(writer);

        assert!(thread.wait(TIMEOUT));
        let mut output = String::new();
        reader.read_to_string(&mut output).unwrap();
        assert_eq!(output, "hello, world");
    }

    #[test]
    fn a_reader_that_stalls_costs_output_but_never_blocks_the_writer() {
        let (mut reader, pipe) = io::pipe().unwrap();
        let (mut writer, thread) = spawn(pipe).unwrap();

        // More than the queue, the batch being written and the pipe can hold together.
        let input: Vec<u8> = (0..4 * QUEUE_CAPACITY).map(|i| (i / 251) as u8).collect();
        for chunk in input.chunks(1000) {
            writer.write_all(chunk).unwrap();
        }
        drop(writer);
        assert!(!thread.wait(Duration::from_millis(50)));

        let mut output = Vec::new();
        reader.read_to_end(&mut output).unwrap();
        assert!(output.len() >= QUEUE_CAPACITY && output.len() < input.len());
        assert!(input.starts_with(&output[..QUEUE_CAPACITY]));
    }

    #[test]
    fn output_after_a_failed_write_is_still_tried() {
        struct FailsOnce<W>(bool, W);
        impl<W: Write> Write for FailsOnce<W> {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if !self.0 {
                    self.0 = true;
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                self.1.write(buf)
            }

            fn flush(&mut self) -> io::Result<()> {
                self.1.flush()
            }
        }

        let (mut reader, pipe) = io::pipe().unwrap();
        let (mut writer, thread) = spawn(FailsOnce(false, pipe)).unwrap();
        let mut byte = [0];
        // The first batch is lost; keep writing until a later one arrives.
        let sender = std::thread::spawn(move || {
            for _ in 0..1000 {
                writer.write_all(b"x").unwrap();
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        reader.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"x");
        sender.join().unwrap();
        assert!(thread.wait(TIMEOUT));
    }
}
