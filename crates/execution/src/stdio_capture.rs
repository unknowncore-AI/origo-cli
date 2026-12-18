use crate::{platform::ChildProcess, process_input::InputWriter, PreparedStdio, Result};
use std::{
    io::{self, Read},
    process::{ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

pub struct CapturedStdio {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
}

impl PreparedStdio {
    pub fn capture(
        self,
        input: Vec<u8>,
        timeout: Duration,
        max_output_bytes: usize,
    ) -> Result<CapturedStdio> {
        let (mut command, mut owner) = self.into_parts();
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = ChildProcess::spawn_with_input(&mut command)?;
        owner.started()?;
        let input = InputWriter::start(child.take_stdin()?, input, owner.is_supervised())?;
        let mut stdout = child.take_stdout()?;
        let mut stderr = child.take_stderr()?;
        let started = Instant::now();
        let mut output = Vec::new();
        let collected = (|| -> Result<()> {
            loop {
                let progress = read_available(&mut stdout, Some(&mut output), max_output_bytes)?
                    | read_available(&mut stderr, None, 0)?;
                if child.exited()? {
                    break;
                }
                if started.elapsed() >= timeout {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "Private process timed out",
                    )
                    .into());
                }
                if !progress {
                    thread::sleep(Duration::from_millis(2));
                }
            }
            Ok(())
        })();
        if collected.is_err() && owner.is_supervised() {
            owner.cancel()?;
            let stopping = Instant::now();
            while !child.exited()? && stopping.elapsed() < Duration::from_secs(3) {
                thread::sleep(Duration::from_millis(10));
            }
        }
        child.terminate(true)?;
        let status = child.wait()?;
        let input_result = input.finish();
        collected?;
        if let Err(error) = input_result {
            if !matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe | io::ErrorKind::Interrupted
            ) {
                return Err(error.into());
            }
        }
        while read_available(&mut stdout, Some(&mut output), max_output_bytes)? {}
        Ok(CapturedStdio {
            status,
            stdout: output,
        })
    }
}

fn read_available(
    reader: &mut impl Read,
    output: Option<&mut Vec<u8>>,
    maximum: usize,
) -> Result<bool> {
    let mut buffer = [0u8; 8192];
    match reader.read(&mut buffer) {
        Ok(0) => Ok(false),
        Ok(count) => {
            if let Some(output) = output {
                if count > maximum.saturating_sub(output.len()) {
                    return Err(io::Error::new(
                        io::ErrorKind::FileTooLarge,
                        "Private process output exceeded its limit",
                    )
                    .into());
                }
                output.extend_from_slice(&buffer[..count]);
            }
            Ok(true)
        }
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}
