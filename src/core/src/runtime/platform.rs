//! Keep socket policy and process-control differences out of the request path.
use crate::Result;
use std::{
    io,
    net::{SocketAddr, TcpListener},
};

pub(crate) fn bind_listener(address: SocketAddr) -> io::Result<TcpListener> {
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(address),
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;
    // Follow std/Mio: Windows SO_REUSEADDR permits rebinding an active listener.
    // Leaving it disabled is NOT a claim of SO_EXCLUSIVEADDRUSE protection;
    // socket2 currently has no safe API for that option.
    #[cfg(not(windows))]
    socket.set_reuse_address(true)?;
    #[cfg(windows)]
    {
        socket.set_reuse_address(false)?;
        socket.set_no_inherit(true)?;
    }
    socket.set_nonblocking(true)?;
    socket.bind(&address.into())?;
    socket.listen(1024)?;
    Ok(socket.into())
}

/// Register synchronously, before binding/starting workers. A successful health
/// check must never race installation of the graceful-shutdown handlers.
pub(crate) struct ShutdownSignals {
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(windows)]
    interrupt: tokio::signal::windows::CtrlC,
    #[cfg(windows)]
    ctrl_break: tokio::signal::windows::CtrlBreak,
    #[cfg(windows)]
    close: tokio::signal::windows::CtrlClose,
    #[cfg(windows)]
    logoff: tokio::signal::windows::CtrlLogoff,
    #[cfg(windows)]
    shutdown: tokio::signal::windows::CtrlShutdown,
}
impl ShutdownSignals {
    pub(crate) fn new() -> Result<Self> {
        Ok(Self {
            #[cfg(unix)]
            interrupt: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?,
            #[cfg(unix)]
            terminate: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?,
            #[cfg(windows)]
            interrupt: tokio::signal::windows::ctrl_c()?,
            #[cfg(windows)]
            ctrl_break: tokio::signal::windows::ctrl_break()?,
            #[cfg(windows)]
            close: tokio::signal::windows::ctrl_close()?,
            #[cfg(windows)]
            logoff: tokio::signal::windows::ctrl_logoff()?,
            #[cfg(windows)]
            shutdown: tokio::signal::windows::ctrl_shutdown()?,
        })
    }
    pub(crate) async fn wait(mut self) -> Result<()> {
        #[cfg(unix)]
        let signal = tokio::select! {
            _ = self.interrupt.recv() => "SIGINT",
            _ = self.terminate.recv() => "SIGTERM",
        };
        #[cfg(windows)]
        let signal = tokio::select! {
            _ = self.interrupt.recv() => "CTRL_C_EVENT",
            _ = self.ctrl_break.recv() => "CTRL_BREAK_EVENT",
            _ = self.close.recv() => "CTRL_CLOSE_EVENT",
            _ = self.logoff.recv() => "CTRL_LOGOFF_EVENT",
            _ = self.shutdown.recv() => "CTRL_SHUTDOWN_EVENT",
        };
        #[cfg(not(any(unix, windows)))]
        let signal = {
            tokio::signal::ctrl_c().await?;
            "ctrl-c"
        };
        tracing::info!(signal, "shutdown requested");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Read, net::TcpStream, sync::mpsc, thread, time::Duration};
    use tokio::{io::AsyncWriteExt, sync::oneshot, time::timeout};

    #[test]
    fn listener_is_nonblocking_and_uses_platform_reuse_policy() {
        let listener = bind_listener("127.0.0.1:0".parse().unwrap()).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            socket2::SockRef::from(&listener).reuse_address().unwrap(),
            !cfg!(windows)
        );
    }

    #[test]
    fn second_listener_cannot_bind_an_active_address() {
        let listener = bind_listener("127.0.0.1:0".parse().unwrap()).unwrap();
        assert!(bind_listener(listener.local_addr().unwrap()).is_err());
    }

    // Exercise the actual topology, including both reactors existing at once,
    // an idle-to-ready transition on each, and dropping one clone before the
    // remaining reactor accepts. No raw I/O bypasses Mio on the server side.
    #[test]
    fn listener_clones_work_across_independent_reactors()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let listener = bind_listener("127.0.0.1:0".parse()?)?;
        let address = listener.local_addr()?;
        let (ready_tx, ready_rx) = mpsc::channel();
        let mut workers = Vec::new();
        let mut gates = Vec::new();
        for _ in 0..2 {
            let listener = listener.try_clone()?;
            let ready = ready_tx.clone();
            let (tx, rx) = oneshot::channel();
            gates.push(tx);
            workers.push(thread::spawn(move || -> io::Result<()> {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?
                    .block_on(async {
                        let listener = tokio::net::TcpListener::from_std(listener)?;
                        ready.send(()).map_err(io::Error::other)?;
                        rx.await.map_err(io::Error::other)?;
                        for _ in 0..2 {
                            timeout(Duration::from_secs(5), async {
                                let (mut socket, _) = listener.accept().await?;
                                socket.write_all(b"ok").await
                            })
                            .await
                            .map_err(io::Error::other)??;
                        }
                        Ok(())
                    })
            }));
        }
        drop(listener);
        drop(ready_tx);
        for _ in 0..2 {
            ready_rx.recv_timeout(Duration::from_secs(5))?;
        }
        for (gate, worker) in gates.into_iter().zip(workers) {
            gate.send(()).expect("worker stopped before accepting");
            for _ in 0..2 {
                let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(5))?;
                stream.set_read_timeout(Some(Duration::from_secs(5)))?;
                let mut response = [0; 2];
                stream.read_exact(&mut response)?;
                assert_eq!(&response, b"ok");
            }
            worker.join().expect("reactor panicked")?;
        }
        Ok(())
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_console_handlers_register_without_a_signal() {
        let signals = ShutdownSignals::new().unwrap();
        assert!(
            timeout(Duration::from_millis(20), signals.wait())
                .await
                .is_err()
        );
    }
}
