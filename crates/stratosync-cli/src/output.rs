//! `print!` and friends for the whole crate, replacing the standard ones.
//!
//! The standard macros panic when the reader has gone away, as in
//! `stratosync conflicts | head`. That would also stop commands that print while
//! they work, such as `conflicts resolve --all`, halfway through. Here the rest of
//! the output is dropped and the command carries on. Any other error still panics.

use std::fmt::Arguments;
use std::io::{ErrorKind, Write};

pub fn write(mut to: impl Write, name: &str, text: Arguments) {
    match to.write_fmt(text) {
        Err(e) if e.kind() != ErrorKind::BrokenPipe => panic!("failed printing to {name}: {e}"),
        // Printed, or nobody is reading any more.
        _ => {}
    }
}

macro_rules! print {
    ($($arg:tt)*) => {
        $crate::output::write(std::io::stdout(), "stdout", format_args!($($arg)*))
    };
}

macro_rules! println {
    () => { print!("\n") };
    ($($arg:tt)*) => { print!("{}\n", format_args!($($arg)*)) };
}

macro_rules! eprintln {
    ($($arg:tt)*) => {
        $crate::output::write(std::io::stderr(), "stderr",
                              format_args!("{}\n", format_args!($($arg)*)))
    };
}

#[cfg(test)]
mod tests {
    use super::write;
    use std::io::{Error, ErrorKind, Result, Write};

    struct Fails(ErrorKind);

    impl Write for Fails {
        fn write(&mut self, _: &[u8]) -> Result<usize> { Err(Error::from(self.0)) }
        fn flush(&mut self) -> Result<()> { Ok(()) }
    }

    #[test]
    fn carries_on_when_nobody_reads() {
        write(Fails(ErrorKind::BrokenPipe), "stderr", format_args!("x"));
    }

    #[test]
    #[should_panic(expected = "failed printing to stderr")]
    fn other_errors_are_not_hidden() {
        write(Fails(ErrorKind::PermissionDenied), "stderr", format_args!("x"));
    }
}
