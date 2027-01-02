//! Raw FFI declarations for Apple Hypervisor.framework (ARM64).
//!
//! These bindings correspond to the C headers shipped with Xcode:
//! `<Hypervisor/hv.h>`, `<Hypervisor/hv_vcpu.h>`, `<Hypervisor/hv_gic.h>`.
//!
//! All functions are `unsafe` — callers are responsible for upholding the
//! framework's threading and alignment invariants.

#![allow(non_camel_case_types, dead_code)]

use std::ffi::c_void;

// ---------------------------------------------------------------------------
// Scalar type aliases
// ---------------------------------------------------------------------------

pub type hv_return_t = i32;
pub type hv_vcpu_t = u64;
pub type hv_vcpu_exit_t = *const HvVcpuExitInfo;
pub type hv_ipa_t = u64;
pub type hv_memory_flags_t = u64;
pub type hv_allocate_flags_t = u64;

/// Default flags for [`hv_vm_allocate`] (`<Hypervisor/hv_vm_allocate.h>`).
pub const HV_ALLOCATE_DEFAULT: hv_allocate_flags_t = 0;

// ---------------------------------------------------------------------------
// Memory permission flags
// ---------------------------------------------------------------------------

pub const HV_MEMORY_READ: u64 = 1 << 0;
pub const HV_MEMORY_WRITE: u64 = 1 << 1;
pub const HV_MEMORY_EXEC: u64 = 1 << 2;

// ---------------------------------------------------------------------------
// Exit reasons
// ---------------------------------------------------------------------------

pub const HV_EXIT_REASON_CANCELED: u32 = 0;
pub const HV_EXIT_REASON_EXCEPTION: u32 = 1;
pub const HV_EXIT_REASON_VTIMER_ACTIVATED: u32 = 2;
pub const HV_EXIT_REASON_UNKNOWN: u32 = 3;

// ---------------------------------------------------------------------------
// ARM64 general-purpose registers (hv_reg_t)
// ---------------------------------------------------------------------------

pub const HV_REG_X0: u32 = 0;
pub const HV_REG_X1: u32 = 1;
pub const HV_REG_X2: u32 = 2;
pub const HV_REG_X3: u32 = 3;
pub const HV_REG_X4: u32 = 4;
pub const HV_REG_X5: u32 = 5;
pub const HV_REG_X6: u32 = 6;
pub const HV_REG_X7: u32 = 7;
pub const HV_REG_X8: u32 = 8;
pub const HV_REG_X9: u32 = 9;
pub const HV_REG_X10: u32 = 10;
pub const HV_REG_X11: u32 = 11;
pub const HV_REG_X12: u32 = 12;
pub const HV_REG_X13: u32 = 13;
pub const HV_REG_X14: u32 = 14;
pub const HV_REG_X15: u32 = 15;
pub const HV_REG_X16: u32 = 16;
pub const HV_REG_X17: u32 = 17;
pub const HV_REG_X18: u32 = 18;
pub const HV_REG_X19: u32 = 19;
pub const HV_REG_X20: u32 = 20;
pub const HV_REG_X21: u32 = 21;
pub const HV_REG_X22: u32 = 22;
pub const HV_REG_X23: u32 = 23;
pub const HV_REG_X24: u32 = 24;
pub const HV_REG_X25: u32 = 25;
pub const HV_REG_X26: u32 = 26;
pub const HV_REG_X27: u32 = 27;
pub const HV_REG_X28: u32 = 28;
pub const HV_REG_X29: u32 = 29;
pub const HV_REG_X30: u32 = 30;
pub const HV_REG_PC: u32 = 31;
pub const HV_REG_FPCR: u32 = 32;
pub const HV_REG_FPSR: u32 = 33;
pub const HV_REG_CPSR: u32 = 34;

// ---------------------------------------------------------------------------
// ARM64 system registers (hv_sys_reg_t)
//
// Encoding: (op0 << 14) | (op1 << 11) | (crn << 7) | (crm << 3) | op2
// ---------------------------------------------------------------------------

