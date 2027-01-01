use std::error::Error;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::io::FromRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use arcbox_vmm::{BlockDeviceConfig, VmBackend, Vmm, VmmConfig};
use tracing::field::{Field, Visit};
use tracing_subscriber::Layer as _;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

const DISK_BYTES: u64 = 256 << 20;
const CMDLINE: &str = "console=hvc0 rdinit=/init loglevel=4 panic=-1";
/// The guest's vsock echo port (`guest/init.c`).
const VSOCK_PORT: u32 = 5000;
/// The guest's vsock port that holds every connection open (`guest/init.c`).
const VSOCK_HOLD_PORT: u32 = 5001;
/// Balloon inflation held across the first checkpoint; each restore flips
/// between it and none.
const BALLOON_BYTES: u64 = 64 << 20;

/// What the probe needs to rebuild the same machine in another process.
#[derive(serde::Serialize, serde::Deserialize)]
struct Spec {
    kernel: PathBuf,
    initrd: PathBuf,
    vcpus: u32,
    memory: u64,
    /// Kernel parameters appended to [`CMDLINE`] (`SPIKE_APPEND`).
    append: String,
    /// The last tick line the guest printed before the checkpoint.
    last_tick: String,
    /// Host ports of the echo, idle, stream and stall servers the guest's
    /// TCP clients dial (`SPIKE_NET=1`); the machine then has virtio-net and
    /// virtio-vsock.
    #[serde(default)]
    net_ports: Option<[u16; 4]>,
    /// The balloon inflation at the checkpoint.
    #[serde(default)]
    balloon_bytes: u64,
}

pub fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let usage = "usage: checkpoint_linux_spike save|restore <dir> <run_s>";
    let (mode, dir, run_s) = match args.as_slice() {
        [_, m, d, s] => (m.as_str(), PathBuf::from(d), s.parse::<u64>()?),
        _ => return Err(usage.into()),
    };
    let console = Console::install();
    // The network datapath runs on the ambient Tokio runtime.
    let rt = tokio::runtime::Runtime::new()?;
    let _rt = rt.enter();
    match mode {
        "save" => save(&dir, run_s, &console),
        "restore" => restore(&dir, run_s, &console),
        _ => Err(usage.into()),
    }
}

fn config(spec: &Spec, disk: &Path) -> VmmConfig {
    VmmConfig {
        vcpu_count: spec.vcpus,
        memory_size: spec.memory,
        kernel_path: spec.kernel.clone(),
        kernel_cmdline: match spec.net_ports {
            Some([a, b, c, d]) => format!("{CMDLINE} {} spike_net={a},{b},{c},{d}", spec.append),
            None => format!("{CMDLINE} {}", spec.append),
        },
        initrd_path: Some(spec.initrd.clone()),
        serial_console: true,
        virtio_console: true,
        networking: spec.net_ports.is_some(),
        vsock: spec.net_ports.is_some(),
        guest_cid: spec.net_ports.map(|_| 3),
        balloon: true,
        debug_console_socket: Some(ConsoleInput::path()),
        block_devices: vec![BlockDeviceConfig {
            path: disk.to_path_buf(),
            read_only: false,
        }],
        backend: VmBackend::Hv,
        ..VmmConfig::default()
    }
}

