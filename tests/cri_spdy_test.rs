#[path = "../src/cri/lifecycle/streaming/spdy.rs"]
mod spdy;

use axum::body::Bytes;
use axum::http::HeaderMap;
use spdystream_rs::frame::*;
use spdystream_rs::framer::Framer;
use std::time::Duration;
use tokio::io::{DuplexStream, ReadHalf, WriteHalf};
use tokio::sync::mpsc;

type Client = Framer<WriteHalf<DuplexStream>, ReadHalf<DuplexStream>>;

async fn setup(
    independent: bool,
) -> (
    Client,
    mpsc::Receiver<spdy::Stream>,
    tokio::task::JoinHandle<anyhow::Result<()>>,
) {
    let (client, server) = tokio::io::duplex(8 * 1024 * 1024);
    let (read, write) = tokio::io::split(client);
    let mut client = Framer::new(write, read);
    let (session, outgoing) = spdy::Session::new(independent);
    let (incoming, streams) = mpsc::channel(16);
    let task = tokio::spawn(async move { session.drive(server, outgoing, incoming).await });
    assert!(matches!(
        client.read_frame().await.unwrap(),
        Frame::Settings(_)
    ));
    (client, streams, task)
}

async fn ended(task: tokio::task::JoinHandle<anyhow::Result<()>>) -> anyhow::Error {
    tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("SPDY transport did not terminate")
        .unwrap()
        .unwrap_err()
}

async fn open(
    client: &mut Client,
    streams: &mut mpsc::Receiver<spdy::Stream>,
    id: u32,
) -> spdy::Stream {
    client
        .write_frame(&Frame::SynStream(SynStreamFrame {
            stream_id: id,
            associated_stream_id: 0,
            priority: 0,
            headers: HeaderMap::new(),
            flags: 0,
        }))
        .await
        .unwrap();
    assert!(
        matches!(client.read_frame().await.unwrap(), Frame::SynReply(frame) if frame.stream_id == id)
    );
    let stream = streams.recv().await.unwrap();
    assert!(stream.headers.is_empty());
    stream
}

async fn send_data(client: &mut Client, id: u32, data: Bytes, flags: u8) {
    client
        .write_frame(&Frame::Data(DataFrame {
            stream_id: id,
            flags,
            data,
        }))
        .await
        .unwrap();
}

#[tokio::test]
async fn reset_and_other_stream_progress_while_input_is_stalled() {
    let (mut client, mut streams, task) = setup(true).await;
    let stalled = open(&mut client, &mut streams, 1).await;
    let healthy = open(&mut client, &mut streams, 3).await;
    send_data(&mut client, 1, Bytes::from(vec![b'x'; 4 * 1024 * 1024]), 0).await;
    client
        .write_frame(&Frame::RstStream(RstStreamFrame {
            stream_id: 1,
            status: RstStatus::Cancel,
        }))
        .await
        .unwrap();
    send_data(&mut client, 3, Bytes::from_static(b"intact"), DATA_FLAG_FIN).await;
    tokio::time::timeout(Duration::from_secs(2), async {
        assert_eq!(healthy.read().await.unwrap().unwrap(), b"intact"[..]);
        assert!(healthy.read().await.unwrap().is_none());
        assert!(
            stalled
                .read()
                .await
                .unwrap_err()
                .to_string()
                .contains("reset")
        );
        assert!(stalled.reset_by_peer());
    })
    .await
    .expect("stalled stream blocked reset or another stream");
    drop(client);
    let _ = ended(task).await;
}

#[tokio::test]
async fn eof_is_observed_with_a_stalled_input_queue() {
    let (mut client, mut streams, task) = setup(true).await;
    let _stalled = open(&mut client, &mut streams, 1).await;
    send_data(&mut client, 1, Bytes::from(vec![b'x'; 4 * 1024 * 1024]), 0).await;
    drop(client);
    let _ = ended(task).await;
}

#[tokio::test]
async fn overflow_resets_only_the_offending_stream() {
    let (mut client, mut streams, task) = setup(true).await;
    let stalled = open(&mut client, &mut streams, 1).await;
    let healthy = open(&mut client, &mut streams, 3).await;
    send_data(&mut client, 1, Bytes::from(vec![42; 257 * 16384]), 0).await;
    send_data(&mut client, 3, Bytes::from_static(b"ok"), DATA_FLAG_FIN).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        assert!(
            matches!(client.read_frame().await.unwrap(), Frame::RstStream(frame)
            if frame.stream_id == 1 && frame.status == RstStatus::FlowControlError)
        );
        assert!(
            stalled
                .read()
                .await
                .unwrap_err()
                .to_string()
                .contains("input limit")
        );
        assert!(!stalled.reset_by_peer());
        assert_eq!(healthy.read().await.unwrap().unwrap(), b"ok"[..]);
        assert!(healthy.read().await.unwrap().is_none());
    })
    .await
    .expect("overflow blocked transport or another stream");
    drop(client);
    let _ = ended(task).await;
}

#[tokio::test]
async fn overflow_closes_non_multiplexed_session_explicitly() {
    let (mut client, mut streams, task) = setup(false).await;
    let _stalled = open(&mut client, &mut streams, 1).await;
    send_data(&mut client, 1, Bytes::from(vec![42; 257 * 16384]), 0).await;
    assert!(ended(task).await.to_string().contains("input limit"));
}

#[tokio::test]
async fn bounded_binary_input_is_preserved_through_fin() {
    let (mut client, mut streams, task) = setup(true).await;
    let stream = open(&mut client, &mut streams, 1).await;
    let payload: Vec<u8> = (0..512 * 1024).map(|i| (i % 251) as u8).collect();
    send_data(
        &mut client,
        1,
        Bytes::copy_from_slice(&payload),
        DATA_FLAG_FIN,
    )
    .await;
    let mut received = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(bytes) = stream.read().await.unwrap() {
            received.extend_from_slice(&bytes);
        }
    })
    .await
    .unwrap();
    assert_eq!(received, payload);
    drop(client);
    let _ = ended(task).await;
}

#[tokio::test]
async fn many_small_frames_do_not_exhaust_the_byte_budget() {
    let (mut client, mut streams, task) = setup(true).await;
    let stream = open(&mut client, &mut streams, 1).await;
    for _ in 0..1024 {
        send_data(&mut client, 1, Bytes::from_static(b"x"), 0).await;
    }

    send_data(&mut client, 1, Bytes::new(), DATA_FLAG_FIN).await;
    let mut received = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(bytes) = stream.read().await.unwrap() {
            received.extend_from_slice(&bytes);
        }
    })
    .await
    .unwrap();
    assert_eq!(received, vec![b'x'; 1024]);
    drop(client);
    let _ = ended(task).await;
}

#[tokio::test]
async fn output_fin_is_idempotent_and_rejects_later_writes() {
    let (mut client, mut streams, task) = setup(true).await;
    let stream = open(&mut client, &mut streams, 1).await;
    let writer = tokio::spawn(async move {
        stream.write(b"output").await.unwrap();
        stream.finish().await.unwrap();
        stream.finish().await.unwrap();
        assert!(stream.write(b"late").await.is_err());
    });
    assert!(
        matches!(client.read_frame().await.unwrap(), Frame::Data(frame)
        if frame.stream_id == 1 && frame.data == b"output"[..] && frame.flags == 0)
    );
    assert!(
        matches!(client.read_frame().await.unwrap(), Frame::Data(frame)
        if frame.stream_id == 1 && frame.data.is_empty() && frame.flags == DATA_FLAG_FIN)
    );
    writer.await.unwrap();
    drop(client);
    let _ = ended(task).await;
}
