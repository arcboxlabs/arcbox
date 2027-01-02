use std::mem::size_of;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tempfile::TempDir;

use crate::fuse::{
    FATTR_MODE, FUSE_NO_FH, FUSE_SETUPMAPPING_FLAG_READ, FUSE_SETUPMAPPING_FLAG_WRITE,
    FuseAccessIn, FuseCreateIn, FuseEntryOut, FuseFallocateIn, FuseInHeader, FuseLinkIn,
    FuseMkdirIn, FuseMknodIn, FuseOpcode, FuseOpenIn, FuseOpenOut, FuseOutHeader, FuseReadIn,
    FuseReleaseIn, FuseRename2In, FuseRenameIn, FuseSetattrIn, FuseSetupMappingIn, FuseSetxattrIn,
    FuseWriteIn, open_flags,
};
use crate::passthrough::PassthroughFs;
use crate::server::FsServer;
use crate::{DaxMapper, FsConfig};

use super::{DispatcherConfig, FuseDispatcher};

fn setup_ro_dispatcher() -> (TempDir, FuseDispatcher) {
    let temp = TempDir::new().expect("failed to create temp dir");
    std::fs::write(temp.path().join("existing.txt"), b"readonly-data").unwrap();
    std::fs::create_dir(temp.path().join("subdir")).unwrap();
    let fs = Arc::new(PassthroughFs::new(temp.path()).expect("failed to create fs"));
    let cfg = DispatcherConfig {
        read_only: true,
        ..DispatcherConfig::default()
    };
    (temp, FuseDispatcher::new(fs, cfg))
}

fn req_bytes(opcode: FuseOpcode, nodeid: u64, body: &[u8]) -> Vec<u8> {
    let header = FuseInHeader {
        len: (FuseInHeader::SIZE + body.len()) as u32,
        opcode: opcode as u32,
        unique: 42,
        nodeid,
        uid: 0,
        gid: 0,
        pid: 0,
        padding: 0,
    };
    let mut out = Vec::with_capacity(header.len as usize);
    // SAFETY: FuseInHeader is plain old data with repr(C).
    out.extend_from_slice(unsafe {
        std::slice::from_raw_parts((&raw const header).cast::<u8>(), FuseInHeader::SIZE)
    });
    out.extend_from_slice(body);
    out
}

fn req_with<T: Copy>(opcode: FuseOpcode, nodeid: u64, payload: &T, tail: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(size_of::<T>() + tail.len());
    // SAFETY: All FUSE input payload structs passed here are plain old data with repr(C).
    body.extend_from_slice(unsafe {
        std::slice::from_raw_parts(
            std::ptr::from_ref::<T>(payload).cast::<u8>(),
            size_of::<T>(),
        )
    });
    body.extend_from_slice(tail);
    req_bytes(opcode, nodeid, &body)
}

fn resp_error(resp: &[u8]) -> i32 {
    assert!(resp.len() >= FuseOutHeader::SIZE);
    // SAFETY: FuseOutHeader is plain old data; read_unaligned handles arbitrary alignment.
    unsafe { std::ptr::read_unaligned(resp.as_ptr().cast::<FuseOutHeader>()) }.error
}

fn lookup_nodeid(dispatcher: &FuseDispatcher, name: &[u8]) -> u64 {
    let resp = dispatcher
        .dispatch(&req_bytes(FuseOpcode::Lookup, 1, name))
        .unwrap();
    assert_eq!(resp_error(&resp), 0);
    // SAFETY: FuseEntryOut follows FuseOutHeader in a successful LOOKUP response.
    unsafe { std::ptr::read_unaligned(resp[FuseOutHeader::SIZE..].as_ptr().cast::<FuseEntryOut>()) }
        .nodeid
}

