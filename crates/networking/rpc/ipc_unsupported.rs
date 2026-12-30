//! IPC (`--ipcpath`) needs Unix domain sockets; elsewhere binding one fails.

use std::{
    io,
    path::{Path, PathBuf},
};

use crate::rpc::RpcApiContext;

/// A failure to bind the IPC socket.
#[derive(Debug, thiserror::Error)]
#[error("failed to bind the IPC socket at {}: {source}", path.display())]
pub struct IpcBindError {
    pub path: PathBuf,
    #[source]
    pub source: io::Error,
}

/// The IPC socket. Never bound on this platform.
pub struct IpcListener {
    path: PathBuf,
}

impl IpcListener {
    /// Fails: IPC needs Unix domain sockets.
    pub fn bind(path: &Path) -> Result<Self, IpcBindError> {
        Err(IpcBindError {
            path: path.to_path_buf(),
            source: io::Error::new(io::ErrorKind::Unsupported, "IPC is only supported on Unix"),
        })
    }

    /// The socket's path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Unreachable: no listener is ever bound here.
    pub async fn serve<F>(self, _context: RpcApiContext, _shutdown: F) -> io::Result<()>
    where
        F: std::future::Future<Output = ()> + Send,
    {
        Ok(())
    }
}
