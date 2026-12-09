use super::spdy::Stream;
use super::*;
use crate::cri::lifecycle::{exec::Execution, pty::Pty};
use std::os::unix::process::ExitStatusExt;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::mpsc;

pub(super) async fn negotiate(
    stdin: bool,
    stdout: bool,
    stderr: bool,
    tty: bool,
    incoming: &mut mpsc::Receiver<Stream>,
) -> Result<BTreeMap<String, Stream>> {
    let mut expected = vec!["error"];
    if stdin {
        expected.push("stdin");
    }
    if stdout {
        expected.push("stdout");
    }
    if stderr {
        expected.push("stderr");
    }
    if tty {
        expected.push("resize");
    }
    let mut streams = BTreeMap::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while streams.len() < expected.len() {
            let stream = incoming
                .recv()
                .await
                .context("stream negotiation interrupted")?;
            let kind = stream
                .headers
                .get("streamtype")
                .context("missing stream type")?
                .to_str()?
                .to_owned();
            if !expected.contains(&kind.as_str()) || streams.insert(kind, stream).is_some() {
                bail!("unexpected or duplicate exec stream");
            }
        }
        Ok::<(), anyhow::Error>(())
    })
    .await
    .context("exec stream negotiation timed out")??;
    Ok(streams)
}

pub(super) async fn run(
    lifecycle: &Lifecycle,
    request: ExecRequest,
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
        .context("missing exec error stream")?;
    let execution = lifecycle
        .spawn_exec(
            &request.container_id,
            &request.cmd,
            request.tty,
            request.stdin,
        )
        .await;
    let execution = match execution {
        Ok(execution) => execution,
        Err(failure) => return send_status(&error, Err(failure.into())).await,
    };
    let Execution {
        mut child,
        mut group,
        setup,
        terminal,
    } = execution;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let output = streams.remove("stdout");
    let errors = streams.remove("stderr");
    let input = streams.remove("stdin");
    let size = streams.remove("resize");
    let input_terminal = terminal.clone();
    let resize_terminal = terminal.clone();
    let operation = async {
        let wait = async {
            let result = child.wait().await?;
            super::super::cgroups::kill(&group.path)?;
            Ok::<_, anyhow::Error>(result)
        };
        let output = async {
            if let Some(terminal) = terminal {
                terminal_output(terminal, output).await
            } else {
                pipe_output(stdout, output).await
            }
        };
        let (status, _, _, diagnostic) =
            tokio::try_join!(wait, output, pipe_output(stderr, errors), async {
                Ok::<_, anyhow::Error>(exec::setup_result(setup).await?)
            })?;
        if !diagnostic.is_empty() {
            bail!(
                "container exec setup failed: {}",
                String::from_utf8_lossy(&diagnostic)
            );
        }
        status
            .code()
            .or_else(|| status.signal().map(|signal| 128 + signal))
            .context("exec did not report an exit status")
    };
    let result = {
        let input = input_data(input, stdin, input_terminal);
        let resize = resize(size, resize_terminal);
        tokio::pin!(operation, input, resize);
        let mut input_done = false;
        let mut resize_done = false;
        loop {
            tokio::select! {
                result = &mut operation => break result,
                result = &mut input, if !input_done => {
                    if let Err(error) = result { break Err(error); }
                    input_done = true;
                }
                result = &mut resize, if !resize_done => {
                    if let Err(error) = result { break Err(error); }
                    resize_done = true;
                }
                stream = incoming.recv() => {
                    if stream.is_some() { break Err(anyhow::anyhow!("unexpected extra exec stream")); }
                    break Err(anyhow::anyhow!("exec stream transport closed"));
                }
            }
        }
    };
    let stopped = child.kill().await;
    let cleaned = group.finish();
    let result = match (stopped, cleaned) {
        (Ok(()), Ok(())) => result,
        (Err(error), cleanup) => Err(anyhow::anyhow!(
            "stopping exec: {error}; cleanup: {cleanup:?}"
        )),
        (_, Err(error)) => Err(error.context("cleaning up streamed exec")),
    };
    send_status(&error, result).await
}

