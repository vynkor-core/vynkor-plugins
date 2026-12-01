//! The native host: framed stdio from the browser ⇄ JSON lines on the
//! plugin's socket. It forwards bytes it has checked are single JSON
//! values and nothing else.

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use crate::framing;

/// Relay until either side closes. Generic over the streams so tests can
/// drive it with in-memory pipes.
pub async fn run<BR, BW, SR, SW>(
    mut from_browser: BR,
    mut to_browser: BW,
    from_socket: SR,
    mut to_socket: SW,
) -> Result<(), String>
where
    BR: AsyncRead + Unpin,
    BW: AsyncWrite + Unpin,
    SR: AsyncRead + Unpin,
    SW: AsyncWrite + Unpin,
{
    let upstream = async {
        while let Some(frame) = framing::read_frame(&mut from_browser)
            .await
            .map_err(|e| format!("stdin: {e}"))?
        {
            // Re-serialize: guarantees one line per message on the socket
            // whatever whitespace the browser sent.
            let v: serde_json::Value = serde_json::from_slice(&frame)
                .map_err(|e| format!("browser sent non-JSON: {e}"))?;
            let mut line = serde_json::to_vec(&v).map_err(|e| e.to_string())?;
            line.push(b'\n');
            to_socket
                .write_all(&line)
                .await
                .map_err(|e| format!("socket write: {e}"))?;
        }
        Ok::<(), String>(())
    };
    let downstream = async {
        let mut lines = BufReader::new(from_socket).lines();
        while let Some(line) = lines
            .next_line()
            .await
            .map_err(|e| format!("socket read: {e}"))?
        {
            if line.trim().is_empty() {
                continue;
            }
            framing::write_frame(&mut to_browser, line.as_bytes())
                .await
                .map_err(|e| format!("stdout: {e}"))?;
        }
        Ok::<(), String>(())
    };
    // Whichever side ends first ends the relay: the browser closing stdin
    // means the extension disconnected; the socket closing means the plugin
    // went away and the extension should reconnect later.
    tokio::select! {
        r = upstream => r,
        r = downstream => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn frames_become_lines_and_back() {
        let (mut browser_w, host_stdin) = tokio::io::duplex(4096);
        let (host_stdout, mut browser_r) = tokio::io::duplex(4096);
        let (sock_plugin_side, sock_host_side) = tokio::io::duplex(4096);
        let (sr, sw) = tokio::io::split(sock_host_side);
        let (mut plugin_r, mut plugin_w) = tokio::io::split(sock_plugin_side);
        let task = tokio::spawn(run(host_stdin, host_stdout, sr, sw));

        framing::write_frame(&mut browser_w, b"{ \"type\" :\n \"hello\" }")
            .await
            .unwrap();
        let mut buf = vec![0u8; 64];
        let n = plugin_r.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"{\"type\":\"hello\"}\n");

        plugin_w
            .write_all(b"{\"id\":1,\"op\":\"tabs\"}\n\n")
            .await
            .unwrap();
        let frame = framing::read_frame(&mut browser_r).await.unwrap().unwrap();
        assert_eq!(frame, b"{\"id\":1,\"op\":\"tabs\"}");

        drop(browser_w);
        assert!(
            task.await.unwrap().is_ok(),
            "browser EOF ends the relay cleanly"
        );
    }

    #[tokio::test]
    async fn non_json_from_the_browser_stops_the_relay() {
        let (mut browser_w, host_stdin) = tokio::io::duplex(4096);
        let (host_stdout, _browser_r) = tokio::io::duplex(4096);
        let (_plugin, sock) = tokio::io::duplex(4096);
        let (sr, sw) = tokio::io::split(sock);
        let task = tokio::spawn(run(host_stdin, host_stdout, sr, sw));
        framing::write_frame(&mut browser_w, b"not json")
            .await
            .unwrap();
        assert!(task.await.unwrap().unwrap_err().contains("non-JSON"));
    }
}
