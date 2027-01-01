use std::mem::size_of;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tempfile::TempDir;

use crate::DaxMapper;
use crate::fuse::{
    FATTR_FH, FATTR_SIZE, FUSE_NO_FH, FUSE_SETUPMAPPING_FLAG_READ, FUSE_SETUPMAPPING_FLAG_WRITE,
    FuseBatchForgetIn, FuseDirent, FuseEntryOut, FuseForgetOne, FuseGetxattrIn, FuseGetxattrOut,
    FuseInHeader, FuseOpcode, FuseOpenIn, FuseOpenOut, FuseOutHeader, FuseReadIn, FuseSetattrIn,
    FuseSetupMappingIn, FuseSetxattrIn, open_flags,
};
use crate::passthrough::PassthroughFs;

use super::{DispatcherConfig, FuseDispatcher};

fn make_req<T: Copy>(opcode: FuseOpcode, nodeid: u64, payload: Option<&T>, tail: &[u8]) -> Vec<u8> {
    let body_len = payload.map_or(0, |_| size_of::<T>()) + tail.len();
    let hdr = FuseInHeader {
        len: (FuseInHeader::SIZE + body_len) as u32,
        opcode: opcode as u32,
        unique: 99,
        nodeid,
        uid: 0,
        gid: 0,
        pid: 0,
        padding: 0,
    };
    let mut buf = Vec::with_capacity(hdr.len as usize);
    // SAFETY: FuseInHeader is a repr(C) POD struct.
    buf.extend_from_slice(unsafe {
        std::slice::from_raw_parts((&raw const hdr).cast::<u8>(), FuseInHeader::SIZE)
    });
    if let Some(p) = payload {
        // SAFETY: All FUSE payload structs used in tests are repr(C) POD types.
        buf.extend_from_slice(unsafe {
            std::slice::from_raw_parts(std::ptr::from_ref::<T>(p).cast::<u8>(), size_of::<T>())
        });
    }
    buf.extend_from_slice(tail);
    buf
}

fn out_err(resp: &[u8]) -> i32 {
    assert!(resp.len() >= FuseOutHeader::SIZE);
    // SAFETY: FuseOutHeader is a repr(C) POD struct; read_unaligned handles any alignment.
    unsafe { std::ptr::read_unaligned(resp.as_ptr().cast::<FuseOutHeader>()) }.error
}

fn send_err<T: Copy>(d: &FuseDispatcher, op: FuseOpcode, ino: u64, p: Option<&T>, t: &[u8]) -> i32 {
    out_err(&d.dispatch(&make_req(op, ino, p, t)).unwrap())
}

fn lookup_ino(d: &FuseDispatcher, name: &[u8]) -> u64 {
    let resp = d
        .dispatch(&make_req::<u8>(FuseOpcode::Lookup, 1, None, name))
        .unwrap();
    assert_eq!(out_err(&resp), 0);
    // SAFETY: FuseEntryOut follows FuseOutHeader in a successful LOOKUP reply.
    unsafe { std::ptr::read_unaligned(resp[FuseOutHeader::SIZE..].as_ptr().cast::<FuseEntryOut>()) }
        .nodeid
}

fn open_fh(d: &FuseDispatcher, ino: u64, flags: u32) -> u64 {
    let resp = d
        .dispatch(&make_req(
            FuseOpcode::Open,
            ino,
            Some(&FuseOpenIn { flags, unused: 0 }),
            &[],
        ))
        .unwrap();
    assert_eq!(out_err(&resp), 0);
    // SAFETY: FuseOpenOut follows FuseOutHeader in a successful OPEN reply.
    unsafe { std::ptr::read_unaligned(resp[FuseOutHeader::SIZE..].as_ptr().cast::<FuseOpenOut>()) }
        .fh
}

