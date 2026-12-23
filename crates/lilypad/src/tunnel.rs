//! One TCP connection over one QUIC stream.

use iroh::endpoint::{RecvStream, SendStream, VarInt};
use std::io;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

/// Big enough for bulk, small enough not to matter. Each direction has one buffer; the rest waits in the
/// kernel or in QUIC's windows, so a slow reader slows down the writer.
const BUFFER: usize = 16 * 1024;
const BROKEN: VarInt = VarInt::from_u32(1);

/// Copies both ways until both are done. The end of one direction is passed on while the other goes on;
/// a broken connection on one side becomes a broken connection on the other.
pub async fn pump(mut tcp: TcpStream, mut send: SendStream, mut recv: RecvStream) {
    let _ = tcp.set_nodelay(true);
    let done = {
        let (mut from_tcp, mut to_tcp) = tcp.split();
        let out = async {
            let mut buf = vec![0; BUFFER];
            loop {
                match from_tcp.read(&mut buf).await? {
                    0 => break,
                    n => send.write_all(&buf[..n]).await?,
                }
            }
            send.finish().map_err(io::Error::other)?;
            // Done when the other side has everything, so that nobody hangs up before.
            match send.stopped().await {
                Ok(None) => Ok(()),
                _ => Err(io::Error::from(io::ErrorKind::ConnectionReset)),
            }
        };
        let back = async {
            let mut buf = vec![0; BUFFER];
            while let Some(n) = recv.read(&mut buf).await.map_err(io::Error::other)? {
                to_tcp.write_all(&buf[..n]).await?;
            }
            to_tcp.shutdown().await
        };
        tokio::try_join!(out, back)
    };
    if let Err(e) = done {
        tracing::debug!("tunnel broke: {e}");
        let _ = send.reset(BROKEN);
        let _ = recv.stop(BROKEN);
        // Closing with this set sends a reset instead of a goodbye.
        let _ = tcp.set_zero_linger();
    }
}