pub const HV_SYS_REG_MPIDR_EL1: u16 = 0xc005;
pub const HV_SYS_REG_SCTLR_EL1: u16 = 0xc080;
pub const HV_SYS_REG_TTBR0_EL1: u16 = 0xc100;
pub const HV_SYS_REG_TTBR1_EL1: u16 = 0xc101;
pub const HV_SYS_REG_TCR_EL1: u16 = 0xc102;
pub const HV_SYS_REG_MAIR_EL1: u16 = 0xc510;
pub const HV_SYS_REG_VBAR_EL1: u16 = 0xc600;
pub const HV_SYS_REG_SP_EL1: u16 = 0xe208;
pub const HV_SYS_REG_SPSR_EL1: u16 = 0xc200;
pub const HV_SYS_REG_ELR_EL1: u16 = 0xc201;

// ---------------------------------------------------------------------------
// Interrupt types for hv_vcpu_set_pending_interrupt
// ---------------------------------------------------------------------------

pub const HV_INTERRUPT_TYPE_IRQ: u32 = 0;
pub const HV_INTERRUPT_TYPE_FIQ: u32 = 1;

// ---------------------------------------------------------------------------
// Exit info structures
// ---------------------------------------------------------------------------

/// Describes the exception that triggered a VM exit.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HvVcpuExitException {
    pub syndrome: u64,
    pub virtual_address: u64,
    pub physical_address: u64,
}

/// Top-level exit information returned for each vCPU run.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HvVcpuExitInfo {
    pub reason: u32,
    pub exception: HvVcpuExitException,
}

// ---------------------------------------------------------------------------
// Framework functions
// ---------------------------------------------------------------------------

#[link(name = "Hypervisor", kind = "framework")]
unsafe extern "C" {
    // VM lifecycle
    pub fn hv_vm_create(config: *mut c_void) -> hv_return_t;
    pub fn hv_vm_destroy() -> hv_return_t;

    // Guest physical memory management
    pub fn hv_vm_allocate(
        uvap: *mut *mut c_void,
        size: usize,
        flags: hv_allocate_flags_t,
    ) -> hv_return_t;
    pub fn hv_vm_deallocate(uva: *mut c_void, size: usize) -> hv_return_t;
    pub fn hv_vm_map(
        addr: *mut u8,
        ipa: hv_ipa_t,
        size: usize,
        flags: hv_memory_flags_t,
    ) -> hv_return_t;
    pub fn hv_vm_unmap(ipa: hv_ipa_t, size: usize) -> hv_return_t;
    pub fn hv_vm_protect(ipa: hv_ipa_t, size: usize, flags: hv_memory_flags_t) -> hv_return_t;

    // vCPU lifecycle
    pub fn hv_vcpu_create(
        vcpu: *mut hv_vcpu_t,
        exit: *mut hv_vcpu_exit_t,
        config: *mut c_void,
    ) -> hv_return_t;
    pub fn hv_vcpu_destroy(vcpu: hv_vcpu_t) -> hv_return_t;

    // vCPU execution
    pub fn hv_vcpu_run(vcpu: hv_vcpu_t) -> hv_return_t;
    pub fn hv_vcpus_exit(vcpus: *const hv_vcpu_t, count: u32) -> hv_return_t;

    // vCPU register access
    pub fn hv_vcpu_get_reg(vcpu: hv_vcpu_t, reg: u32, value: *mut u64) -> hv_return_t;
    pub fn hv_vcpu_set_reg(vcpu: hv_vcpu_t, reg: u32, value: u64) -> hv_return_t;
    pub fn hv_vcpu_get_sys_reg(vcpu: hv_vcpu_t, reg: u16, value: *mut u64) -> hv_return_t;
    pub fn hv_vcpu_set_sys_reg(vcpu: hv_vcpu_t, reg: u16, value: u64) -> hv_return_t;

    // vCPU interrupt / timer control
    pub fn hv_vcpu_set_pending_interrupt(
        vcpu: hv_vcpu_t,
        int_type: u32,
        pending: bool,
    ) -> hv_return_t;
    pub fn hv_vcpu_set_vtimer_mask(vcpu: hv_vcpu_t, masked: bool) -> hv_return_t;
    pub fn hv_vcpu_get_vtimer_mask(vcpu: hv_vcpu_t, masked: *mut bool) -> hv_return_t;
    /// `CNTVCT_EL0 = mach_absolute_time() - vtimer_offset`.
    pub fn hv_vcpu_get_vtimer_offset(vcpu: hv_vcpu_t, offset: *mut u64) -> hv_return_t;
    pub fn hv_vcpu_set_vtimer_offset(vcpu: hv_vcpu_t, offset: u64) -> hv_return_t;

    // SIMD & FP registers Q0–Q31 (`hv_simd_fp_reg_t` is the register index).
    // The setter takes the vector by value in `v0`, which Rust cannot
    // declare in an FFI signature; call it through `hv_vcpu_set_simd_fp_reg`.
    pub fn hv_vcpu_get_simd_fp_reg(vcpu: hv_vcpu_t, reg: u32, value: *mut [u8; 16]) -> hv_return_t;
    #[link_name = "hv_vcpu_set_simd_fp_reg"]
    fn hv_vcpu_set_simd_fp_reg_raw();

    // VM configuration (macOS 13+)
    pub fn hv_vm_config_create() -> *mut c_void;
    pub fn hv_vm_config_get_ipa_size(config: *mut c_void, ipa_size: *mut u32) -> hv_return_t;
    pub fn hv_vm_config_set_ipa_size(config: *mut c_void, ipa_size: u32) -> hv_return_t;

    // vCPU configuration
    pub fn hv_vcpu_config_create() -> *mut c_void;
    pub fn hv_vcpu_config_get_feature_reg(
        config: *mut c_void,
        feature_reg: u16,
        value: *mut u64,
    ) -> hv_return_t;
    pub fn hv_vcpu_get_exec_time(vcpu: hv_vcpu_t, time: *mut u64) -> hv_return_t;

    // vCPU debug traps
    pub fn hv_vcpu_set_trap_debug_exceptions(vcpu: hv_vcpu_t, enable: bool) -> hv_return_t;
    pub fn hv_vcpu_set_trap_debug_reg_accesses(vcpu: hv_vcpu_t, enable: bool) -> hv_return_t;

}

