//! `arcbox-hv-vmm`: the per-VM Hypervisor.framework process that
//! [`arcbox_hv_driver::HvDriver`] spawns.
//!
//! ```text
//! arcbox-hv-vmm --socket <runtime dir>/vmm.sock --id <vm id> [--detect-proxy]
//! ```
//!
//! It logs to stderr (the driver points that at `<runtime dir>/vmm.log`)
//! with `RUST_LOG` as the filter, `info` by default. The binary must be
//! signed with the `com.apple.security.hypervisor` entitlement.

#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    use std::process::ExitCode;

    use arcbox_hv_driver::serve::{self, console};
    use tracing_subscriber::filter::{EnvFilter, Targets};
    use tracing_subscriber::prelude::*;

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let console_targets = console::TARGETS.iter().fold(Targets::new(), |t, target| {
        t.with_target(*target, tracing::Level::INFO)
    });
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_ansi(false)
                .with_filter(filter),
        )
        .with(console::ConsoleLayer.with_filter(console_targets))
        .init();

    let args = match parse(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(e) => {
            eprintln!("arcbox-hv-vmm: {e}");
            return ExitCode::from(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("hv-vmm")
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("arcbox-hv-vmm: runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    match serve::run(args, &runtime) {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(e) => {
            tracing::error!("arcbox-hv-vmm: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "macos")]
fn parse(mut argv: impl Iterator<Item = String>) -> Result<arcbox_hv_driver::serve::Args, String> {
    let mut socket = None;
    let mut id = None;
    let mut detect_proxy = false;
    let mut default_egress_policy = arcbox_hv_driver::EgressPolicy::sandbox_restricted();
    while let Some(flag) = argv.next() {
        match flag.as_str() {
            "--socket" => socket = argv.next().map(std::path::PathBuf::from),
            "--id" => {
                let value = argv.next().ok_or("--id needs a value")?;
                id = Some(arcbox_vm_driver::VmId::new(value).map_err(|e| e.to_string())?);
            }
            "--detect-proxy" => detect_proxy = true,
            "--egress-policy" => {
                let value = argv.next().ok_or("--egress-policy needs a value")?;
                default_egress_policy = arcbox_hv_driver::EgressPolicy::parse_cli(&value)?;
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(arcbox_hv_driver::serve::Args {
        socket: socket.ok_or("--socket is required")?,
        id: id.ok_or("--id is required")?,
        detect_proxy,
        default_egress_policy,
    })
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("arcbox-hv-vmm runs on macOS only");
    std::process::exit(1);
}
