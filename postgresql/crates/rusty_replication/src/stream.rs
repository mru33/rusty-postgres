//! In-memory duplex byte streams for tests.
//!
//! Each end reads what the other end writes, blocking until bytes arrive or
//! the peer closes the stream.  The buffers use a mutex and a condition
//! variable, mirroring the shape of a socket without any platform I/O.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::sync::{Arc, Condvar, Mutex};

struct State {
    queue: VecDeque<u8>,
    closed: bool,
}

struct Channel {
    state: Mutex<State>,
    condvar: Condvar,
}

impl Channel {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                queue: VecDeque::new(),
                closed: false,
            }),
            condvar: Condvar::new(),
        })
    }

    fn push(&self, bytes: &[u8]) -> io::Result<()> {
        let mut state = self.state.lock().expect("duplex mutex is not poisoned");
        if state.closed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "duplex stream closed",
            ));
        }
        state.queue.extend(bytes);
        drop(state);
        self.condvar.notify_all();
        Ok(())
    }

    fn take(&self) -> Vec<u8> {
        let mut state = self.state.lock().expect("duplex mutex is not poisoned");
        state.queue.drain(..).collect()
    }
}

/// One end of an in-memory duplex stream.
#[derive(Clone)]
pub struct DuplexStream {
    read: Arc<Channel>,
    write: Arc<Channel>,
}

impl DuplexStream {
    /// Queues `bytes` as if written by this end.
    pub fn send_bytes(&self, bytes: &[u8]) {
        self.write.push(bytes).expect("duplex peer is open");
    }

    /// Drains everything written by the peer.
    pub fn take_received(&self) -> Vec<u8> {
        self.read.take()
    }
}

/// Creates two connected stream ends.
pub fn duplex() -> (DuplexStream, DuplexStream) {
    let first = Channel::new();
    let second = Channel::new();
    (
        DuplexStream {
            read: first.clone(),
            write: second.clone(),
        },
        DuplexStream {
            read: second,
            write: first,
        },
    )
}

impl Read for DuplexStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut state = self
            .read
            .state
            .lock()
            .expect("duplex mutex is not poisoned");
        loop {
            if !state.queue.is_empty() {
                let count = buf.len().min(state.queue.len());
                for slot in &mut buf[..count] {
                    *slot = state.queue.pop_front().expect("queue is non-empty");
                }
                return Ok(count);
            }
            if state.closed {
                return Ok(0);
            }
            state = self
                .read
                .condvar
                .wait(state)
                .expect("duplex mutex is not poisoned");
        }
    }
}

impl Write for DuplexStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write.push(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
