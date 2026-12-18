use std::{
    fs::File,
    io::{self, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

/// Input progresses independently of both output pipes. Native process-tree
/// cleanup releases blocked Windows writes; Unix writes are nonblocking.
pub(crate) struct InputWriter {
    stop: Arc<AtomicBool>,
    release: Option<mpsc::Sender<()>>,
    writer: Option<JoinHandle<io::Result<()>>>,
}

impl InputWriter {
    pub(crate) fn start(mut pipe: File, data: Vec<u8>, keep_open: bool) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let (release, released) = mpsc::channel();
        let writer = thread::Builder::new()
            .name("execution-input".into())
            .spawn(move || {
                let mut remaining = data.as_slice();
                while !remaining.is_empty() {
                    if stopped.load(Ordering::Acquire) {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    match pipe.write(remaining) {
                        Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                        Ok(count) => remaining = &remaining[count..],
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) => return Err(error),
                    }
                }
                pipe.flush()?;
                if keep_open {
                    let _ = released.recv();
                }
                Ok(())
            })?;
        Ok(Self {
            stop,
            release: Some(release),
            writer: Some(writer),
        })
    }

    /// Call after the native tree exits or is terminated so an unread pipe
    /// cannot hold this join. Early error paths drop the native owner as well.
    pub(crate) fn finish(mut self) -> io::Result<()> {
        self.stop.store(true, Ordering::Release);
        self.release.take();
        self.writer
            .take()
            .expect("input writer exists")
            .join()
            .map_err(|_| io::Error::other("process input writer failed"))?
    }
}

impl Drop for InputWriter {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.release.take();
    }
}