#[test]
fn batch_forget_evicts_entries_returns_empty_reply_and_bounds_oversized_count() {
    let temp = TempDir::new().unwrap();
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(temp.path().join(name), b"x").unwrap();
    }
    let fs = Arc::new(PassthroughFs::new(temp.path()).unwrap());
    let d = FuseDispatcher::new(fs, DispatcherConfig::default());

    let a = lookup_ino(&d, b"a.txt\0");
    let b = lookup_ino(&d, b"b.txt\0");
    let _b2 = lookup_ino(&d, b"b.txt\0");
    let c = lookup_ino(&d, b"c.txt\0");

    let entries = [
        FuseForgetOne {
            nodeid: a,
            nlookup: 1,
        },
        FuseForgetOne {
            nodeid: b,
            nlookup: 1,
        },
    ];
    // SAFETY: `[FuseForgetOne; 2]` is repr(C) POD.
    let tail =
        unsafe { std::slice::from_raw_parts(entries.as_ptr().cast::<u8>(), size_of_val(&entries)) };
    let hdr = FuseBatchForgetIn { count: 2, dummy: 0 };
    assert_eq!(
        d.dispatch(&make_req(FuseOpcode::BatchForget, 1, Some(&hdr), tail))
            .unwrap(),
        b""
    );

    assert_eq!(
        send_err::<u8>(&d, FuseOpcode::Getattr, a, None, &[]),
        -libc::EBADF
    );
    assert_eq!(send_err::<u8>(&d, FuseOpcode::Getattr, b, None, &[]), 0);

    // Malicious `count = u32::MAX` with only 1 entry in body must clamp safely.
    let one = FuseForgetOne {
        nodeid: c,
        nlookup: u64::MAX,
    };
    // SAFETY: `FuseForgetOne` is repr(C) POD.
    let one_bytes = unsafe {
        std::slice::from_raw_parts((&raw const one).cast::<u8>(), size_of::<FuseForgetOne>())
    };
    let bad = FuseBatchForgetIn {
        count: u32::MAX,
        dummy: 0,
    };
    assert_eq!(
        d.dispatch(&make_req(FuseOpcode::BatchForget, 1, Some(&bad), one_bytes))
            .unwrap(),
        b""
    );
    assert_eq!(
        send_err::<u8>(&d, FuseOpcode::Getattr, c, None, &[]),
        -libc::EBADF
    );
}

#[test]
fn dax_setup_mapping_verifies_regular_inode_identity_and_handle_permissions() {
    struct CountingMapper(AtomicUsize);
    impl DaxMapper for CountingMapper {
        fn setup_mapping(&self, _: i32, _: u64, _: u64, _: u64, _: bool) -> Result<(), i32> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn remove_mapping(&self, _: u64, _: u64) -> Result<(), i32> {
            Ok(())
        }
    }

    let temp = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    std::fs::write(outside.path().join("host.bin"), b"HOST").unwrap();
    std::fs::write(temp.path().join("f1.bin"), b"1111").unwrap();
    std::fs::write(temp.path().join("f2.bin"), b"2222").unwrap();
    std::os::unix::fs::symlink(outside.path().join("host.bin"), temp.path().join("sym")).unwrap();

    let fs = Arc::new(PassthroughFs::new(temp.path()).unwrap());
    let mapper = Arc::new(CountingMapper(AtomicUsize::new(0)));
    let mut d = FuseDispatcher::new(Arc::clone(&fs), DispatcherConfig::default());
    d.set_dax_mapper(Arc::clone(&mapper) as Arc<dyn DaxMapper>);

    let f1 = lookup_ino(&d, b"f1.bin\0");
    let f2 = lookup_ino(&d, b"f2.bin\0");
    let sym = lookup_ino(&d, b"sym\0");

    let base_map = FuseSetupMappingIn {
        fh: FUSE_NO_FH,
        foffset: 0,
        len: 4096,
        flags: FUSE_SETUPMAPPING_FLAG_READ,
        moffset: 0,
    };
    assert_ne!(
        send_err(&d, FuseOpcode::SetupMapping, sym, Some(&base_map), &[]),
        0
    );
    assert_eq!(mapper.0.load(Ordering::SeqCst), 0);

    let ro_fh = open_fh(&d, f1, 0);
    let ro_map = FuseSetupMappingIn {
        fh: ro_fh,
        ..base_map
    };
    assert_eq!(
        send_err(&d, FuseOpcode::SetupMapping, f2, Some(&ro_map), &[]),
        -libc::EBADF
    );

    let rw_on_ro = FuseSetupMappingIn {
        flags: FUSE_SETUPMAPPING_FLAG_WRITE,
        ..ro_map
    };
    assert_eq!(
        send_err(&d, FuseOpcode::SetupMapping, f1, Some(&rw_on_ro), &[]),
        -libc::EACCES
    );
    assert_eq!(mapper.0.load(Ordering::SeqCst), 0);

    assert_eq!(
        send_err(&d, FuseOpcode::SetupMapping, f1, Some(&ro_map), &[]),
        0
    );
    let rw_fh = open_fh(&d, f1, open_flags::O_RDWR);
    let valid_rw = FuseSetupMappingIn {
        fh: rw_fh,
        flags: FUSE_SETUPMAPPING_FLAG_WRITE,
        ..base_map
    };
    assert_eq!(
        send_err(&d, FuseOpcode::SetupMapping, f1, Some(&valid_rw), &[]),
        0
    );
    assert_eq!(mapper.0.load(Ordering::SeqCst), 2);
}