fn save(dir: &Path, run_s: u64, console: &Console) -> Result<()> {
    fs::create_dir_all(dir)?;
    let mut spec = Spec {
        kernel: env_path("SPIKE_KERNEL").map_or_else(default_kernel, Ok)?,
        initrd: env_path("SPIKE_INITRD")
            .unwrap_or_else(|| dir.join("..").join("initramfs.cpio.gz")),
        vcpus: std::env::var("SPIKE_VCPUS").map_or(Ok(4), |v| v.parse())?,
        memory: 1 << 30,
        append: std::env::var("SPIKE_APPEND").unwrap_or_default(),
        last_tick: String::new(),
        net_ports: None,
        balloon_bytes: BALLOON_BYTES,
    };
    let echo = if std::env::var("SPIKE_NET").as_deref() == Ok("1") {
        let servers = Servers::serve([0; 4])?;
        spec.net_ports = Some(servers.ports());
        Some(servers)
    } else {
        None
    };
    let disk = dir.join("live-disk.img");
    fs::File::create(&disk)?.set_len(DISK_BYTES)?;

    let vmm = Arc::new(Mutex::new(Vmm::new(config(&spec, &disk))?));
    let t = Instant::now();
    vmm.lock().unwrap().start()?;
    console.wait_for(|l| l.starts_with("tick "), Duration::from_secs(30))?;
    println!(
        "[save] booted, first tick {:.0} ms after start",
        ms(t.elapsed())
    );
    // Console input and a balloon inflation before the checkpoint, so the
    // restore continues on rings the guest has used.
    let input = ConsoleInput::connect()?;
    input.send(console, "save")?;
    vmm.lock().unwrap().set_balloon_target(BALLOON_BYTES)?;
    wait_until(Duration::from_secs(10), || {
        vmm.lock().unwrap().get_balloon_stats().current_bytes == BALLOON_BYTES
    })
    .map_err(|()| "the guest did not inflate the balloon")?;
    // The first host vsock connection of the process, held by the guest
    // across the checkpoint.
    let held = match &echo {
        Some(_) => {
            console.wait_for(|l| l == "vsock-hold listening", Duration::from_secs(10))?;
            Some(hold_vsock(&vmm)?)
        }
        None => None,
    };
    let driver = echo.as_ref().map(|_| VsockDriver::start(&vmm));
    if driver.is_some() {
        // Checkpoint with every connection open and carrying traffic.
        console.wait_for(
            |l| {
                Tick::parse(l)
                    .and_then(|t| t.net)
                    .is_some_and(|n| n[0] > 0 && n[3] > 0 && n[6] > 0)
            },
            Duration::from_secs(30),
        )?;
        if echo
            .as_ref()
            .is_some_and(|s| s.idle.first_conn.get().is_none())
        {
            return Err("the guest's idle connection did not open".into());
        }
    }
    // Land the pause at an arbitrary point inside a tick period.
    let jitter = Duration::from_micros(u64::from(std::process::id()) * 7919 % 900_000);
    std::thread::sleep(Duration::from_secs(run_s) + jitter);

    let report = vmm.lock().unwrap().hv_checkpoint(dir)?;
    spec.last_tick = console
        .last(|l| l.starts_with("tick "))
        .ok_or("no tick before the checkpoint")?;
    if let Some(d) = &driver {
        d.stop.store(true, Ordering::Release);
    }
    vmm.lock().unwrap().stop()?;
    drop(held);
    fs::write(dir.join("spike.json"), serde_json::to_vec_pretty(&spec)?)?;
    fs::remove_file(&disk)?;

    let fails = console
        .lines()
        .iter()
        .filter(|l| l.starts_with("FAIL"))
        .count();
    println!("[save] {report}");
    println!("[save] last tick before checkpoint: {}", spec.last_tick);
    if echo.is_some() {
        check_saved_mac(dir, console)?;
    }
    if fails > 0 {
        return Err(format!("guest reported {fails} FAIL lines before the checkpoint").into());
    }
    Ok(())
}

