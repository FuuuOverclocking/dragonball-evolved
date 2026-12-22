//! Host side of the guest's character devices.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use crate::console::{self, ConsoleThread};
use crate::machine::Endpoint;

/// Takes output of the guest without ever blocking.
pub(crate) type Output = Box<dyn Write + Send>;

/// Opens `endpoint` for output. The thread that writes it out, if it takes one, ends after the
/// output is dropped.
pub(crate) fn open_output(endpoint: &Endpoint) -> io::Result<(Output, Option<ConsoleThread>)> {
    let (writer, thread) = match endpoint {
        Endpoint::Null => return Ok((Box::new(io::sink()), None)),
        Endpoint::Stdio => console::spawn(io::stdout())?,
        Endpoint::File(path) => console::spawn(append_to(path)?)?,
    };
    Ok((Box::new(writer), Some(thread)))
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
            let (mut output, thread) = open_output(&Endpoint::File(path.clone())).unwrap();
            output.write_all(line.as_bytes()).unwrap();
            drop(output);
            assert!(thread.unwrap().wait(Duration::from_secs(10)));
        }
        let content = fs::read_to_string(&path).unwrap();
        fs::remove_file(&path).unwrap();
        assert_eq!(content, "first\nsecond\n");

        let device = Endpoint::File("/dev/null".into());
        assert!(open_output(&device).is_err());
    }
}
