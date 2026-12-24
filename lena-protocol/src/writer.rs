//! High-throughput, zero-interleaving ND-EDN buffered writer for multi-threaded adapters.
//!
//! Each worker thread owns a [`WorkerEdnBuffer`] (flushing at 64 KiB on complete newline
//! boundaries) that feeds a bounded `sync_channel` into a single dedicated writer thread
//! owning a 256 KiB `BufWriter` over `stdout` (or a custom sink in tests).

use std::io::{self, BufWriter, Write};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::{self, JoinHandle};

use crate::sidecar::FileDoneMarker;

/// Default capacity (`256 KiB`) for the dedicated writer thread's `BufWriter`.
pub const DEFAULT_STDOUT_BUF_CAPACITY: usize = 256 * 1024;

/// Default flush threshold (`64 KiB`) for each worker's local [`WorkerEdnBuffer`].
pub const DEFAULT_WORKER_FLUSH_THRESHOLD: usize = 64 * 1024;

/// Default bounded channel depth between worker buffers and the writer thread.
pub const DEFAULT_CHANNEL_BOUND: usize = 32;

/// Summary statistics returned by [`EdnWriter::finish`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WriterStats {
    pub lines_written: u64,
    pub bytes_written: u64,
    pub chunks_flushed: u64,
}

struct WriteChunk {
    data: Vec<u8>,
    lines: u64,
}

fn run_writer_loop<W: Write>(
    sink: W,
    buf_capacity: usize,
    rx: Receiver<WriteChunk>,
) -> io::Result<WriterStats> {
    let mut writer = BufWriter::with_capacity(buf_capacity, sink);
    let mut stats = WriterStats::default();

    for chunk in rx {
        if !chunk.data.is_empty() {
            writer.write_all(&chunk.data)?;
            stats.bytes_written += u64::try_from(chunk.data.len()).unwrap_or(u64::MAX);
            stats.lines_written += chunk.lines;
            stats.chunks_flushed += 1;
        }
    }

    writer.flush()?;
    Ok(stats)
}

/// Multi-producer, single-consumer buffered ND-EDN writer.
#[allow(clippy::module_name_repetitions)]
pub struct EdnWriter {
    tx: Option<SyncSender<WriteChunk>>,
    handle: Option<JoinHandle<io::Result<WriterStats>>>,
    flush_threshold: usize,
}

impl EdnWriter {
    /// Spawns a dedicated writer thread holding a locked `stdout` wrapped in a 256 KiB
    /// `BufWriter`.
    #[must_use]
    pub fn stdout() -> Self {
        let (tx, rx) = mpsc::sync_channel::<WriteChunk>(DEFAULT_CHANNEL_BOUND);
        let handle = thread::spawn(move || {
            let stdout = io::stdout();
            let locked = stdout.lock();
            run_writer_loop(locked, DEFAULT_STDOUT_BUF_CAPACITY, rx)
        });

        Self {
            tx: Some(tx),
            handle: Some(handle),
            flush_threshold: DEFAULT_WORKER_FLUSH_THRESHOLD,
        }
    }

    /// Spawns a dedicated writer thread targeting an arbitrary `Write + Send + 'static` sink.
    #[must_use]
    pub fn with_sink<W: Write + Send + 'static>(
        sink: W,
        buf_capacity: usize,
        flush_threshold: usize,
        channel_bound: usize,
    ) -> Self {
        let buf_cap = buf_capacity.max(1);
        let threshold = flush_threshold.max(1);
        let bound = channel_bound.max(1);
        let (tx, rx) = mpsc::sync_channel::<WriteChunk>(bound);
        let handle = thread::spawn(move || run_writer_loop(sink, buf_cap, rx));

        Self {
            tx: Some(tx),
            handle: Some(handle),
            flush_threshold: threshold,
        }
    }

    /// Creates a new per-worker [`WorkerEdnBuffer`] connected to this writer.
    ///
    /// # Panics
    /// Panics only if called after internal shutdown (unreachable via public API because
    /// [`Self::finish`] takes `self` by value).
    #[must_use]
    pub fn worker_buffer(&self) -> WorkerEdnBuffer {
        let tx = self
            .tx
            .as_ref()
            .expect("EdnWriter channel closed before finish")
            .clone();
        WorkerEdnBuffer {
            tx,
            buf: Vec::with_capacity(self.flush_threshold),
            lines: 0,
            flush_threshold: self.flush_threshold,
            last_error: None,
        }
    }

    /// Closes the writer channel, waits for the writer thread to drain and flush all buffered
    /// chunks, and returns cumulative [`WriterStats`].
    ///
    /// All [`WorkerEdnBuffer`] instances should be flushed and dropped before calling `finish`,
    /// otherwise `finish` will block until the remaining worker buffers drop.
    ///
    /// # Errors
    /// Returns any I/O error encountered by the writer thread (or an error if the writer thread
    /// panicked).
    pub fn finish(mut self) -> io::Result<WriterStats> {
        drop(self.tx.take());
        match self.handle.take() {
            Some(handle) => match handle.join() {
                Ok(res) => res,
                Err(_) => Err(io::Error::other("EDN writer thread panicked")),
            },
            None => Ok(WriterStats::default()),
        }
    }
}