async fn pipe_output<R: AsyncRead + Unpin>(
    source: Option<R>,
    output: Option<Stream>,
) -> Result<()> {
    if let Some(mut source) = source {
        let mut buffer = [0; 8192];
        loop {
            let count = source.read(&mut buffer).await?;
            if count == 0 {
                break;
            }
            if let Some(output) = &output {
                output.write(&buffer[..count]).await?;
            }
        }
    }
    if let Some(output) = output {
        output.finish().await?;
    }
    Ok(())
}

async fn terminal_output(source: Pty, output: Option<Stream>) -> Result<()> {
    let mut buffer = [0; 8192];
    loop {
        let count = source.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        if let Some(output) = &output {
            output.write(&buffer[..count]).await?;
        }
    }
    if let Some(output) = output {
        output.finish().await?;
    }
    Ok(())
}

async fn input_data(
    input: Option<Stream>,
    mut stdin: Option<tokio::process::ChildStdin>,
    terminal: Option<Pty>,
) -> Result<()> {
    if let Some(mut input) = input {
        while let Some(data) = input.read().await? {
            if let Some(terminal) = &terminal {
                terminal.write_all(&data).await?;
            } else {
                stdin
                    .as_mut()
                    .context("exec stdin is unavailable")?
                    .write_all(&data)
                    .await?;
            }
        }
        if let Some(stdin) = &mut stdin {
            stdin.shutdown().await?;
        }
        if let Some(terminal) = &terminal {
            terminal.write_all(&[4]).await?;
        }
    }
    Ok(())
}

#[derive(serde::Deserialize)]
pub(super) struct Size {
    #[serde(rename = "Width")]
    pub width: u16,
    #[serde(rename = "Height")]
    pub height: u16,
}

async fn resize(input: Option<Stream>, terminal: Option<Pty>) -> Result<()> {
    sizes(input, |size| {
        let result = terminal
            .as_ref()
            .context("resize requested without a terminal")
            .and_then(|terminal| terminal.resize(size.width, size.height).map_err(Into::into));
        async { result }
    })
    .await
}

pub(super) async fn sizes<F, Fut>(input: Option<Stream>, mut apply: F) -> Result<()>
where
    F: FnMut(Size) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    if let Some(mut input) = input {
        let mut buffer = Vec::new();
        while let Some(data) = input.read().await? {
            buffer.extend_from_slice(&data);
            let mut messages = serde_json::Deserializer::from_slice(&buffer).into_iter::<Size>();
            for message in messages.by_ref() {
                match message {
                    Ok(size) => apply(size).await?,
                    Err(error) if error.is_eof() => break,
                    Err(error) => return Err(error).context("invalid terminal size"),
                }
            }
            let consumed = messages.byte_offset();
            buffer.drain(..consumed);
            if buffer.len() > 4096 {
                bail!("terminal size message is too large");
            }
        }
        if buffer.iter().any(|byte| !byte.is_ascii_whitespace()) {
            bail!("incomplete terminal size message");
        }
    }
    Ok(())
}

pub(super) async fn send_status(error: &Stream, result: Result<i32>) -> Result<()> {
    let status = match result {
        Ok(0) => serde_json::json!({"status":"Success"}),
        Ok(code) => serde_json::json!({
            "status":"Failure", "reason":"NonZeroExitCode",
            "message":format!("command terminated with exit code {code}"),
            "details":{"causes":[{"reason":"ExitCode","message":code.to_string()}]}
        }),
        Err(failure) => serde_json::json!({
            "status":"Failure", "reason":"InternalError", "code":500,
            "message":format!("{failure:#}")
        }),
    };
    error.write(&serde_json::to_vec(&status)?).await?;
    error.finish().await
}
