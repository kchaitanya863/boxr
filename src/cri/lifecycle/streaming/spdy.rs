use anyhow::{Context, Result, bail};
use axum::body::Bytes;
use axum::http::HeaderMap;
use spdystream_rs::frame::*;
use spdystream_rs::framer::Framer;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};

const MAX_STREAMS: usize = 16;
const CHUNK: usize = 16384;

struct Streams {
    last: u32,
    input: BTreeMap<u32, Option<mpsc::Sender<Bytes>>>,
}

pub(super) struct Outgoing {
    frame: Frame,
    written: oneshot::Sender<std::result::Result<(), String>>,
}

struct Shared {
    streams: Mutex<Streams>,
    output: mpsc::Sender<Outgoing>,
}

#[derive(Clone)]
pub(super) struct Session(Arc<Shared>);

pub(super) struct Stream {
    pub headers: HeaderMap,
    id: u32,
    session: Session,
    input: mpsc::Receiver<Bytes>,
}

impl Session {
    pub fn new() -> (Self, mpsc::Receiver<Outgoing>) {
        let (output, receiver) = mpsc::channel(16);
        (
            Self(Arc::new(Shared {
                streams: Mutex::new(Streams {
                    last: 0,
                    input: BTreeMap::new(),
                }),
                output,
            })),
            receiver,
        )
    }

    fn streams(&self) -> Result<std::sync::MutexGuard<'_, Streams>> {
        self.0
            .streams
            .lock()
            .map_err(|_| anyhow::anyhow!("SPDY stream state is poisoned"))
    }

    async fn emit(&self, frame: Frame) -> Result<()> {
        let (written, completion) = oneshot::channel();
        self.0
            .output
            .send(Outgoing { frame, written })
            .await
            .context("SPDY transport closed")?;
        completion
            .await
            .context("SPDY writer stopped")?
            .map_err(anyhow::Error::msg)
    }

    pub async fn drive(
        &self,
        io: impl AsyncRead + AsyncWrite + Send + Unpin,
        mut outgoing: mpsc::Receiver<Outgoing>,
        incoming: mpsc::Sender<Stream>,
    ) -> Result<()> {
        let (read, write) = tokio::io::split(io);
        let reader = async {
            let mut reader = Framer::new(tokio::io::sink(), read);
            loop {
                self.receive(reader.read_frame().await?, &incoming).await?;
            }
            #[allow(unreachable_code)]
            Ok::<(), anyhow::Error>(())
        };
        let writer = async {
            let mut writer = Framer::new(write, tokio::io::empty());
            writer
                .write_frame(&Frame::Settings(SettingsFrame {
                    flags: 0,
                    settings: vec![Setting {
                        id: 4,
                        flags: 0,
                        value: MAX_STREAMS as u32,
                    }],
                }))
                .await?;
            while let Some(outgoing) = outgoing.recv().await {
                match writer.write_frame(&outgoing.frame).await {
                    Ok(()) => {
                        let _ = outgoing.written.send(Ok(()));
                    }
                    Err(error) => {
                        let _ = outgoing.written.send(Err(error.to_string()));
                        return Err(error.into());
                    }
                }
            }
            Ok::<(), anyhow::Error>(())
        };
        tokio::select! { result = reader => result, result = writer => result }
    }

    async fn receive(&self, frame: Frame, incoming: &mpsc::Sender<Stream>) -> Result<()> {
        match frame {
            Frame::SynStream(frame) => {
                let (input, receiver) = mpsc::channel(8);
                {
                    let mut state = self.streams()?;
                    if frame.stream_id == 0
                        || frame.stream_id % 2 == 0
                        || frame.stream_id <= state.last
                        || frame.associated_stream_id != 0
                        || state.input.len() >= MAX_STREAMS
                    {
                        bail!("invalid or excessive SPDY streams");
                    }
                    state.last = frame.stream_id;
                    state.input.insert(
                        frame.stream_id,
                        (frame.flags & FLAG_FIN == 0).then_some(input),
                    );
                }
                self.emit(Frame::SynReply(SynReplyFrame {
                    stream_id: frame.stream_id,
                    flags: 0,
                    headers: HeaderMap::new(),
                }))
                .await?;
                incoming
                    .send(Stream {
                        id: frame.stream_id,
                        headers: frame.headers,
                        session: self.clone(),
                        input: receiver,
                    })
                    .await
                    .context("stream receiver closed")?;
            }
            Frame::Data(frame) => {
                let input = {
                    let mut state = self.streams()?;
                    let entry = state
                        .input
                        .get_mut(&frame.stream_id)
                        .context("unknown SPDY data stream")?;
                    let input = entry.as_ref().context("SPDY data after FIN")?.clone();
                    if frame.flags & DATA_FLAG_FIN != 0 {
                        entry.take();
                    }
                    input
                };
                for chunk in frame.data.chunks(CHUNK) {
                    input
                        .send(Bytes::copy_from_slice(chunk))
                        .await
                        .context("SPDY stream reader closed")?;
                }
            }
            Frame::RstStream(_) => bail!("SPDY stream reset by peer"),
            Frame::Ping(frame) if frame.id % 2 == 1 => self.emit(Frame::Ping(frame)).await?,
            Frame::Ping(_) => {}
            Frame::GoAway(_) => bail!("SPDY connection closed by peer"),
            // Kubernetes' moby/spdystream transport does not implement wire-level flow control.
            // Bounded per-stream queues and acknowledged socket writes provide backpressure.
            Frame::Settings(_) | Frame::WindowUpdate(_) => {}
            _ => bail!("unexpected SPDY control frame"),
        }
        Ok(())
    }
}

impl Stream {
    pub async fn read(&mut self) -> Result<Option<Bytes>> {
        Ok(self.input.recv().await)
    }

    pub async fn write(&self, data: &[u8]) -> Result<()> {
        for chunk in data.chunks(CHUNK) {
            self.session
                .emit(Frame::Data(DataFrame {
                    stream_id: self.id,
                    flags: 0,
                    data: Bytes::copy_from_slice(chunk),
                }))
                .await?;
        }
        Ok(())
    }

    pub async fn finish(&self) -> Result<()> {
        self.session
            .emit(Frame::Data(DataFrame {
                stream_id: self.id,
                flags: DATA_FLAG_FIN,
                data: Bytes::new(),
            }))
            .await
    }
}
