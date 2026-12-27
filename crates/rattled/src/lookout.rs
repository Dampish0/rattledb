//! How an idle session that listens waits for two things at once: its client's next message and
//! its mailbox. A thread can wait only for one of them, so a small second one watches the socket,
//! and only while the session is idle. Neither wakes up without a reason.

use std::io;
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

/// The watching thread only looks at one byte.
const STACK: usize = 64 * 1024;

pub enum Woken {
    /// The client has sent something, or is gone.
    Client,
    Mail,
    /// Neither within the time.
    Late,
}

#[derive(Default)]
struct Signs {
    /// The socket is to be watched, or is.
    watched: bool,
    client: bool,
    mail: bool,
    over: bool,
}

pub struct Lookout {
    signs: Mutex<Signs>,
    /// For the session.
    bell: Condvar,
    /// For the watching thread.
    call: Condvar,
    socket: TcpStream,
}

impl Lookout {
    /// `socket` is a second handle of the session's.
    pub fn start(socket: TcpStream) -> io::Result<Arc<Lookout>> {
        let lookout = Arc::new(Lookout { signs: Mutex::new(Signs::default()), bell: Condvar::new(), call: Condvar::new(), socket });
        let own = Arc::clone(&lookout);
        thread::Builder::new().stack_size(STACK).spawn(move || own.watch())?;
        Ok(lookout)
    }

    fn signs(&self) -> MutexGuard<'_, Signs> { self.signs.lock().unwrap_or_else(|e| e.into_inner()) }

    fn watch(&self) {
        loop {
            let mut signs = self.signs();
            while !signs.over && (!signs.watched || signs.client) {
                signs = self.call.wait(signs).unwrap_or_else(|e| e.into_inner());
            }
            if signs.over { return; }
            drop(signs);
            // It takes nothing, so the session finds all of it.
            if let Err(e) = self.socket.peek(&mut [0u8]) {
                if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) { continue; }
            }
            self.signs().client = true;
            self.bell.notify_one();
        }
    }

    /// Wait for the client or for mail, for so long or without end.
    pub fn wait(&self, limit: Option<Duration>) -> Woken {
        let start = Instant::try_now().ok();
        let mut signs = self.signs();
        if !signs.watched {
            signs.watched = true;
            self.call.notify_one();
        }
        loop {
            if signs.client {
                signs.client = false;
                signs.watched = false;
                return Woken::Client;
            }
            if std::mem::take(&mut signs.mail) { return Woken::Mail; }
            let Some(limit) = limit else {
                signs = self.bell.wait(signs).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            let left = limit.saturating_sub(start.map_or(limit, |s| s.elapsed()));
            if left.is_zero() { return Woken::Late; }
            signs = match self.bell.wait_timeout(signs, left) { Ok((signs, _)) => signs, Err(e) => e.into_inner().0 };
        }
    }

    /// Mail has come.
    pub fn ring(&self) {
        self.signs().mail = true;
        self.bell.notify_one();
    }

    /// The session reads no more. Its last words can still be written.
    pub fn end(&self) {
        self.signs().over = true;
        self.call.notify_one();
        let _ = self.socket.shutdown(Shutdown::Read);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn wakes_for_client_and_mail() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let mut session = listener.accept().unwrap().0;
        let lookout = Lookout::start(session.try_clone().unwrap()).unwrap();
        let short = Some(Duration::from_millis(20));
        assert!(matches!(lookout.wait(short), Woken::Late));
        // Mail that came before the wait counts, once.
        lookout.ring();
        assert!(matches!(lookout.wait(None), Woken::Mail));
        assert!(matches!(lookout.wait(short), Woken::Late));
        for _ in 0..3 {
            client.write_all(b"x").unwrap();
            assert!(matches!(lookout.wait(None), Woken::Client));
            // What woke it is still there to be read, and wakes it no more after that.
            assert!(session.read(&mut [0u8; 8]).unwrap() == 1);
            assert!(matches!(lookout.wait(short), Woken::Late));
        }
        drop(client);
        assert!(matches!(lookout.wait(None), Woken::Client));
        lookout.end();
    }
}