// ---------------------------------------------------------------------------
// Stage-2 (IPA) granule, macOS 26+
// ---------------------------------------------------------------------------

/// `hv_ipa_granule_t`: a 4 KiB stage-2 translation granule.
pub const HV_IPA_GRANULE_4KB: u32 = 0;
/// `hv_ipa_granule_t`: a 16 KiB stage-2 translation granule.
pub const HV_IPA_GRANULE_16KB: u32 = 1;

/// `hv_vm_config_set_ipa_granule(config, granule)`.
pub type hv_vm_config_set_ipa_granule_fn =
    unsafe extern "C" fn(config: *mut c_void, granule: u32) -> hv_return_t;
/// `hv_vm_config_get_ipa_granule(config, &granule)`.
pub type hv_vm_config_get_ipa_granule_fn =
    unsafe extern "C" fn(config: *mut c_void, granule: *mut u32) -> hv_return_t;

/// Looks up `hv_vm_config_set_ipa_granule` and `hv_vm_config_get_ipa_granule`.
///
/// Both exist only on macOS 26 and later, so linking them directly would stop
/// the binary from loading on older systems. Returns `None` there, where the
/// framework always uses its default granule.
pub fn ipa_granule_fns() -> Option<(
    hv_vm_config_set_ipa_granule_fn,
    hv_vm_config_get_ipa_granule_fn,
)> {
    // SAFETY: `dlsym` with `RTLD_DEFAULT` and NUL-terminated names only reads
    // the loaded images' symbol tables. Hypervisor.framework is linked above,
    // so its exports are visible.
    let (set, get) = unsafe {
        (
            libc::dlsym(libc::RTLD_DEFAULT, c"hv_vm_config_set_ipa_granule".as_ptr()),
            libc::dlsym(libc::RTLD_DEFAULT, c"hv_vm_config_get_ipa_granule".as_ptr()),
        )
    };
    if set.is_null() || get.is_null() {
        return None;
    }
    // SAFETY: both symbols are the framework functions declared in
    // `<Hypervisor/hv_vm_config.h>` with exactly these signatures.
    unsafe {
        Some((
            std::mem::transmute::<*mut c_void, hv_vm_config_set_ipa_granule_fn>(set),
            std::mem::transmute::<*mut c_void, hv_vm_config_get_ipa_granule_fn>(get),
        ))
    }
}