#[test]
fn read_only_rejects_all_mutating_opcodes_with_erofs() {
    let (temp, dispatcher) = setup_ro_dispatcher();
    assert!(dispatcher.is_read_only());
    let ino = lookup_nodeid(&dispatcher, b"existing.txt\0");

    // SAFETY: FuseSetattrIn is an all-integer repr(C) struct where all-zeroes is valid.
    let mut setattr: FuseSetattrIn = unsafe { std::mem::zeroed() };
    setattr.valid = FATTR_MODE;
    setattr.mode = 0o777;
    let create = FuseCreateIn {
        flags: open_flags::O_RDWR,
        mode: 0o644,
        umask: 0,
        padding: 0,
    };
    // SAFETY: FuseWriteIn is an all-integer repr(C) struct where all-zeroes is valid.
    let mut write: FuseWriteIn = unsafe { std::mem::zeroed() };
    write.fh = 1;
    write.size = 4;
    let mkdir = FuseMkdirIn {
        mode: 0o755,
        umask: 0,
    };
    let mknod = FuseMknodIn {
        mode: u32::from(libc::S_IFREG) | 0o644,
        rdev: 0,
        umask: 0,
        padding: 0,
    };
    let falloc = FuseFallocateIn {
        fh: 1,
        offset: 0,
        length: 4096,
        mode: 0,
        padding: 0,
    };
    let ren2 = FuseRename2In {
        newdir: 1,
        flags: 0,
        padding: 0,
    };
    let setx = FuseSetxattrIn { size: 1, flags: 0 };

    let cases = [
        req_with(FuseOpcode::Create, 1, &create, b"created.txt\0"),
        req_with(FuseOpcode::Write, ino, &write, b"evil"),
        req_with(FuseOpcode::Setattr, ino, &setattr, &[]),
        req_bytes(FuseOpcode::Unlink, 1, b"existing.txt\0"),
        req_with(FuseOpcode::Mkdir, 1, &mkdir, b"newdir\0"),
        req_bytes(FuseOpcode::Rmdir, 1, b"subdir\0"),
        req_bytes(FuseOpcode::Symlink, 1, b"sym\0existing.txt\0"),
        req_with(
            FuseOpcode::Rename,
            1,
            &FuseRenameIn { newdir: 1 },
            b"existing.txt\0m\0",
        ),
        req_with(FuseOpcode::Rename2, 1, &ren2, b"existing.txt\0m2\0"),
        req_with(
            FuseOpcode::Link,
            1,
            &FuseLinkIn { oldnodeid: ino },
            b"hardlink.txt\0",
        ),
        req_with(FuseOpcode::Mknod, 1, &mknod, b"node\0"),
        req_with(FuseOpcode::Setxattr, ino, &setx, b"user.t\0v"),
        req_bytes(FuseOpcode::Removexattr, ino, b"user.t\0"),
        req_with(FuseOpcode::Fallocate, ino, &falloc, &[]),
        req_bytes(FuseOpcode::CopyFileRange, ino, &[0u8; 32]),
    ];

    for req in cases {
        assert_eq!(
            resp_error(&dispatcher.dispatch(&req).unwrap()),
            -libc::EROFS
        );
    }
    assert_eq!(
        std::fs::read(temp.path().join("existing.txt")).unwrap(),
        b"readonly-data"
    );
    assert!(temp.path().join("subdir").is_dir());
    assert!(!temp.path().join("created.txt").exists());
}