#[test]
fn xattr_lifecycle_and_readdirplus_reverse_index_coherence() {
    let temp = TempDir::new().unwrap();
    std::fs::write(temp.path().join("item.txt"), b"payload").unwrap();

    let fs = Arc::new(PassthroughFs::new(temp.path()).unwrap());
    let d = FuseDispatcher::new(Arc::clone(&fs), DispatcherConfig::default());
    let ino = lookup_ino(&d, b"item.txt\0");

    let create_hdr = FuseSetxattrIn {
        size: 3,
        flags: 0x1,
    };
    assert_eq!(
        send_err(
            &d,
            FuseOpcode::Setxattr,
            ino,
            Some(&create_hdr),
            b"user.k\0one"
        ),
        0
    );
    assert_eq!(
        send_err(
            &d,
            FuseOpcode::Setxattr,
            ino,
            Some(&create_hdr),
            b"user.k\0one"
        ),
        -libc::EEXIST
    );
    let repl_hdr = FuseSetxattrIn {
        size: 3,
        flags: 0x2,
    };
    assert_eq!(
        send_err(
            &d,
            FuseOpcode::Setxattr,
            ino,
            Some(&repl_hdr),
            b"user.k\0two"
        ),
        0
    );

    let get_hdr = FuseGetxattrIn {
        size: 64,
        padding: 0,
    };
    let get_x = d
        .dispatch(&make_req(
            FuseOpcode::Getxattr,
            ino,
            Some(&get_hdr),
            b"user.k\0",
        ))
        .unwrap();
    assert_eq!(out_err(&get_x), 0);
    assert_eq!(&get_x[FuseOutHeader::SIZE..], b"two");

    let zero_hdr = FuseGetxattrIn {
        size: 0,
        padding: 0,
    };
    let list_sz = d
        .dispatch(&make_req(FuseOpcode::Listxattr, ino, Some(&zero_hdr), &[]))
        .unwrap();
    // SAFETY: FuseGetxattrOut follows FuseOutHeader when size == 0.
    let len = unsafe {
        std::ptr::read_unaligned(
            list_sz[FuseOutHeader::SIZE..]
                .as_ptr()
                .cast::<FuseGetxattrOut>(),
        )
    }
    .size;
    assert!(len >= 7);

    let list_names = d
        .dispatch(&make_req(FuseOpcode::Listxattr, ino, Some(&get_hdr), &[]))
        .unwrap();
    assert!(
        list_names[FuseOutHeader::SIZE..]
            .windows(7)
            .any(|w| w == b"user.k\0")
    );
    assert_eq!(
        send_err::<u8>(&d, FuseOpcode::Removexattr, ino, None, b"user.k\0"),
        0
    );

    let opendir = d
        .dispatch(&make_req(
            FuseOpcode::Opendir,
            1,
            Some(&FuseOpenIn {
                flags: 0,
                unused: 0,
            }),
            &[],
        ))
        .unwrap();
    // SAFETY: FuseOpenOut follows FuseOutHeader.
    let dir_fh = unsafe {
        std::ptr::read_unaligned(
            opendir[FuseOutHeader::SIZE..]
                .as_ptr()
                .cast::<FuseOpenOut>(),
        )
    }
    .fh;
    // SAFETY: FuseReadIn is an all-integer repr(C) struct valid when zeroed.
    let mut rd_in: FuseReadIn = unsafe { std::mem::zeroed() };
    rd_in.fh = dir_fh;
    rd_in.size = 4096;
    let rdp = d
        .dispatch(&make_req(FuseOpcode::Readdirplus, 1, Some(&rd_in), &[]))
        .unwrap();
    assert_eq!(out_err(&rdp), 0);

    let body = &rdp[FuseOutHeader::SIZE..];
    let mut pos = 0;
    let mut found_item = None;
    while pos + size_of::<FuseEntryOut>() + size_of::<FuseDirent>() <= body.len() {
        // SAFETY: FuseEntryOut and FuseDirent are packed in the READDIRPLUS buffer.
        let e_out =
            unsafe { std::ptr::read_unaligned(body[pos..].as_ptr().cast::<FuseEntryOut>()) };
        let d_off = pos + size_of::<FuseEntryOut>();
        // SAFETY: FuseDirent immediately follows FuseEntryOut.
        let dirent =
            unsafe { std::ptr::read_unaligned(body[d_off..].as_ptr().cast::<FuseDirent>()) };
        let name_off = d_off + size_of::<FuseDirent>();
        if &body[name_off..name_off + dirent.namelen as usize] == b"item.txt" {
            found_item = Some(e_out.nodeid);
        }
        pos = d_off + FuseDirent::size(dirent.namelen as usize);
    }
    assert_eq!(found_item, Some(ino));

    fs.forget(ino, 2);
    assert!(fs.getattr(ino).is_err());
}

