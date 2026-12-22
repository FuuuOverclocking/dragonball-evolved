//! Host side of the guest's character devices.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use rustix::termios::{self, OptionalActions, Termios};

use crate::console::{self, ConsoleThread};
use crate::machine::Endpoint;

/// Takes output of the guest without ever blocking.
pub(crate) type Output = Box<dyn Write + Send>;

/// An open endpoint.
pub(crate) struct Streams {
    /// `None` if there is no input. Reading from it blocks while there is nothing to read.
    pub input: Option<OwnedFd>,
    pub output: Output,
    /// Writes the output out, if that may block, and ends after `output` is dropped.
    pub thread: Option<ConsoleThread>,
}

pub(crate) fn open(endpoint: &Endpoint) -> io::Result<Streams> {
    let (input, (writer, thread)) = match endpoint {
        Endpoint::Null => {
            return Ok(Streams {
                input: None,
                output: Box::new(io::sink()),
                thread: None,
            });
        }
        Endpoint::Stdio => {
            let input = io::stdin().as_fd().try_clone_to_owned()?;
            (Some(input), console::spawn(io::stdout())?)
        }
        Endpoint::File(path) => (None, console::spawn(append_to(path)?)?),
    };
    Ok(Streams {
        input,
        output: Box::new(writer),
        thread: Some(thread),
    })
}

/// Has the terminal on stdin, if it is one, pass on every key to the guest, until this is dropped.
///
/// That includes Ctrl-C, so a user stops the VMM from inside the guest, by the API or by a signal
/// from elsewhere. A VMM that is killed cannot undo it; `stty sane` does.
pub(crate) struct RawTerminal {
    original: Termios,
}

impl RawTerminal {
    /// Returns `None` if stdin is not a terminal.
    pub(crate) fn enter() -> io::Result<Option<Self>> {
        let stdin = io::stdin();
        if !termios::isatty(&stdin) {
            return Ok(None);
        }
        let original = termios::tcgetattr(&stdin)?;
        let mut raw = original.clone();
        raw.make_raw();
        // Log lines on the same terminal end without a carriage return, and to what the guest prints
        // this only adds a second one.
        raw.output_modes = original.output_modes;
        termios::tcsetattr(&stdin, OptionalActions::Now, &raw)?;
        Ok(Some(Self { original }))
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        // Does not wait for output, which nobody may be reading.
        let _ = termios::tcsetattr(io::stdin(), OptionalActions::Now, &self.original);
    }
}

fn append_to(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        // Do not wait for a reader if this is a FIFO. Files ignore it.
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use std::{env, fs, process};

    use super::*;

    #[test]
    fn a_file_keeps_what_it_had_and_must_be_one() {
        let path = env::temp_dir().join(format!("dbe-endpoint-{}", process::id()));
        for line in ["first\n", "second\n"] {
            let Streams {
                input,
                mut output,
                thread,
            } = open(&Endpoint::File(path.clone())).unwrap();
            assert!(input.is_none());
            output.write_all(line.as_bytes()).unwrap();
            drop(output);
            assert!(thread.unwrap().wait(Duration::from_secs(10)));
        }
        let content = fs::read_to_string(&path).unwrap();
        fs::remove_file(&path).unwrap();
        assert_eq!(content, "first\nsecond\n");

        let device = Endpoint::File("/dev/null".into());
        assert!(open(&device).is_err());
    }
}
