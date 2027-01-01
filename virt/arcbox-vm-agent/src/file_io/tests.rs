use std::io::{Cursor, Read};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;

use arcbox_vm_proto::file::{
    ERR_FILE_TOO_LARGE, ERR_INVALID_INPUT, ERR_NOT_FOUND, FILE_ACK, FILE_DATA, FILE_DONE, FILE_ERR,
    FILE_STREAM_CHUNK_SIZE, MAX_FILE_SIZE,
};

use super::{handle_file_read, handle_file_write, write_frame};

fn decode_frames(mut bytes: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut frames = Vec::new();
    while !bytes.is_empty() {
        let ty = bytes[0];
        let len = u32::from_le_bytes(bytes[1..5].try_into().unwrap()) as usize;
        let payload = bytes[5..5 + len].to_vec();
        frames.push((ty, payload));
        bytes = &bytes[5 + len..];
    }
    frames
}

fn read_req(path: &Path) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({ "path": path })).unwrap()
}

fn write_req(path: &Path, mode: u32) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({ "path": path, "mode": mode })).unwrap()
}

fn count_sibling_temps(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with(".arcbox-tmp-"))
        .count()
}

fn assert_err_prefix(wire: &[u8], prefix: &str) {
    let [(ty, ref msg)] = decode_frames(wire)[..] else {
        panic!("expected single FILE_ERR frame");
    };
    assert_eq!(ty, FILE_ERR);
    let text = std::str::from_utf8(msg).unwrap();
    assert!(
        text.starts_with(prefix),
        "expected {prefix:?}, got {text:?}"
    );
}

#[test]
fn streaming_write_and_read_chunk_at_64_kib_and_preserve_mode() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("sub/payload.bin");

    // 200 KiB spans three 64 KiB frames plus an 8 KiB tail frame.
    let expected: Vec<u8> = (0..(200 * 1024)).map(|i| (i % 251) as u8).collect();
    let mut wire_in = Vec::new();
    for chunk in expected.chunks(100 * 1024) {
        write_frame(&mut wire_in, FILE_DATA, chunk).unwrap();
    }
    write_frame(&mut wire_in, FILE_DONE, &[]).unwrap();

    let mut wire_out = Vec::new();
    handle_file_write(
        &mut Cursor::new(wire_in),
        &mut wire_out,
        &write_req(&target, 0),
    );
    assert_eq!(decode_frames(&wire_out), vec![(FILE_ACK, Vec::new())]);
    assert_eq!(std::fs::metadata(&target).unwrap().mode() & 0o7777, 0o644);
    assert_eq!(count_sibling_temps(target.parent().unwrap()), 0);

    // Stream-read back and verify 64 KiB frame boundaries.
    let mut read_out = Vec::new();
    handle_file_read(&mut read_out, &read_req(&target));
    let frames = decode_frames(&read_out);
    assert_eq!(frames.len(), 5);
    assert_eq!(frames[0].0, FILE_DATA);
    assert_eq!(frames[0].1.len(), FILE_STREAM_CHUNK_SIZE);
    assert_eq!(frames[1].1.len(), FILE_STREAM_CHUNK_SIZE);
    assert_eq!(frames[2].1.len(), FILE_STREAM_CHUNK_SIZE);
    assert_eq!(frames[3].1.len(), 8 * 1024);
    assert_eq!(frames[4], (FILE_DONE, Vec::new()));
    let reassembled: Vec<u8> = frames[..4]
        .iter()
        .flat_map(|(_, chunk)| chunk.iter().copied())
        .collect();
    assert_eq!(reassembled, expected);

    // Overwriting an executable (0o755) with mode == 0 preserves 0o755.
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut overwrite_in = Vec::new();
    write_frame(&mut overwrite_in, FILE_DATA, b"#!/bin/sh\necho ok\n").unwrap();
    write_frame(&mut overwrite_in, FILE_DONE, &[]).unwrap();
    let mut overwrite_out = Vec::new();
    handle_file_write(
        &mut Cursor::new(overwrite_in),
        &mut overwrite_out,
        &write_req(&target, 0),
    );
    assert_eq!(decode_frames(&overwrite_out), vec![(FILE_ACK, Vec::new())]);
    assert_eq!(std::fs::metadata(&target).unwrap().mode() & 0o7777, 0o755);
    assert_eq!(std::fs::read(&target).unwrap(), b"#!/bin/sh\necho ok\n");

    // Explicit non-zero mode overrides the existing mode.
    let mut chmod_in = Vec::new();
    write_frame(&mut chmod_in, FILE_DATA, b"secret").unwrap();
    write_frame(&mut chmod_in, FILE_DONE, &[]).unwrap();
    let mut chmod_out = Vec::new();
    handle_file_write(
        &mut Cursor::new(chmod_in),
        &mut chmod_out,
        &write_req(&target, 0o600),
    );
    assert_eq!(decode_frames(&chmod_out), vec![(FILE_ACK, Vec::new())]);
    assert_eq!(std::fs::metadata(&target).unwrap().mode() & 0o7777, 0o600);
}