fn restore(dir: &Path, run_s: u64, console: &Console) -> Result<()> {
    let spec: Spec = serde_json::from_slice(&fs::read(dir.join("spike.json"))?)?;
    let saved = Tick::parse(&spec.last_tick).ok_or("bad saved tick")?;
    let run = dir.join(format!("run-{}", std::process::id()));
    fs::create_dir_all(&run)?;
    let disk = run.join("disk0.img");
    if std::env::var("SPIKE_TAMPER").as_deref() == Ok("disk") {
        // Negative control: a disk that does not match guest RAM.
        fs::File::create(&disk)?.set_len(DISK_BYTES)?;
    } else {
        clone(&dir.join("disk0.img"), &disk)?;
    }

    // The guest's TCP client redials the same port.
    let echo = spec.net_ports.map(Servers::serve).transpose()?;
    let vmm = Arc::new(Mutex::new(Vmm::new(config(&spec, &disk))?));
    let t = Instant::now();
    vmm.lock().unwrap().hv_restore(dir)?;
    println!("[restore] hv_restore returned in {:.1} ms", ms(t.elapsed()));
    let balloon = vmm.lock().unwrap().get_balloon_stats();
    // The restored process's first host vsock connection, to the port where
    // the guest still holds the reset one from before the checkpoint. The
    // new connection must not reuse its address.
    let held = echo.as_ref().map(|_| hold_vsock(&vmm));
    let driver = echo.as_ref().map(|_| VsockDriver::start(&vmm));
    let first = console.wait_for(|l| l.starts_with("tick "), Duration::from_secs(5));
    let first_ms = ms(t.elapsed());
    let mut problems = Vec::new();
    // The restored balloon holds the saved inflation, and its queues still
    // work in the direction the guest has not used since.
    if (balloon.target_bytes, balloon.current_bytes) != (spec.balloon_bytes, spec.balloon_bytes) {
        problems.push(format!(
            "balloon restored at target {} / current {} bytes, saved {}",
            balloon.target_bytes, balloon.current_bytes, spec.balloon_bytes
        ));
    }
    let balloon_next = if spec.balloon_bytes == 0 {
        BALLOON_BYTES
    } else {
        0
    };
    vmm.lock().unwrap().set_balloon_target(balloon_next)?;
    let moved = wait_until(Duration::from_secs(5), || {
        vmm.lock().unwrap().get_balloon_stats().current_bytes == balloon_next
    });
    let balloon_ms = ms(t.elapsed());
    if moved.is_err() {
        problems.push(format!(
            "the restored guest did not move the balloon to {balloon_next} bytes"
        ));
    }
    // The restored console RX ring takes new input.
    if let Err(e) = ConsoleInput::connect().and_then(|i| i.send(console, "restore")) {
        problems.push(format!("console input after restore: {e}"));
    }
    println!(
        "[restore] balloon restored at {} MiB, at {} MiB {balloon_ms:.0} ms after hv_restore \
         was called; console input echoed",
        balloon.current_bytes >> 20,
        balloon_next >> 20,
    );
    match &held {
        Some(Ok(_)) => println!("[restore] vsock: the first connect after restore was accepted"),
        Some(Err(e)) => problems.push(format!("the first vsock connect after restore: {e}")),
        None => {}
    }
    let elapsed = t.elapsed();
    std::thread::sleep(Duration::from_secs(run_s).saturating_sub(elapsed));
    // A second-generation checkpoint of the restored machine, whose RAM is
    // mapped from the first one's image.
    let resave = env_path("SPIKE_RESAVE");
    let resaved = match &resave {
        Some(next) => Some(vmm.lock().unwrap().hv_checkpoint(next)?),
        None => None,
    };
    if let Some(d) = &driver {
        d.stop.store(true, Ordering::Release);
    }
    vmm.lock().unwrap().stop()?;
    let _ = fs::remove_dir_all(&run);
    if let (Some(next), Some(report)) = (&resave, &resaved) {
        let mut next_spec: Spec = serde_json::from_slice(&fs::read(dir.join("spike.json"))?)?;
        next_spec.balloon_bytes = balloon_next;
        next_spec.last_tick = console
            .last(|l| l.starts_with("tick "))
            .ok_or("no tick before the checkpoint")?;
        fs::write(
            next.join("spike.json"),
            serde_json::to_vec_pretty(&next_spec)?,
        )?;
        println!("[restore] resaved: {report}");
    }
    let first = first?;

    let lines = console.lines();
    let ticks: Vec<Tick> = lines.iter().filter_map(|l| Tick::parse(l)).collect();
    let last = ticks.last().ok_or("no tick after restore")?;
    let head = Tick::parse(&first).ok_or("bad tick")?;
    println!("[restore] saved  {}", spec.last_tick);
    println!("[restore] first  {first} ({first_ms:.0} ms after hv_restore was called)");
    println!(
        "[restore] last   {}",
        lines.iter().rev().find(|l| l.starts_with("tick ")).unwrap()
    );

    for l in lines.iter().filter(|l| l.starts_with("FAIL")).take(5) {
        problems.push(format!("guest: {l}"));
    }
    if head.n != saved.n + 1 {
        problems.push(format!("tick counter jumped {} -> {}", saved.n, head.n));
    }
    // One tick period after the saved tick, give or take scheduling.
    let gap = head.mono_ms.wrapping_sub(saved.mono_ms);
    if !(900..=1500).contains(&gap) {
        problems.push(format!(
            "monotonic clock jumped {gap} ms across the checkpoint"
        ));
    }
    // Every thread completes I/O in every second, from the checkpoint on.
    let mut prev = &saved;
    for t in &ticks {
        for (i, (&before, &after)) in prev.ops.iter().zip(&t.ops).enumerate() {
            if after <= before {
                problems.push(format!(
                    "thread {i} made no progress between ticks {} and {}",
                    prev.n, t.n
                ));
            }
        }
        prev = t;
    }
    if last.fails != 0 {
        problems.push(format!("guest counted {} failures", last.fails));
    }
    if ticks.len() as u64 + 1 < run_s {
        problems.push(format!("only {} ticks in {run_s} s", ticks.len()));
    }
    let done: Vec<u64> = saved
        .ops
        .iter()
        .zip(&last.ops)
        .map(|(b, a)| a.saturating_sub(*b))
        .collect();
    println!(
        "[restore] {} ticks, ops per thread after restore {done:?} (vda, vda, hvc, hvc)",
        ticks.len()
    );
    if let (Some(echo), Some(driver)) = (&echo, &driver) {
        let pend_saved = spec
            .net_ports
            .is_some_and(|p| saved_reset_from(dir, p[3]).unwrap_or(false));
        let ticks = (&saved, last);
        check_net(ticks, console, t, echo, driver, pend_saved, &mut problems);
    }
    if problems.is_empty() {
        println!("[restore] OK");
        Ok(())
    } else {
        Err(problems.join("; ").into())
    }
}