impl Drop for EdnWriter {
    fn drop(&mut self) {
        drop(self.tx.take());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Thread-local ND-EDN buffer feeding an [`EdnWriter`] on complete newline boundaries.
pub struct WorkerEdnBuffer {
    tx: SyncSender<WriteChunk>,
    buf: Vec<u8>,
    lines: u64,
    flush_threshold: usize,
    last_error: Option<io::Error>,
}

impl WorkerEdnBuffer {
    /// Appends a single ND-EDN line (trimming any trailing `\r` / `\n`) and flushes when the
    /// buffer reaches its configured byte threshold.
    ///
    /// Empty lines are ignored.
    ///
    /// # Errors
    /// Returns [`io::ErrorKind::BrokenPipe`] if the writer thread has already terminated.
    pub fn push_line(&mut self, line: &str) -> io::Result<()> {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            return Ok(());
        }
        debug_assert!(
            !trimmed.contains('\n'),
            "ND-EDN line must not contain embedded newlines"
        );

        self.buf.extend_from_slice(trimmed.as_bytes());
        self.buf.push(b'\n');
        self.lines += 1;

        if self.buf.len() >= self.flush_threshold {
            self.flush()?;
        }
        Ok(())
    }

    /// Appends a causal `;@FILE_DONE:` marker strictly after the preceding facts in this worker's
    /// buffer.
    ///
    /// # Errors
    /// Returns an I/O error if flushing to the writer thread fails.
    pub fn push_file_done(&mut self, marker: &FileDoneMarker) -> io::Result<()> {
        let line = marker.format_marker_line();
        self.push_line(&line)
    }

    /// Flushes any currently buffered complete lines to the writer thread.
    ///
    /// # Errors
    /// Returns any stored I/O error or [`io::ErrorKind::BrokenPipe`] if the writer channel closed.
    pub fn flush(&mut self) -> io::Result<()> {
        if let Some(err) = self.last_error.take() {
            return Err(err);
        }
        if self.buf.is_empty() {
            return Ok(());
        }

        let data = std::mem::replace(&mut self.buf, Vec::with_capacity(self.flush_threshold));
        let lines = std::mem::take(&mut self.lines);
        if self.tx.send(WriteChunk { data, lines }).is_err() {
            let err = io::Error::new(io::ErrorKind::BrokenPipe, "EDN writer channel closed");
            self.last_error = Some(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "EDN writer channel closed",
            ));
            return Err(err);
        }
        Ok(())
    }

    /// Returns the number of bytes currently buffered locally in this worker.
    #[must_use]
    pub fn buffered_bytes(&self) -> usize {
        self.buf.len()
    }

    /// Returns the last I/O error encountered by this worker buffer, if any.
    #[must_use]
    pub fn last_error(&self) -> Option<&io::Error> {
        self.last_error.as_ref()
    }
}

