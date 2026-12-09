use super::execution::{negotiate, send_status, sizes};
use super::spdy::Stream;
use super::*;
use crate::runtime::linux::cri_io::{self, EOF, RESIZE, STDERR, STDIN, STDOUT};
use tokio::io::AsyncWriteExt;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::mpsc;

async fn frame(writer: &Mutex<OwnedWriteHalf>, kind: u8, data: &[u8]) -> Result<()> {
    cri_io::write_frame(&mut *writer.lock().await, kind, data).await
}

pub(super) async fn run(
    lifecycle: &Lifecycle,
    request: AttachRequest,
    mut incoming: mpsc::Receiver<Stream>,
) -> Result<()> {
    let mut streams = negotiate(
        request.stdin,
        request.stdout,
        request.stderr,
        request.tty,
        &mut incoming,
    )
    .await?;
    let error = streams
        .remove("error")
        .context("missing attach status stream")?;
    let result = async {
        lifecycle.streaming_container(&request.container_id).await?;
        let bundle = lifecycle.bundle(&request.container_id)?;
        let (_directory, path) = cri_io::socket_path(&bundle)?;
        let mut socket = tokio::net::UnixStream::connect(path)
            .await
            .context("connecting to persistent container I/O")?;
        if socket.peer_cred()?.uid() != unsafe { libc::geteuid() } {
            bail!("container I/O broker has an unexpected owner");
        }
        socket
            .write_u8(u8::from(request.stdin) | (u8::from(request.tty) << 1))
            .await?;
        let (kind, data) = cri_io::read_frame(&mut socket).await?;
        if kind != STDIN || !data.is_empty() {
            bail!("invalid container I/O handshake");
        }
        let (mut reader, writer) = socket.into_split();
        let writer = Arc::new(Mutex::new(writer));
        let output = streams.remove("stdout");
        let errors = streams.remove("stderr");
        let input = streams.remove("stdin");
        let resize = streams.remove("resize");
        let outgoing = async {
            loop {
                let (kind, data) = cri_io::read_frame(&mut reader).await?;
                let stream = match kind {
                    STDOUT => output.as_ref(),
                    STDERR => errors.as_ref(),
                    EOF if data.is_empty() => {
                        if let Some(output) = &output {
                            output.finish().await?;
                        }
                        if let Some(errors) = &errors {
                            errors.finish().await?;
                        }
                        return Ok(0);
                    }
                    255 => bail!(
                        "reading container output: {}",
                        String::from_utf8_lossy(&data)
                    ),
                    _ => bail!("invalid container output frame"),
                };
                if let Some(stream) = stream {
                    stream.write(&data).await?;
                }
            }
        };
        let input_data = async {
            if let Some(mut input) = input {
                while let Some(data) = input.read().await? {
                    frame(&writer, STDIN, &data).await?;
                }
                frame(&writer, EOF, &[]).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let resize_writer = Arc::clone(&writer);
        let resize = sizes(resize, move |size| {
            let writer = Arc::clone(&resize_writer);
            async move {
                let mut data = Vec::from(size.width.to_be_bytes());
                data.extend_from_slice(&size.height.to_be_bytes());
                frame(&writer, RESIZE, &data).await
            }
        });
        tokio::pin!(outgoing, input_data, resize);
        let mut input_done = false;
        let mut resize_done = false;
        loop {
            tokio::select! {
                result = &mut outgoing => break result,
                result = &mut input_data, if !input_done => { result?; input_done = true; }
                result = &mut resize, if !resize_done => { result?; resize_done = true; }
                stream = incoming.recv() => {
                    if stream.is_some() { bail!("unexpected extra attach stream"); }
                    bail!("attach transport closed");
                }
            }
        }
    }
    .await;
    send_status(&error, result).await
}
