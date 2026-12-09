use anyhow::{Context, Result, bail};
use axum::body::Bytes;
use axum::http::HeaderMap;
use spdystream_rs::frame::*;
use spdystream_rs::framer::Framer;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Notify, mpsc, oneshot, watch};

const MAX_STREAMS: usize = 16;
const CHUNK: usize = 16384;
const MAX_INPUT_BYTES: usize = 4 * 1024 * 1024;

struct Streams {
    last: u32,
    input: BTreeMap<u32, Entry>,
}

struct Entry {
    input: Option<Arc<Input>>,
    reset: watch::Sender<Option<Reset>>,
}

#[derive(Clone)]
enum Reset {
    Peer,
    Overflow,
}

impl Reset {
    fn message(&self) -> &'static str {
        match self {
            Self::Peer => "SPDY stream reset by peer",
            Self::Overflow => "SPDY stream input limit exceeded",
        }
    }
}

struct Input {
    state: Mutex<InputState>,
    ready: Notify,
    reader: tokio::sync::Mutex<()>,
}

struct InputState {
    bytes: VecDeque<u8>,
    finished: bool,
}

pub(super) struct Outgoing {
    frame: Frame,
    written: oneshot::Sender<std::result::Result<(), String>>,
}

struct Shared {
    streams: Mutex<Streams>,
    output: mpsc::Sender<Outgoing>,
    independent_resets: bool,
}

#[derive(Clone)]
pub(super) struct Session(Arc<Shared>);

pub(super) struct Stream {
    pub headers: HeaderMap,
    id: u32,
    session: Session,
    input: Arc<Input>,
    reset: watch::Receiver<Option<Reset>>,
    finished: AtomicBool,
}

impl Session {
    pub fn new(independent_resets: bool) -> (Self, mpsc::Receiver<Outgoing>) {
        let (output, receiver) = mpsc::channel(16);
        (
            Self(Arc::new(Shared {
                streams: Mutex::new(Streams {
                    last: 0,
                    input: BTreeMap::new(),
                }),
                output,
                independent_resets,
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
                let input = Arc::new(Input {
                    state: Mutex::new(InputState {
                        bytes: VecDeque::new(),
                        finished: frame.flags & FLAG_FIN != 0,
                    }),
                    ready: Notify::new(),
                    reader: tokio::sync::Mutex::new(()),
                });
                let (reset, cancellation) = watch::channel(None);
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
                        Entry {
                            input: (frame.flags & FLAG_FIN == 0).then(|| Arc::clone(&input)),
                            reset,
                        },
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
                        input,
                        reset: cancellation,
                        finished: AtomicBool::new(false),
                    })
                    .await
                    .context("stream receiver closed")?;
            }
            Frame::Data(frame) => {
                let input = {
                    let mut state = self.streams()?;
                    let Some(entry) = state.input.get_mut(&frame.stream_id) else {
                        if self.0.independent_resets && frame.stream_id <= state.last {
                            return Ok(());
                        }
                        bail!("unknown SPDY data stream");
                    };
                    let input = entry.input.as_ref().context("SPDY data after FIN")?.clone();
                    if frame.flags & DATA_FLAG_FIN != 0 {
                        entry.input.take();
                    }
                    input
                };
                let overflow = {
                    let mut state = input
                        .state
                        .lock()
                        .map_err(|_| anyhow::anyhow!("SPDY input state is poisoned"))?;
                    if frame.data.len() > MAX_INPUT_BYTES - state.bytes.len() {
                        true
                    } else {
                        state.bytes.extend(frame.data.iter().copied());
                        state.finished = frame.flags & DATA_FLAG_FIN != 0;
                        false
                    }
                };
                if overflow {
                    if !self.0.independent_resets {
                        bail!("{}", Reset::Overflow.message());
                    }
                    if let Some(entry) = self.streams()?.input.remove(&frame.stream_id) {
                        let _ = entry.reset.send(Some(Reset::Overflow));
                    }
                    let (written, _) = oneshot::channel();
                    self.0
                        .output
                        .try_send(Outgoing {
                            frame: Frame::RstStream(RstStreamFrame {
                                stream_id: frame.stream_id,
                                status: RstStatus::FlowControlError,
                            }),
                            written,
                        })
                        .context("cannot send SPDY stream reset")?;
                } else {
                    input.ready.notify_one();
                }
            }
            Frame::RstStream(frame) => {
                if !self.0.independent_resets {
                    bail!("SPDY stream reset by peer");
                }
                if let Some(entry) = self.streams()?.input.remove(&frame.stream_id) {
                    let _ = entry.reset.send(Some(Reset::Peer));
                }
            }
            Frame::Ping(frame) if frame.id % 2 == 1 => self.emit(Frame::Ping(frame)).await?,
            Frame::Ping(_) => {}
            Frame::GoAway(_) => bail!("SPDY connection closed by peer"),
            // Kubernetes' moby/spdystream transport does not implement wire-level flow control.
            // Input overflow resets the stream rather than blocking control frames.
            Frame::Settings(_) | Frame::WindowUpdate(_) => {}
            _ => bail!("unexpected SPDY control frame"),
        }
        Ok(())
    }
}

impl Stream {
    pub async fn read(&self) -> Result<Option<Bytes>> {
        let _reader = self.input.reader.lock().await;
        loop {
            let ready = self.input.ready.notified();
            {
                if let Some(error) = self.reset.borrow().as_ref() {
                    bail!("{}", error.message());
                }
                let mut state = self
                    .input
                    .state
                    .lock()
                    .map_err(|_| anyhow::anyhow!("SPDY input state is poisoned"))?;
                if !state.bytes.is_empty() {
                    let count = state.bytes.len().min(CHUNK);
                    return Ok(Some(Bytes::from(
                        state.bytes.drain(..count).collect::<Vec<_>>(),
                    )));
                }
                if state.finished {
                    return Ok(None);
                }
            }
            tokio::select! {
                _ = ready => {}
                error = self.cancelled() => return Err(error),
            }
        }
    }

    pub async fn cancelled(&self) -> anyhow::Error {
        let mut reset = self.reset.clone();
        loop {
            if let Some(error) = reset.borrow().clone() {
                return anyhow::anyhow!(error.message());
            }
            if reset.changed().await.is_err() {
                return anyhow::anyhow!("SPDY stream closed");
            }
        }
    }

    pub fn reset_by_peer(&self) -> bool {
        matches!(*self.reset.borrow(), Some(Reset::Peer))
    }

    async fn emit(&self, frame: Frame) -> Result<()> {
        tokio::select! {
            result = self.session.emit(frame) => result,
            error = self.cancelled() => Err(error),
        }
    }

    pub async fn write(&self, data: &[u8]) -> Result<()> {
        if self.finished.load(Ordering::SeqCst) {
            bail!("writing a closed SPDY stream");
        }
        for chunk in data.chunks(CHUNK) {
            self.emit(Frame::Data(DataFrame {
                stream_id: self.id,
                flags: 0,
                data: Bytes::copy_from_slice(chunk),
            }))
            .await?;
        }
        Ok(())
    }

    pub async fn finish(&self) -> Result<()> {
        if self.finished.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.emit(Frame::Data(DataFrame {
            stream_id: self.id,
            flags: DATA_FLAG_FIN,
            data: Bytes::new(),
        }))
        .await
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        match self.session.streams() {
            Ok(mut state) => {
                state.input.remove(&self.id);
            }
            Err(error) => eprintln!("Removing SPDY stream: {error:#}"),
        }
    }
}