/// The checkpoint carries the MAC the guest read at boot, which a restored
/// NIC advertises (`VirtioDevice::load_config`).
fn check_saved_mac(dir: &Path, console: &Console) -> Result<()> {
    let guest = console
        .last(|l| l.starts_with("spike-init: eth0 mac "))
        .ok_or("the guest printed no MAC")?;
    let guest = guest.trim_start_matches("spike-init: eth0 mac ");
    let state: serde_json::Value = serde_json::from_slice(&fs::read(dir.join("state.json"))?)?;
    let saved: Vec<String> = state["devices"]
        .as_array()
        .ok_or("state.json has no devices")?
        .iter()
        .filter_map(|d| {
            let c: Vec<u64> = d["config"]
                .as_array()?
                .iter()
                .filter_map(serde_json::Value::as_u64)
                .collect();
            (c.len() == 6).then(|| {
                c.iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<Vec<_>>()
                    .join(":")
            })
        })
        .collect();
    println!("[save] guest eth0 MAC {guest}, saved NIC MACs {saved:?}");
    if saved != [guest] {
        return Err("the checkpoint does not carry the guest's MAC".into());
    }
    Ok(())
}

/// Spike 4: the stale connections of the checkpointed process end in the
/// guest at once, and new ones carry traffic.
fn check_net(
    (saved, last): (&Tick, &Tick),
    console: &Console,
    t: Instant,
    servers: &Servers,
    driver: &VsockDriver,
    pend_saved: bool,
    problems: &mut Vec<String>,
) {
    let lines = console.lines();
    let (Some(before), Some(after)) = (saved.net, last.net) else {
        problems.push("tick lines carry no net counters".into());
        return;
    };
    let d = |i: usize| after[i].saturating_sub(before[i]);
    let since = |at: &OnceLock<Instant>| at.get().map(|a| ms(a.duration_since(t)));
    println!(
        "[restore] tcp: {} echoes, stale flow ended by {} reset / {} timeout, \
         first reconnect {:?} ms; vsock: {} guest / {} host echoes, {} ended, first echo {:?} ms",
        d(0),
        d(1),
        d(2),
        since(&servers.echo.first_conn),
        d(3),
        driver.echoes.load(Ordering::Relaxed),
        d(4),
        since(&driver.first_echo),
    );
    println!(
        "[restore] idle: {} ended, reconnect {:?} ms; download: {} KiB after restore, {} ended, \
         reconnect {:?} ms",
        d(5),
        since(&servers.idle.first_conn),
        d(6),
        d(7),
        since(&servers.stream.first_conn),
    );
    for l in lines.iter().filter(|l| l.contains("-end ")) {
        println!("[restore] guest: {l}");
    }
    // A vsock write after the transport reset reports ENOTCONN (107)
    // rather than ECONNRESET.
    let reset = |l: &&String| {
        l.contains("errno 104") || (l.starts_with("vsock-end") && l.contains("errno 107"))
    };
    if !lines
        .iter()
        .filter(|l| l.contains("-end ") && !l.starts_with("pend-end"))
        .all(|l| reset(&l))
    {
        problems.push("a connection ended other than by a reset".into());
    }
    // The idle client sends nothing, so only a reset from the host ends it.
    if d(5) != 1 || servers.idle.first_conn.get().is_none() {
        problems.push(format!(
            "{} idle connections ended, expected 1 and a reconnect",
            d(5)
        ));
    }
    if d(7) != 1 || d(6) == 0 {
        problems.push(format!(
            "{} downloads ended, {} KiB after restore; expected 1 and progress",
            d(7),
            d(6)
        ));
    }
    if d(0) == 0 {
        problems.push("guest TCP client made no progress".into());
    }
    // The stale flow must end by the datapath's RST, not the client's own
    // receive timeout.
    if (d(1), d(2)) != (1, 0) {
        problems.push(format!(
            "stale TCP flow ended by {} reset / {} timeout, expected one reset",
            d(1),
            d(2)
        ));
    }
    if d(3) == 0 || driver.echoes.load(Ordering::Relaxed) == 0 {
        problems.push("no vsock traffic after restore".into());
    }
    if d(4) != 1 {
        problems.push(format!("{} vsock connections ended, expected 1", d(4)));
    }
    check_handshake_and_lease(&d, console, t, pend_saved, problems);
}