#[test]
fn read_rejects_missing_non_regular_and_oversized_files_before_reading() {
    let dir = tempfile::tempdir().unwrap();

    let missing = dir.path().join("nope");
    let mut out = Vec::new();
    handle_file_read(&mut out, &read_req(&missing));
    assert_err_prefix(&out, ERR_NOT_FOUND);

    let mut out = Vec::new();
    handle_file_read(&mut out, &read_req(dir.path()));
    assert_err_prefix(&out, ERR_INVALID_INPUT);

    let mut out = Vec::new();
    handle_file_read(&mut out, &read_req(Path::new("/dev/null")));
    assert_err_prefix(&out, ERR_INVALID_INPUT);

    let fifo = dir.path().join("pipe.fifo");
    let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    // SAFETY: `c_fifo` is a valid C string inside a private tempdir.
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
    let mut out = Vec::new();
    handle_file_read(&mut out, &read_req(&fifo));
    assert_err_prefix(&out, ERR_INVALID_INPUT);

    let huge = dir.path().join("huge.bin");
    let f = std::fs::File::create(&huge).unwrap();
    f.set_len(MAX_FILE_SIZE as u64 + 1).unwrap();
    drop(f);
    let mut out = Vec::new();
    handle_file_read(&mut out, &read_req(&huge));
    assert_err_prefix(&out, ERR_FILE_TOO_LARGE);
}

/// Synthetic `Read` stream emitting `total_chunks` of `chunk_size` `FILE_DATA`
/// frames without allocating `256 MiB` in the test process.
struct SyntheticChunkStream {
    remaining_chunks: usize,
    chunk_size: usize,
    current_frame: Cursor<Vec<u8>>,
}

impl SyntheticChunkStream {
    fn new(remaining_chunks: usize, chunk_size: usize) -> Self {
        Self {
            remaining_chunks,
            chunk_size,
            current_frame: Cursor::new(Vec::new()),
        }
    }
}

impl Read for SyntheticChunkStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let n = self.current_frame.read(buf)?;
            if n > 0 {
                return Ok(n);
            }
            if self.remaining_chunks == 0 {
                return Ok(0);
            }
            self.remaining_chunks -= 1;
            let mut frame = Vec::with_capacity(5 + self.chunk_size);
            write_frame(&mut frame, FILE_DATA, &vec![b'x'; self.chunk_size])?;
            self.current_frame = Cursor::new(frame);
        }
    }
}

#[test]
fn failed_or_oversized_write_unlinks_temp_and_preserves_existing_file() {
    let dir = tempfile::tempdir().unwrap();
    let existing = dir.path().join("keep.txt");
    std::fs::write(&existing, b"original").unwrap();
    std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o750)).unwrap();

    let chunks_over_cap = (MAX_FILE_SIZE / FILE_STREAM_CHUNK_SIZE) + 1;
    let mut reader = SyntheticChunkStream::new(chunks_over_cap, FILE_STREAM_CHUNK_SIZE);
    let mut out = Vec::new();
    handle_file_write(&mut reader, &mut out, &write_req(&existing, 0));

    assert_err_prefix(&out, ERR_FILE_TOO_LARGE);
    assert_eq!(std::fs::read(&existing).unwrap(), b"original");
    assert_eq!(std::fs::metadata(&existing).unwrap().mode() & 0o7777, 0o750);
    assert_eq!(count_sibling_temps(dir.path()), 0);

    let sub = dir.path().join("adir");
    std::fs::create_dir(&sub).unwrap();
    let mut dir_in = Vec::new();
    write_frame(&mut dir_in, FILE_DATA, b"nope").unwrap();
    write_frame(&mut dir_in, FILE_DONE, &[]).unwrap();
    let mut dir_out = Vec::new();
    handle_file_write(&mut Cursor::new(dir_in), &mut dir_out, &write_req(&sub, 0));
    assert_err_prefix(&dir_out, ERR_INVALID_INPUT);
    assert_eq!(count_sibling_temps(dir.path()), 0);
}