impl Drop for WorkerEdnBuffer {
    fn drop(&mut self) {
        if !self.buf.is_empty() {
            let data = std::mem::take(&mut self.buf);
            let lines = std::mem::take(&mut self.lines);
            if self.tx.send(WriteChunk { data, lines }).is_err() {
                self.last_error = Some(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "EDN writer channel closed during drop",
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex, PoisonError};

    #[derive(Clone, Default)]
    struct VecSink(Arc<Mutex<Vec<u8>>>);

    impl VecSink {
        fn contents(&self) -> String {
            let guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            String::from_utf8(guard.clone()).expect("output must be valid UTF-8")
        }
    }

    impl Write for VecSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            guard.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct FailingSink {
        fail_after: usize,
        written: usize,
    }

    impl Write for FailingSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.written >= self.fail_after {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "simulated sink failure",
                ));
            }
            self.written += buf.len();
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "simulated flush failure",
            ))
        }
    }

    #[test]
    fn test_worker_line_trimming_and_empty_line_skipping() {
        let sink = VecSink::default();
        let writer = EdnWriter::with_sink(sink.clone(), 4096, 1024, 8);
        {
            let mut worker = writer.worker_buffer();
            worker.push_line("").expect("empty line ok");
            worker.push_line("\r\n").expect("crlf empty ok");
            worker
                .push_line("[[:db/add 1 :symbol/name \"a\"]]\r\n")
                .expect("push ok");
            worker
                .push_line("[[:db/add 2 :symbol/name \"b\"]]")
                .expect("push ok");
            worker.flush().expect("flush ok");
        }

        let stats = writer.finish().expect("finish ok");
        assert_eq!(stats.lines_written, 2);
        let output = sink.contents();
        assert_eq!(
            output,
            "[[:db/add 1 :symbol/name \"a\"]]\n[[:db/add 2 :symbol/name \"b\"]]\n"
        );
    }

    #[test]
    fn test_eight_worker_zero_interleaving_stress_with_file_done() {
        let sink = VecSink::default();
        // Small threshold (512 bytes) to trigger frequent concurrent chunk flushes
        let writer = EdnWriter::with_sink(sink.clone(), 4096, 512, 16);
        let num_workers = 8usize;
        let files_per_worker = 25usize;
        let facts_per_file = 12usize;

        let mut handles = Vec::with_capacity(num_workers);
        for w in 0..num_workers {
            let mut worker = writer.worker_buffer();
            handles.push(thread::spawn(move || {
                for f in 0..files_per_worker {
                    for k in 0..facts_per_file {
                        let line = format!(
                            "[[:db/add {w}{f:02}{k:02} :symbol/name \"fn_{w}_{f}_{k}\"] [:db/add {w}{f:02}{k:02} :location/file \"src/w{w}_f{f}.rs\"]]"
                        );
                        worker.push_line(&line).expect("push_line failed");
                    }
                    let marker = FileDoneMarker {
                        file: format!("/repo/src/w{w}_f{f}.rs"),
                        rel_path: format!("src/w{w}_f{f}.rs"),
                        bytes: 1024,
                        facts: u64::try_from(facts_per_file).unwrap_or(0),
                    };
                    worker
                        .push_file_done(&marker)
                        .expect("push_file_done failed");
                }
                worker.flush().expect("worker flush failed");
            }));
        }

        for h in handles {
            h.join().expect("worker panicked");
        }

        let stats = writer.finish().expect("writer finish failed");
        let expected_lines = num_workers * files_per_worker * (facts_per_file + 1);
        assert_eq!(
            stats.lines_written,
            u64::try_from(expected_lines).unwrap_or(0)
        );
        assert!(stats.chunks_flushed >= 8);

        let output = sink.contents();
        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(lines.len(), expected_lines);

        let mut marker_count = 0usize;
        for line in lines {
            if let Some(marker) = FileDoneMarker::parse_marker_line(line) {
                assert_eq!(marker.bytes, 1024);
                assert_eq!(marker.facts, u64::try_from(facts_per_file).unwrap_or(0));
                marker_count += 1;
            } else {
                assert!(
                    line.starts_with("[[:db/add ") && line.ends_with("]]"),
                    "interleaved or corrupted EDN line: {line}"
                );
            }
        }
        assert_eq!(marker_count, num_workers * files_per_worker);
    }

    #[test]
    fn test_sink_error_propagation() {
        let sink = FailingSink {
            fail_after: 16,
            written: 0,
        };
        let writer = EdnWriter::with_sink(sink, 32, 32, 4);
        {
            let mut worker = writer.worker_buffer();
            for i in 0..20 {
                let line = format!("[[:db/add {i} :symbol/name \"overflow_{i}\"]]");
                if worker.push_line(&line).is_err() {
                    break;
                }
            }
            let _ = worker.flush();
        }

        let err = writer
            .finish()
            .expect_err("writer.finish must surface underlying sink error");
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }
}