/// Whether the checkpoint in `dir` saved a reset from host port `port`, that
/// is, whether the guest's dial to it was pending in the datapath. The
/// pend client sleeps between dials and its SYN takes a moment to reach the
/// host, so a checkpoint can land outside a pending dial.
fn saved_reset_from(dir: &Path, port: u16) -> Result<bool> {
    let state: serde_json::Value = serde_json::from_slice(&fs::read(dir.join("state.json"))?)?;
    let resets = state["tcp_resets"].as_array().ok_or("no tcp_resets")?;
    // Ethernet (14) + IPv4 without options (20), then the TCP source port.
    Ok(resets.iter().any(|frame| {
        let byte = |i: usize| frame[i].as_u64().unwrap_or(0) as u16;
        ((byte(34) << 8) | byte(35)) == port
    }))
}

/// The gap follow-up: a connect pending in the datapath at the checkpoint
/// fails at once after the restore, and the new datapath renews the lease
/// the old one granted.
fn check_handshake_and_lease(
    d: &dyn Fn(usize) -> u64,
    console: &Console,
    t: Instant,
    pend_saved: bool,
    problems: &mut Vec<String>,
) {
    println!(
        "[restore] dhcp: {} renewals acked, {} timed out after restore",
        d(8),
        d(9)
    );
    if d(8) == 0 {
        problems.push("no DHCP renewal was acked after restore".into());
    }
    // The new datapath never saw the pending dial, so only the reset the
    // checkpoint saved can end it at once. Without that reset the guest
    // retransmits its SYN into a fresh 5 s dial. The guest's own wait
    // includes the time before the checkpoint, so it is no evidence.
    if !pend_saved {
        println!("[restore] pending connect: none was pending at the checkpoint");
        return;
    }
    match console.first(|l| l.starts_with("pend-end ")) {
        Some((at, line)) => {
            println!(
                "[restore] pending connect: {line}, {:.0} ms after hv_restore was called",
                ms(at.duration_since(t))
            );
            if !line.contains("errno 111") {
                problems.push(format!("pending connect ended by {line}"));
            }
            if at.duration_since(t) > Duration::from_secs(1) {
                problems.push("pending connect ended more than 1 s after the restore".into());
            }
        }
        None => problems.push("the pending connect did not end".into()),
    }
}