#[test]
fn fuse_setattr_fattr_fh_ftruncate_honors_handle_writability_on_0444_file() {
    use std::os::unix::fs::PermissionsExt;

    let temp = TempDir::new().unwrap();
    let p = temp.path().join("ftrunc.bin");
    std::fs::write(&p, b"0123456789").unwrap();

    let fs = Arc::new(PassthroughFs::new(temp.path()).unwrap());
    let d = FuseDispatcher::new(fs, DispatcherConfig::default());
    let ino = lookup_ino(&d, b"ftrunc.bin\0");
    let rw_fh = open_fh(&d, ino, open_flags::O_RDWR);
    let ro_fh = open_fh(&d, ino, 0);

    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o444)).unwrap();

    // SAFETY: FuseSetattrIn is an all-integer repr(C) struct valid when zeroed.
    let mut trunc_rw: FuseSetattrIn = unsafe { std::mem::zeroed() };
    trunc_rw.valid = FATTR_SIZE | FATTR_FH;
    trunc_rw.fh = rw_fh;
    trunc_rw.size = 5;
    assert_eq!(
        send_err(&d, FuseOpcode::Setattr, ino, Some(&trunc_rw), &[]),
        0
    );
    assert_eq!(std::fs::metadata(&p).unwrap().len(), 5);

    d.dispatch(&make_req(
        FuseOpcode::Release,
        ino,
        Some(&crate::fuse::FuseReleaseIn {
            fh: rw_fh,
            flags: 0,
            release_flags: 0,
            lock_owner: 0,
        }),
        &[],
    ))
    .unwrap();

    let mut trunc_ro = trunc_rw;
    trunc_ro.fh = ro_fh;
    trunc_ro.size = 2;
    assert_eq!(
        send_err(&d, FuseOpcode::Setattr, ino, Some(&trunc_ro), &[]),
        -libc::EACCES
    );
}