#[test]
fn read_only_open_blocks_write_flags_and_allows_rdonly_reads() {
    let (_temp, dispatcher) = setup_ro_dispatcher();
    let ino = lookup_nodeid(&dispatcher, b"existing.txt\0");

    for flags in [
        open_flags::O_WRONLY,
        open_flags::O_RDWR,
        open_flags::O_CREAT,
        open_flags::O_TRUNC,
        open_flags::O_APPEND,
        open_flags::O_TMPFILE,
        libc::O_WRONLY as u32,
        libc::O_RDWR as u32,
        libc::O_CREAT as u32,
        libc::O_TRUNC as u32,
        libc::O_APPEND as u32,
    ] {
        let req = req_with(FuseOpcode::Open, ino, &FuseOpenIn { flags, unused: 0 }, &[]);
        assert_eq!(
            resp_error(&dispatcher.dispatch(&req).unwrap()),
            -libc::EROFS
        );
    }

    let w_acc = req_with(
        FuseOpcode::Access,
        ino,
        &FuseAccessIn {
            mask: libc::W_OK as u32,
            padding: 0,
        },
        &[],
    );
    assert_eq!(
        resp_error(&dispatcher.dispatch(&w_acc).unwrap()),
        -libc::EROFS
    );
    let r_acc = req_with(
        FuseOpcode::Access,
        ino,
        &FuseAccessIn {
            mask: libc::R_OK as u32,
            padding: 0,
        },
        &[],
    );
    assert_eq!(resp_error(&dispatcher.dispatch(&r_acc).unwrap()), 0);

    let open_resp = dispatcher
        .dispatch(&req_with(
            FuseOpcode::Open,
            ino,
            &FuseOpenIn {
                flags: 0,
                unused: 0,
            },
            &[],
        ))
        .unwrap();
    assert_eq!(resp_error(&open_resp), 0);
    // SAFETY: FuseOpenOut follows FuseOutHeader in a successful OPEN response.
    let fh = unsafe {
        std::ptr::read_unaligned(
            open_resp[FuseOutHeader::SIZE..]
                .as_ptr()
                .cast::<FuseOpenOut>(),
        )
    }
    .fh;

    // SAFETY: FuseReadIn is an all-integer repr(C) struct where all-zeroes is valid.
    let mut read_in: FuseReadIn = unsafe { std::mem::zeroed() };
    read_in.fh = fh;
    read_in.size = 64;
    let read_resp = dispatcher
        .dispatch(&req_with(FuseOpcode::Read, ino, &read_in, &[]))
        .unwrap();
    assert_eq!(resp_error(&read_resp), 0);
    assert_eq!(&read_resp[FuseOutHeader::SIZE..], b"readonly-data");

    let rel_in = FuseReleaseIn {
        fh,
        flags: 0,
        release_flags: 0,
        lock_owner: 0,
    };
    assert_eq!(
        resp_error(
            &dispatcher
                .dispatch(&req_with(FuseOpcode::Release, ino, &rel_in, &[]))
                .unwrap()
        ),
        0
    );
}

#[test]
fn read_only_setup_mapping_and_fs_server_wiring() {
    struct MockMapper(AtomicBool);
    impl DaxMapper for MockMapper {
        fn setup_mapping(&self, _: i32, _: u64, _: u64, _: u64, writable: bool) -> Result<(), i32> {
            assert!(!writable);
            self.0.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn remove_mapping(&self, _: u64, _: u64) -> Result<(), i32> {
            Ok(())
        }
    }

    let (temp, mut dispatcher) = setup_ro_dispatcher();
    let ino = lookup_nodeid(&dispatcher, b"existing.txt\0");
    let rw_map = FuseSetupMappingIn {
        fh: FUSE_NO_FH,
        foffset: 0,
        len: 4096,
        flags: FUSE_SETUPMAPPING_FLAG_WRITE,
        moffset: 0,
    };
    let ro_map = FuseSetupMappingIn {
        flags: FUSE_SETUPMAPPING_FLAG_READ,
        ..rw_map
    };

    assert_eq!(
        resp_error(
            &dispatcher
                .dispatch(&req_with(FuseOpcode::SetupMapping, ino, &rw_map, &[]))
                .unwrap()
        ),
        -libc::EROFS
    );
    let mapper = Arc::new(MockMapper(AtomicBool::new(false)));
    dispatcher.set_dax_mapper(Arc::clone(&mapper) as Arc<dyn DaxMapper>);
    assert_eq!(
        resp_error(
            &dispatcher
                .dispatch(&req_with(FuseOpcode::SetupMapping, ino, &rw_map, &[]))
                .unwrap()
        ),
        -libc::EROFS
    );
    assert!(!mapper.0.load(Ordering::SeqCst));
    assert_eq!(
        resp_error(
            &dispatcher
                .dispatch(&req_with(FuseOpcode::SetupMapping, ino, &ro_map, &[]))
                .unwrap()
        ),
        0
    );
    assert!(mapper.0.load(Ordering::SeqCst));

    let mut server = FsServer::new(FsConfig {
        source: temp.path().to_string_lossy().into_owned(),
        read_only: true,
        ..FsConfig::default()
    });
    server.start().unwrap();
    assert!(server.dispatcher().unwrap().is_read_only());
    let mkdir_req = req_with(
        FuseOpcode::Mkdir,
        1,
        &FuseMkdirIn {
            mode: 0o755,
            umask: 0,
        },
        b"via_srv\0",
    );
    assert_eq!(
        resp_error(&server.handle_request(&mkdir_req).unwrap()),
        -libc::EROFS
    );
}