/// One `tick` line from `guest/init.c`.
struct Tick {
    n: u64,
    mono_ms: u64,
    ops: [u64; 4],
    fails: u64,
    /// TCP echo ok, reset, timeout; vsock ok, ended; idle ended; download
    /// KiB, ended; DHCP renewals acked, timed out; pending connects ended
    /// (`spike_net`).
    net: Option<[u64; 11]>,
}

impl Tick {
    fn parse(line: &str) -> Option<Self> {
        let f: Vec<&str> = line.split_whitespace().collect();
        if !matches!(f.len(), 13 | 30) || f[0] != "tick" || f[2] != "mono_ms" || f[6] != "ops" {
            return None;
        }
        let n = |i: usize| f[i].parse::<u64>().ok();
        let net = if f.len() == 30 {
            if (f[13], f[17], f[20], f[22], f[25], f[28])
                != ("net", "vsock", "idle", "down", "dhcp", "pend")
            {
                return None;
            }
            Some([
                n(14)?,
                n(15)?,
                n(16)?,
                n(18)?,
                n(19)?,
                n(21)?,
                n(23)?,
                n(24)?,
                n(26)?,
                n(27)?,
                n(29)?,
            ])
        } else {
            None
        };
        Some(Self {
            n: n(1)?,
            mono_ms: n(3)?,
            ops: [n(7)?, n(8)?, n(9)?, n(10)?],
            fails: n(12)?,
            net,
        })
    }
}

/// The host TCP servers on loopback; the guest reaches them through the
/// gateway address.
struct Servers {
    echo: Server,
    idle: Server,
    stream: Server,
    stall: Stall,
}

impl Servers {
    fn serve([echo, idle, stream, stall]: [u16; 4]) -> Result<Self> {
        Ok(Self {
            echo: Server::serve(echo, Behavior::Echo)?,
            idle: Server::serve(idle, Behavior::Idle)?,
            stream: Server::serve(stream, Behavior::Stream)?,
            stall: Stall::serve(stall)?,
        })
    }

    fn ports(&self) -> [u16; 4] {
        [
            self.echo.port,
            self.idle.port,
            self.stream.port,
            self.stall.port,
        ]
    }
}

/// A listener whose one-slot backlog the probe fills itself, so the kernel
/// drops every further SYN: a connect to it stays pending until it times
/// out.
struct Stall {
    port: u16,
    _listener: TcpListener,
    _queued: Vec<TcpStream>,
}

impl Stall {
    fn serve(port: u16) -> Result<Self> {
        // SAFETY: plain socket calls on a descriptor this function owns;
        // `addr` outlives the bind.
        let listener = unsafe {
            let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
            if fd < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            let listener = TcpListener::from_raw_fd(fd);
            let one: libc::c_int = 1;
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_REUSEADDR,
                (&raw const one).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
            let addr = libc::sockaddr_in {
                sin_len: std::mem::size_of::<libc::sockaddr_in>() as u8,
                sin_family: libc::AF_INET as libc::sa_family_t,
                sin_port: port.to_be(),
                sin_addr: libc::in_addr {
                    s_addr: u32::from(std::net::Ipv4Addr::LOCALHOST).to_be(),
                },
                sin_zero: [0; 8],
            };
            if libc::bind(
                fd,
                (&raw const addr).cast(),
                std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            ) != 0
                || libc::listen(fd, 1) != 0
            {
                return Err(std::io::Error::last_os_error().into());
            }
            listener
        };
        let addr = listener.local_addr()?;
        let mut queued = Vec::new();
        while let Ok(conn) = TcpStream::connect_timeout(&addr, Duration::from_millis(300)) {
            queued.push(conn);
            if queued.len() > 16 {
                return Err("the stall listener's backlog never filled".into());
            }
        }
        Ok(Self {
            port: addr.port(),
            _listener: listener,
            _queued: queued,
        })
    }
}

