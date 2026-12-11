//! Echo stdin to stdout as each read arrives.
//!
//! The `guest` and `probe` unit tests run a real child as a stand-in for a
//! serial console: bytes in, transcript out. `cat` cannot serve that role on
//! Windows, where its MSYS build buffers stdout when it is a pipe and flushes
//! only at EOF, so a line written by `Guest::send_paced` stays invisible while
//! stdin stays open. This helper flushes every read, which is the contract the
//! harness assumes. It is test support, not part of the shipped `xtask`
//! surface.

use std::io::{self, Read, Write};

fn main() -> io::Result<()> {
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    let mut buffer = [0u8; 4096];
    loop {
        match stdin.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                stdout.write_all(&buffer[..read])?;
                stdout.flush()?;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}
