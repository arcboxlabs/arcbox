use std::sync::{Arc, Mutex};

use arcbox_computer_runtime::agent::{FileReadStream, FileWriteStream};
use async_trait::async_trait;

use super::*;

struct MockRead {
    chunks: Vec<Vec<u8>>,
    idx: usize,
}

#[async_trait]
impl FileReadStream for MockRead {
    async fn next_chunk(&mut self) -> arcbox_computer_runtime::Result<Option<Vec<u8>>> {
        if self.idx >= self.chunks.len() {
            return Ok(None);
        }
        let chunk = self.chunks[self.idx].clone();
        self.idx += 1;
        Ok(Some(chunk))
    }
}

#[derive(Default)]
struct RecordedWrite {
    chunk_sizes: Vec<usize>,
    committed: Option<Vec<u8>>,
}

struct MockWrite {
    buf: Vec<u8>,
    record: Arc<Mutex<RecordedWrite>>,
}

#[async_trait]
impl FileWriteStream for MockWrite {
    async fn write_chunk(&mut self, data: &[u8]) -> arcbox_computer_runtime::Result<()> {
        self.record.lock().unwrap().chunk_sizes.push(data.len());
        self.buf.extend_from_slice(data);
        Ok(())
    }

    async fn finish(self: Box<Self>) -> arcbox_computer_runtime::Result<()> {
        self.record.lock().unwrap().committed = Some(self.buf);
        Ok(())
    }
}

#[tokio::test]
async fn read_and_write_streams_enforce_64_kib_chunks_and_abort_on_eof() {
    let payload: Vec<u8> = (0..(FILE_STREAM_CHUNK_SIZE * 2 + 500))
        .map(|i| (i % 253) as u8)
        .collect();

    let record = Arc::new(Mutex::new(RecordedWrite::default()));
    let writer = FileWriter::new(Box::new(MockWrite {
        buf: Vec::new(),
        record: Arc::clone(&record),
    }));
    let (mut client, mut server) = tokio::io::duplex(512 * 1024);
    let write_payload = payload.clone();
    let client_task = tokio::spawn(async move {
        let chunk = sandbox_v1::FileChunk {
            data: write_payload,
            done: true,
            ..Default::default()
        };
        write_message(
            &mut client,
            MessageType::SandboxFileChunk,
            "t1",
            &chunk.encode_to_vec(),
        )
        .await
        .unwrap();
        let (ty, _, _) = read_message(&mut client).await.unwrap();
        assert_eq!(ty, MessageType::SandboxFileWriteResponse);
    });
    stream_write_chunks(&mut server, "t1", Ok(writer))
        .await
        .unwrap();
    client_task.await.unwrap();
    {
        let recorded = record.lock().unwrap();
        assert!(
            recorded
                .chunk_sizes
                .iter()
                .all(|&n| n <= FILE_STREAM_CHUNK_SIZE)
        );
        assert_eq!(recorded.chunk_sizes.len(), 3);
        assert_eq!(recorded.committed.as_deref(), Some(payload.as_slice()));
    }

    // Aborted write (client drops before `done == true`) must NOT call finish().
    let abort_record = Arc::new(Mutex::new(RecordedWrite::default()));
    let abort_writer = FileWriter::new(Box::new(MockWrite {
        buf: Vec::new(),
        record: Arc::clone(&abort_record),
    }));
    let (mut abort_client, mut abort_server) = tokio::io::duplex(128 * 1024);
    write_message(
        &mut abort_client,
        MessageType::SandboxFileChunk,
        "t2",
        &sandbox_v1::FileChunk {
            data: b"partial".to_vec(),
            done: false,
            ..Default::default()
        }
        .encode_to_vec(),
    )
    .await
    .unwrap();
    drop(abort_client);
    stream_write_chunks(&mut abort_server, "t2", Ok(abort_writer))
        .await
        .unwrap();
    assert!(abort_record.lock().unwrap().committed.is_none());

    // Stream read: verify every SandboxFileData frame is <= 64 KiB followed by done.
    let mut reader = FileReader::new(Box::new(MockRead {
        chunks: vec![payload.clone()],
        idx: 0,
    }));
    let (mut read_client, mut read_server) = tokio::io::duplex(512 * 1024);
    let server_task =
        tokio::spawn(async move { stream_read_chunks(&mut read_server, "t3", &mut reader).await });
    let mut received = Vec::new();
    loop {
        let (ty, _, frame) = read_message(&mut read_client).await.unwrap();
        assert_eq!(ty, MessageType::SandboxFileData);
        let chunk = sandbox_v1::FileChunk::decode_from_slice(&frame).unwrap();
        assert!(chunk.data.len() <= FILE_STREAM_CHUNK_SIZE);
        received.extend_from_slice(&chunk.data);
        if chunk.done {
            break;
        }
    }
    server_task.await.unwrap().unwrap();
    assert_eq!(received, payload);
}

#[tokio::test]
async fn early_open_error_drains_pipelined_chunks_and_reports_paused_423() {
    let (mut client, mut server) = tokio::io::duplex(64 * 1024);
    let client_task = tokio::spawn(async move {
        write_message(
            &mut client,
            MessageType::SandboxFileChunk,
            "t4",
            &sandbox_v1::FileChunk {
                data: b"hello".to_vec(),
                done: true,
                ..Default::default()
            }
            .encode_to_vec(),
        )
        .await
        .unwrap();
        let (ty, _, err_bytes) = read_message(&mut client).await.unwrap();
        assert_eq!(ty, MessageType::Error);
        let code = i32::from_be_bytes(err_bytes[..4].try_into().unwrap());
        assert_eq!(code, 423);
    });
    stream_write_chunks(
        &mut server,
        "t4",
        Err(ComputerError::Paused("sbx-1".into())),
    )
    .await
    .unwrap();
    client_task.await.unwrap();
}
