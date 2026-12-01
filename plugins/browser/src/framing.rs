//! Native messaging framing: a u32 length in native byte order, then that
//! many bytes of UTF-8 JSON.

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Browser → host messages may be up to 64 MiB; screenshots are the big
/// ones. Anything larger is refused instead of allocated.
pub const MAX_INBOUND: usize = 64 * 1024 * 1024;
/// Host → browser messages are capped at 1 MiB by Chrome and Firefox.
pub const MAX_OUTBOUND: usize = 1024 * 1024;

/// `Ok(None)` on clean EOF before a frame starts.
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> std::io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let n = u32::from_ne_bytes(len) as usize;
    if n > MAX_INBOUND {
        return Err(std::io::Error::other(format!(
            "frame of {n} bytes exceeds {MAX_INBOUND}"
        )));
    }
    let mut buf = vec![0u8; n];
    r.read_exact(&mut buf).await?;
    Ok(Some(buf))
}

pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, msg: &[u8]) -> std::io::Result<()> {
    if msg.len() > MAX_OUTBOUND {
        return Err(std::io::Error::other(format!(
            "message of {} bytes exceeds the browser's {MAX_OUTBOUND}-byte limit",
            msg.len()
        )));
    }
    w.write_all(&(msg.len() as u32).to_ne_bytes()).await?;
    w.write_all(msg).await?;
    w.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn round_trip_eof_and_limits() {
        let (mut a, mut b) = tokio::io::duplex(1 << 16);
        write_frame(&mut a, br#"{"x":1}"#).await.unwrap();
        drop(a);
        assert_eq!(read_frame(&mut b).await.unwrap().unwrap(), br#"{"x":1}"#);
        assert!(read_frame(&mut b).await.unwrap().is_none(), "clean EOF");

        let (mut a, _b) = tokio::io::duplex(16);
        assert!(write_frame(&mut a, &vec![b'a'; MAX_OUTBOUND + 1])
            .await
            .is_err());

        let (mut a, mut b) = tokio::io::duplex(16);
        a.write_all(&((MAX_INBOUND as u32) + 1).to_ne_bytes())
            .await
            .unwrap();
        assert!(
            read_frame(&mut b).await.is_err(),
            "oversized length refused before alloc"
        );
    }
}
