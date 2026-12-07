//! `mcp-bridge`: the stdio↔TCP tunnel registered in `session/new`'s
//! `mcpServers` list.
//!
//! The agent launches this (Snail re-invoked with `mcp-bridge --port <p>
//! --token <t>`) and speaks MCP over its stdio; the bridge shuttles the
//! bytes verbatim to the in-process Snail MCP server on loopback TCP after
//! presenting the hello token. stdout carries only tunneled MCP traffic;
//! diagnostics belong on stderr (the caller's job — this module never
//! writes to either stream except the tunneled bytes and the hello line).

use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

/// Connection attempts before giving up on the snail MCP endpoint.
const CONNECT_ATTEMPTS: u32 = 5;

/// Delay between connection attempts.
const CONNECT_DELAY: Duration = Duration::from_millis(200);

/// Per-attempt connect timeout (a refused loopback connect can take ~2 s on
/// some Windows setups; the endpoint is bound before `session/new`, so this
/// only guards against a wedged connect).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);

/// Runs the bridge: connects to `127.0.0.1:<port>`, presents `token`, then
/// tunnels bytes between the stdio pair and the socket until the tunnel ends.
///
/// The agent → server direction finishes when stdin closes (the agent is
/// exiting); the socket's write half is then shut down so the server sees EOF
/// and the server → agent direction drains to completion. If the server closes
/// first, the stdin direction is aborted.
pub async fn run_bridge<R, W>(port: u16, token: &str, stdin: R, stdout: W) -> std::io::Result<()>
where
    R: AsyncRead + Send + Unpin + 'static,
    W: AsyncWrite + Send + Unpin + 'static,
{
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = None;
    for _ in 0..CONNECT_ATTEMPTS {
        match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
            Ok(Ok(connected)) => {
                stream = Some(connected);
                break;
            }
            _ => tokio::time::sleep(CONNECT_DELAY).await,
        }
    }
    let mut stream = stream.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            format!("could not connect to the snail MCP server on port {port}"),
        )
    })?;

    let mut hello = serde_json::to_string(&serde_json::json!({"token": token}))
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    hello.push('\n');
    stream.write_all(hello.as_bytes()).await?;
    stream.flush().await?;

    let (read_half, write_half) = stream.into_split();

    let mut up = tokio::spawn(async move {
        let mut stdin = stdin;
        let mut write_half = write_half;
        let result = tokio::io::copy(&mut stdin, &mut write_half).await;
        let _ = write_half.shutdown().await;
        result.map(|_| ())
    });
    let mut down = tokio::spawn(async move {
        let mut read_half = read_half;
        let mut stdout = stdout;
        let result = tokio::io::copy(&mut read_half, &mut stdout).await;
        result?;
        stdout.flush().await
    });

    let (up_result, down_result) = tokio::select! {
        up_result = &mut up => {
            let down_result = down.await;
            (up_result, down_result)
        }
        down_result = &mut down => {
            // The server side closed: stop reading stdin and finish.
            up.abort();
            (up.await, down_result)
        }
    };

    // The stdin→socket direction may end in an I/O error (the server went
    // away) or be aborted (the server closed first); both are normal tunnel
    // endings. Only a panicked task is exceptional.
    if let Err(join_err) = up_result {
        if !join_err.is_cancelled() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                join_err.to_string(),
            ));
        }
    }
    match down_result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(err),
        Err(join_err) => Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            join_err.to_string(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::time::timeout;

    use super::*;

    /// A fake MCP server: reads the hello line, verifies the token, echoes
    /// every subsequent line back prefixed with `echo:`.
    async fn fake_server(listener: TcpListener, token: &str) {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read);
        let mut hello = String::new();
        reader.read_line(&mut hello).await.unwrap();
        let hello: serde_json::Value = serde_json::from_str(hello.trim()).unwrap();
        assert_eq!(hello["token"], token);
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let trimmed = line.trim().to_string();
            line.clear();
            if trimmed.is_empty() {
                continue;
            }
            let reply = format!("echo:{trimmed}\n");
            write.write_all(reply.as_bytes()).await.unwrap();
            write.flush().await.unwrap();
        }
    }

    #[tokio::test]
    async fn bridge_tunnels_hello_and_lines() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(fake_server(listener, "tok"));

        let (mut agent, bridge_stdin) = tokio::io::duplex(64 * 1024);
        let (bridge_stdout, agent_out) = tokio::io::duplex(64 * 1024);
        let mut agent_out = BufReader::new(agent_out);
        let bridge = tokio::spawn(run_bridge(port, "tok", bridge_stdin, bridge_stdout));

        // Round-trip a line through the tunnel. (The hello token line goes to
        // the server, which `fake_server` verifies — a mismatch panics that
        // task and fails the join at the end of this test.)
        agent
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"ping\"}\n")
            .await
            .unwrap();
        let mut line = String::new();
        timeout(Duration::from_secs(5), agent_out.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            line.trim(),
            "echo:{\"jsonrpc\":\"2.0\",\"method\":\"ping\"}"
        );

        // Closing the agent side tears the tunnel down cleanly.
        drop(agent);
        timeout(Duration::from_secs(5), bridge)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn bridge_fails_when_nothing_listens() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let (stdin, stdout) = tokio::io::duplex(1024);
        // Worst case: 5 attempts × (1 s connect timeout + 200 ms delay).
        let result = timeout(
            Duration::from_secs(15),
            run_bridge(port, "tok", stdin, stdout),
        )
        .await
        .expect("bridge should not hang");
        assert!(result.is_err());
    }
}