/// `hv_vcpu_set_simd_fp_reg(vcpu, reg, value)`, with the 128-bit `value`
/// passed in `v0` as the C ABI requires for `hv_simd_fp_uchar16_t`.
///
/// # Safety
///
/// Same contract as the framework call: `vcpu` must be a live vCPU owned by
/// the calling thread.
pub unsafe fn hv_vcpu_set_simd_fp_reg(vcpu: hv_vcpu_t, reg: u32, value: &[u8; 16]) -> hv_return_t {
    let ret: u64;
    // SAFETY: loads 16 readable bytes into q0 and calls the framework with
    // the AAPCS64 argument registers it expects (x0 = vcpu, w1 = reg,
    // v0 = value); `clobber_abi("C")` covers every register the callee and
    // the `bl` may change.
    unsafe {
        core::arch::asm!(
            "ldr q0, [{value}]",
            "bl {f}",
            value = in(reg) value.as_ptr(),
            f = sym hv_vcpu_set_simd_fp_reg_raw,
            inlateout("x0") vcpu => ret,
            in("x1") u64::from(reg),
            clobber_abi("C"),
        );
    }
    // `hv_return_t` is a 32-bit value returned in w0.
    (ret as u32).cast_signed()
}

// GICv3 APIs (macOS 15+). Gated behind the `gic` cargo feature because
// they require a macOS 15+ SDK to link. Without the feature, the rest
// of the crate (VM, vCPU, memory, exit parsing) compiles on macOS 11+.
//
// Xcode 26 SDK changed the GIC API: the VMM now explicitly sets
// distributor/redistributor base addresses via a config object instead
// of the framework choosing them.
#[cfg(feature = "gic")]
#[link(name = "Hypervisor", kind = "framework")]
unsafe extern "C" {
    // --- Config-based creation (Xcode 26 / macOS 15+) ---
    pub fn hv_gic_config_create() -> *mut c_void; // Returns os_object (hv_gic_config_t)
    pub fn hv_gic_config_set_distributor_base(
        config: *mut c_void,
        distributor_base: u64,
    ) -> hv_return_t;
    pub fn hv_gic_config_set_redistributor_base(
        config: *mut c_void,
        redistributor_base: u64,
    ) -> hv_return_t;

    pub fn hv_gic_create(config: *mut c_void) -> hv_return_t;
    pub fn hv_gic_reset() -> hv_return_t;
    pub fn hv_gic_set_spi(intid: u32, level: bool) -> hv_return_t;

    // --- Size / alignment queries ---
    pub fn hv_gic_get_distributor_size(size: *mut usize) -> hv_return_t;
    pub fn hv_gic_get_distributor_base_alignment(alignment: *mut usize) -> hv_return_t;
    pub fn hv_gic_get_redistributor_base(vcpu: hv_vcpu_t, addr: *mut u64) -> hv_return_t;
    pub fn hv_gic_get_redistributor_region_size(size: *mut usize) -> hv_return_t;
    pub fn hv_gic_get_redistributor_size(size: *mut usize) -> hv_return_t;
    pub fn hv_gic_get_msi_region_size(size: *mut usize) -> hv_return_t;
    pub fn hv_gic_get_msi_region_base_alignment(alignment: *mut usize) -> hv_return_t;
    pub fn hv_gic_get_spi_interrupt_range(base: *mut u32, count: *mut u32) -> hv_return_t;

    // --- State save/restore ---
    /// Snapshot of the distributor and redistributors, excluding the
    /// per-vCPU ICC registers. Every vCPU must be outside `hv_vcpu_run`.
    /// Release with `os_release`.
    pub fn hv_gic_state_create() -> *mut c_void;
    pub fn hv_gic_state_get_size(state: *mut c_void, size: *mut usize) -> hv_return_t;
    pub fn hv_gic_state_get_data(state: *mut c_void, data: *mut c_void) -> hv_return_t;
    /// Valid only after the GIC and every vCPU exist and before any vCPU runs.
    pub fn hv_gic_set_state(data: *const c_void, size: usize) -> hv_return_t;
    pub fn hv_gic_get_icc_reg(vcpu: hv_vcpu_t, reg: u16, value: *mut u64) -> hv_return_t;
    pub fn hv_gic_set_icc_reg(vcpu: hv_vcpu_t, reg: u16, value: u64) -> hv_return_t;
}

#[cfg(feature = "gic")]
unsafe extern "C" {
    /// Releases an `os_object` such as an `hv_gic_state_t` (libSystem).
    pub fn os_release(object: *mut c_void);
}
