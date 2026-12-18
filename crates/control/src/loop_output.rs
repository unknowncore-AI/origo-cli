//! Read native event metadata from the execution's durable output. Event bodies
//! stay in that log; incomplete events are represented by byte offsets only.
use crate::{loop_protocol, LoopProtocol, Result};
use aros_execution::{LocalExecutor, OutputStream};
use std::io::{self, Cursor, Read};

const PAGE_BYTES: usize = 64 * 1024;
const INLINE_EVENT_BYTES: u64 = 1024 * 1024;

pub(crate) fn observe(
    executor: &LocalExecutor,
    execution_id: &str,
    protocol: &LoopProtocol,
    start: u64,
    end: u64,
    window_offset: u64,
    window: &[u8],
) -> Result<serde_json::Result<loop_protocol::NativeEvent>> {
    if start >= window_offset && end <= window_offset + window.len() as u64 {
        let bytes = &window[(start - window_offset) as usize..(end - window_offset) as usize];
        return Ok(
            serde_json::from_slice(bytes).map(|value| loop_protocol::observe(protocol, &value))
        );
    }
    let mut reader = OutputReader {
        executor,
        execution_id,
        next: start,
        end,
        page: Cursor::new(Vec::new()),
    };
    let event = if end - start <= INLINE_EVENT_BYTES {
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes)?;
        serde_json::from_slice(&bytes).map(|value| loop_protocol::observe(protocol, &value))
    } else {
        loop_protocol::observe_reader(protocol, reader)
    };
    match event {
        // A missing output page is a read failure, not an invalid native event.
        // Leave the owning cursor unchanged so the same bytes can be retried.
        Err(error) if error.is_io() => Err(error.into()),
        event => Ok(event),
    }
}

struct OutputReader<'a> {
    executor: &'a LocalExecutor,
    execution_id: &'a str,
    next: u64,
    end: u64,
    page: Cursor<Vec<u8>>,
}

impl Read for OutputReader<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        if self.page.position() == self.page.get_ref().len() as u64 {
            if self.next == self.end {
                return Ok(0);
            }
            let count = (self.end - self.next).min(PAGE_BYTES as u64) as usize;
            let page = self
                .executor
                .read_output(self.execution_id, OutputStream::Stdout, self.next, count)
                .map_err(io::Error::other)?;
            if page.data.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "native event output is incomplete",
                ));
            }
            self.next = page.next_offset;
            self.page = Cursor::new(page.data);
        }
        self.page.read(output)
    }
}
