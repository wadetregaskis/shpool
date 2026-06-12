//! The `events` subcommand: connect to the daemon's events socket and
//! stream each line to stdout.
//!
//! The daemon-side protocol and fan-out machinery live in
//! `crate::daemon::events`.

use std::{
    io::{self, BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::Path,
};

use anyhow::Context;

/// Connect to the events socket, copy each line to stdout, and flush per
/// line so the stream is usable in pipes (`shpool events | jq`). Returns
/// when the daemon closes the connection.
pub fn run(socket_path: &Path) -> anyhow::Result<()> {
    let stream = UnixStream::connect(socket_path)
        .with_context(|| format!("connecting to events socket {:?}", socket_path))?;
    pump_events(BufReader::new(stream), io::stdout().lock())
}

/// Copy complete lines from the reader to the writer, flushing per line.
/// An unterminated trailing fragment (the connection dropping mid-event,
/// e.g. because the daemon dropped us as a slow subscriber while writing)
/// is discarded rather than emitted: handing a truncated event to a
/// downstream consumer like jq would make it error out.
fn pump_events<R: BufRead, W: Write>(mut reader: R, mut out: W) -> anyhow::Result<()> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).context("reading event")?;
        if n == 0 {
            return Ok(()); // EOF
        }
        if !line.ends_with('\n') {
            eprintln!("shpool: events stream ended mid-event, dropping partial event");
            return Ok(());
        }
        out.write_all(line.as_bytes()).context("writing event")?;
        out.flush().context("flushing stdout")?;
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn complete_lines_pass_through() {
        let input = b"{\"a\":1}\n{\"b\":2}\n";
        let mut out: Vec<u8> = vec![];
        pump_events(io::Cursor::new(&input[..]), &mut out).unwrap();
        assert_eq!(out, input);
    }

    #[test]
    fn truncated_final_event_is_dropped() {
        // the stream dies mid-event; the fragment must not be emitted as
        // if it were a complete event
        let input = b"{\"a\":1}\n{\"b\":";
        let mut out: Vec<u8> = vec![];
        pump_events(io::Cursor::new(&input[..]), &mut out).unwrap();
        assert_eq!(out, b"{\"a\":1}\n");
    }
}