/// Writes lines into the guest's console through the debug-console socket
/// and waits for the guest to echo them back as `rx <line>`.
struct ConsoleInput(UnixStream);

impl ConsoleInput {
    fn path() -> PathBuf {
        PathBuf::from(format!(
            "/tmp/arcbox-ckpt-console-{}.sock",
            std::process::id()
        ))
    }

    fn connect() -> Result<Self> {
        let stream = UnixStream::connect(Self::path())?;
        // The console mirrors guest output to the socket; drain it so the
        // device never sees a full socket and drops the client.
        let mut drain = stream.try_clone()?;
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(1..) = drain.read(&mut buf) {}
        });
        Ok(Self(stream))
    }

    fn send(&self, console: &Console, what: &str) -> Result<()> {
        let line = format!("{what}-{}", std::process::id());
        let expect = format!("rx {line}");
        // The worker accepts a client only on its next poll, up to 250 ms
        // later; keep sending until the guest has echoed one.
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            (&self.0).write_all(format!("{line}\n").as_bytes())?;
            if console
                .wait_for(|l| l == expect, Duration::from_millis(300))
                .is_ok()
            {
                return Ok(());
            }
        }
        Err(format!("the guest did not echo {line:?}").into())
    }
}

/// Connects to the guest's holding vsock server and reads its greeting. A
/// connection the guest refuses reads EOF.
fn hold_vsock(vmm: &Arc<Mutex<Vmm>>) -> Result<UnixStream> {
    let fd = vmm.lock().unwrap().connect_vsock(VSOCK_HOLD_PORT)?;
    // SAFETY: `connect_vsock` hands over a fresh socket fd.
    let mut s = unsafe { UnixStream::from_raw_fd(fd) };
    s.set_read_timeout(Some(Duration::from_secs(3)))?;
    let mut greeting = [0u8; 1];
    match s.read(&mut greeting) {
        Ok(1) if greeting == *b"h" => Ok(s),
        Ok(0) => Err("refused (EOF)".into()),
        Ok(_) => Err("bad greeting".into()),
        Err(e) => Err(e.into()),
    }
}

/// Polls `done` every 10 ms until it holds or `timeout` passes.
fn wait_until(timeout: Duration, mut done: impl FnMut() -> bool) -> std::result::Result<(), ()> {
    let deadline = Instant::now() + timeout;
    while !done() {
        if Instant::now() > deadline {
            return Err(());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Behavior {
    /// Echoes what it reads.
    Echo,
    /// Reads until EOF and never writes.
    Idle,
    /// Writes an endless little-endian u64 counter from 0.
    Stream,
}

struct Server {
    port: u16,
    first_conn: Arc<OnceLock<Instant>>,
}

impl Server {
    fn serve(port: u16, behavior: Behavior) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port))?;
        let port = listener.local_addr()?.port();
        let first_conn = Arc::new(OnceLock::new());
        let first = Arc::clone(&first_conn);
        std::thread::spawn(move || {
            for mut conn in listener.incoming().flatten() {
                let _ = first.set(Instant::now());
                std::thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    match behavior {
                        Behavior::Echo => {
                            while let Ok(n @ 1..) = conn.read(&mut buf) {
                                if conn.write_all(&buf[..n]).is_err() {
                                    break;
                                }
                            }
                        }
                        Behavior::Idle => while let Ok(1..) = conn.read(&mut buf) {},
                        Behavior::Stream => {
                            for word in (0u64..).step_by(buf.len() / 8) {
                                for (i, chunk) in buf.as_chunks_mut::<8>().0.iter_mut().enumerate()
                                {
                                    *chunk = (word + i as u64).to_le_bytes();
                                }
                                if conn.write_all(&buf).is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
            }
        });
        Ok(Self { port, first_conn })
    }
}

/// Keeps one host-to-guest vsock connection busy with 8-byte echoes,
/// reconnecting whenever it ends.
struct VsockDriver {
    stop: Arc<AtomicBool>,
    echoes: Arc<AtomicU64>,
    first_echo: Arc<OnceLock<Instant>>,
}

impl VsockDriver {
    fn start(vmm: &Arc<Mutex<Vmm>>) -> Self {
        let d = Self {
            stop: Arc::default(),
            echoes: Arc::default(),
            first_echo: Arc::new(OnceLock::new()),
        };
        let (vmm, stop, echoes, first) = (
            Arc::clone(vmm),
            Arc::clone(&d.stop),
            Arc::clone(&d.echoes),
            Arc::clone(&d.first_echo),
        );
        std::thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let Ok(fd) = vmm.lock().unwrap().connect_vsock(VSOCK_PORT) else {
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                };
                // SAFETY: `connect_vsock` hands over a fresh socket fd.
                let mut s = unsafe { UnixStream::from_raw_fd(fd) };
                let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                for seq in 1u64.. {
                    let mut back = [0u8; 8];
                    if stop.load(Ordering::Acquire)
                        || s.write_all(&seq.to_le_bytes()).is_err()
                        || s.read_exact(&mut back).is_err()
                        || u64::from_le_bytes(back) != seq
                    {
                        break;
                    }
                    let _ = first.set(Instant::now());
                    echoes.fetch_add(1, Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(10));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        d
    }
}

/// Collects the guest's hvc0 lines (the `guest_console` tracing target)
/// and echoes them.
#[derive(Clone, Default)]
struct Console(Arc<Mutex<Vec<(Instant, String)>>>);

impl Console {
    fn install() -> Self {
        let console = Self::default();
        tracing_subscriber::registry()
            .with(console.clone())
            .with(
                tracing_subscriber::fmt::layer().with_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| "warn".into()),
                ),
            )
            .init();
        console
    }

    fn lines(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|(_, l)| l.clone())
            .collect()
    }

    fn last(&self, f: impl Fn(&str) -> bool) -> Option<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(_, l)| f(l))
            .map(|(_, l)| l.clone())
    }

    /// The first matching line and when it arrived.
    fn first(&self, f: impl Fn(&str) -> bool) -> Option<(Instant, String)> {
        self.0.lock().unwrap().iter().find(|(_, l)| f(l)).cloned()
    }

    fn wait_for(&self, f: impl Fn(&str) -> bool, timeout: Duration) -> Result<String> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(l) = self.last(&f) {
                return Ok(l);
            }
            if Instant::now() > deadline {
                return Err("timed out waiting for guest output".into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Console {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        if event.metadata().target() != "guest_console" {
            return;
        }
        struct Message(String);
        impl Visit for Message {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
            }
        }
        let mut m = Message(String::new());
        event.record(&mut m);
        println!("  guest| {}", m.0);
        self.0.lock().unwrap().push((Instant::now(), m.0));
    }
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).map(PathBuf::from)
}

/// The kernel of the newest boot-asset version in `~/.arcbox/boot`.
fn default_kernel() -> Result<PathBuf> {
    let boot = env_path("HOME").ok_or("HOME unset")?.join(".arcbox/boot");
    let mut versions: Vec<PathBuf> = fs::read_dir(&boot)?
        .filter_map(|e| e.ok().map(|e| e.path().join("kernel")))
        .filter(|p| p.exists())
        .collect();
    versions.sort();
    versions
        .pop()
        .ok_or_else(|| format!("no kernel under {}", boot.display()).into())
}

/// `clonefile(2)`: an APFS copy-on-write clone.
fn clone(src: &Path, dst: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let s = std::ffi::CString::new(src.as_os_str().as_bytes())?;
    let d = std::ffi::CString::new(dst.as_os_str().as_bytes())?;
    // SAFETY: both are valid NUL-terminated paths.
    if unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), 0) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}
