#![no_std]
#![no_main]

extern crate alloc;

use uefi::allocator::Allocator;

#[global_allocator]
static ALLOCATOR: Allocator = Allocator;

use uefi::CStr16;
use core::panic::PanicInfo;
use core::fmt::Write;
use goblin::elf::header::{header64::Header, EM_X86_64};
use goblin::elf::program_header::program_header64::ProgramHeader;
use goblin::elf::program_header::PT_LOAD;
use uefi::cstr16;
use uefi::prelude::*;
use uefi::Identify;
use uefi::proto::console::gop::{GraphicsOutput, PixelFormat};
use uefi::proto::unsafe_protocol;
use uefi::proto::console::text::{Key, ScanCode};
use uefi::proto::media::file::{File, FileAttribute, FileInfo, FileMode, FileType};
use uefi::proto::media::fs::SimpleFileSystem;
use uefi::table::boot::{AllocateType, EventType, MemoryDescriptor, MemoryType, SearchType, Tpl,
                        OpenProtocolParams, OpenProtocolAttributes};
use uefi::table::cfg::{ACPI_GUID, ACPI2_GUID};
use uefi::table::runtime::ResetType;
use uefi::proto::pi::mp::MpServices;
use core::sync::atomic::{AtomicU32, Ordering};

const MAX_KERNEL_SIZE: usize = 16 * 1024 * 1024;
const READ_CHUNK: usize = 65536;
const SERIAL_COM1: u16 = 0x3f8;
const MAX_MODULES: usize = 8;

// User-visible bootloader release.  The BootInfo/BTIN ABI versions below stay
// unchanged so the existing kernel handoff remains compatible.
pub const WNKA_UBTM_VERSION: &str = "0.0.5v Direct";

// ==================== BootInfo ABI v3 ====================
pub const WNKA_BOOTINFO_MAGIC: u64 = 0x574E4B41424F4F54; // "WNKABOOT"
pub const WNKA_BOOTINFO_VERSION: u32 = 6; // v6: WnkaBTIN v4 SMP handoff block

pub const FLAG_FB_VALID: u32 = 1 << 0;
pub const FLAG_UBTM_GFX: u32 = 1 << 1;
pub const FLAG_KERNEL_OWNS_VIDEO: u32 = 1 << 2;
pub const FLAG_CMDLINE: u32 = 1 << 3;

unsafe fn serial_out(port: u16, value: u8) {
    core::arch::asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack, preserves_flags));
}

unsafe fn serial_in(port: u16) -> u8 {
    let value: u8;
    core::arch::asm!("in al, dx", in("dx") port, out("al") value, options(nomem, nostack, preserves_flags));
    value
}

// --- NEW IN 0.0.4v: TSC and CPUID ---
unsafe fn read_tsc() -> u64 {
    core::arch::x86_64::_rdtsc()
}

trait AsByteSlice {
    fn as_byte_slice(&self) -> &[u8];
}
impl AsByteSlice for [u32; 4] {
    fn as_byte_slice(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self.as_ptr() as *const u8, 16) }
    }
}

// --- NEW IN 0.0.4v: Reading the CPU brand via an intrinsic ---
unsafe fn get_cpu_brand() -> [u8; 48] {
    let mut brand = [0u8; 48];
    
    // Explicitly give i the usize type to avoid indexing errors
    for i in 0usize..3 {
        let leaf = 0x80000002 + (i as u32);
        
        // A core intrinsic that handles the rbx register correctly itself
        let res = core::arch::x86_64::__cpuid(leaf);
        
        // Compute the base index as usize
        let base = i * 16;
        
        // Copy 4 registers, 4 bytes each, into our array
        brand[base .. base + 4].copy_from_slice(&res.eax.to_ne_bytes());
        brand[base + 4 .. base + 8].copy_from_slice(&res.ebx.to_ne_bytes());
        brand[base + 8 .. base + 12].copy_from_slice(&res.ecx.to_ne_bytes());
        brand[base + 12 .. base + 16].copy_from_slice(&res.edx.to_ne_bytes());
    }
    
    brand
}
// -------------------------------------

fn init_debug_serial(enabled: bool) {
    if !enabled { return; }
    unsafe {
        serial_out(SERIAL_COM1 + 1, 0x00);
        serial_out(SERIAL_COM1 + 3, 0x80);
        serial_out(SERIAL_COM1, 0x03);
        serial_out(SERIAL_COM1 + 1, 0x00);
        serial_out(SERIAL_COM1 + 3, 0x03);
        serial_out(SERIAL_COM1 + 2, 0xc7);
        serial_out(SERIAL_COM1 + 4, 0x0b);
    }
}

fn debug_log(enabled: bool, message: &str) {
    if !enabled { return; }
    for byte in message.bytes() {
        unsafe {
            let mut ready = false;
            for _ in 0..100_000 {
                if serial_in(SERIAL_COM1 + 5) & 0x20 != 0 {
                    ready = true;
                    break;
                }
            }
            if !ready { return; }
            serial_out(SERIAL_COM1, byte);
        }
    }
}

#[repr(C)]
pub struct FramebufferInfo {
    pub base_address: u64,
    pub width: u64,
    pub height: u64,
    pub pixels_per_scan_line: u64,
    pub pixel_format: u32,
    pub _pad: u32,
}

#[repr(C)]
pub struct ModuleInfo {
    pub address: u64,
    pub size: u64,
    pub name_ptr: *const u8,
    pub name_len: usize,
    pub kind: u32,
    pub flags: u32,
}

// --- NEW STRUCTURES FOR v3 ---
#[repr(C)]
pub struct CpuHardwareInfo {
    pub vendor: [u8; 16],
    pub brand: [u8; 48],
    pub features: u64,
    pub total_ram_mb: u64,
}

#[repr(C)]
pub struct BootStats {
    pub tsc_start: u64,
    pub tsc_end: u64,
    pub boot_device_type: u8,
    pub _pad: [u8; 3],
}

// UEFI EDID Active protocol (EFI 2.x, EDID 1.3+).
// GUID: bd8c1056-9f36-3157-a8a6-33437f798b90
#[repr(C)]
#[unsafe_protocol("bd8c1056-9f36-3157-a8a6-33437f798b90")]
struct EdidActiveProtocol {
    size_of_edid: u32,
    edid: *const u8,
}

// Reads up to 256 bytes of EDID from the active UEFI EDID protocol.  Returns
// the number of bytes copied (0 when the firmware does not expose the protocol
// or the reported size is implausible).
fn read_edid(st: &mut uefi::table::SystemTable<uefi::table::Boot>, out: &mut [u8; 256]) -> usize {
    let bt = st.boot_services();
    let handle = match bt.get_handle_for_protocol::<EdidActiveProtocol>() {
        Ok(h) => h,
        Err(_) => return 0,
    };
    let proto = match bt.open_protocol_exclusive::<EdidActiveProtocol>(handle) {
        Ok(p) => p,
        Err(_) => return 0,
    };
    let size = proto.size_of_edid as usize;
    if size < 128 || size > out.len() || proto.edid.is_null() {
        return 0;
    }
    unsafe {
        core::ptr::copy_nonoverlapping(proto.edid, out.as_mut_ptr(), size);
    }
    size
}

// Collects CPU information through UEFI PI MP Services, allocates WnkaBTIN v4
// with per-AP stacks in EfiLoaderData, and parks every AP in long mode before
// ExitBootServices.  Returns the physical address and byte size of the block.
fn setup_smp(
    bt: &uefi::table::boot::BootServices,
    cfg: &BootConfig,
    debug: bool,
) -> Option<(u64, u64)> {
    if !cfg.smp_enabled {
        debug_log(debug, "[ubtm] SMP disabled by boot.cfg\n");
        return None;
    }
    let handle = match bt.get_handle_for_protocol::<MpServices>() {
        Ok(h) => h,
        Err(_) => {
            debug_log(debug, "[ubtm] MP Services not present; single-core\n");
            return None;
        }
    };
    let mp = match bt.open_protocol_exclusive::<MpServices>(handle) {
        Ok(p) => p,
        Err(_) => {
            debug_log(debug, "[ubtm] cannot open MP Services; single-core\n");
            return None;
        }
    };
    let counts = match mp.get_number_of_processors() {
        Ok(c) => c,
        Err(_) => return None,
    };
    let total = counts.total.min(WNKA_MAX_CPUS);
    let enabled = counts.enabled.min(total);
    if total < 2 || enabled < 2 {
        debug_log(debug, "[ubtm] fewer than two enabled CPUs; single-core\n");
        return None;
    }

    let mut bsp_num = 0usize;
    let mut bsp_apic_id = 0u32;
    for n in 0..enabled {
        if let Ok(pi) = mp.get_processor_info(n) {
            if pi.is_bsp() {
                bsp_num = n;
                bsp_apic_id = pi.processor_id as u32;
                break;
            }
        }
    }

    // Stacks live at `index * WNKA_AP_STACK_BYTES` for index 1..MAX_CPUS-1,
    // so reserve the full slot range, not just the APs found on this boot.
    let pages = 1 + WNKA_MAX_CPUS * (WNKA_AP_STACK_BYTES / 4096);
    let phys = match bt.allocate_pages(AllocateType::AnyPages, MemoryType::LOADER_DATA, pages) {
        Ok(addr) => addr,
        Err(_) => {
            debug_log(debug, "[ubtm] failed to allocate WnkaBTIN v4\n");
            return None;
        }
    };
    let block_size = pages * 4096;
    unsafe { core::ptr::write_bytes(phys as *mut u8, 0, block_size); }

    let btin = phys as *mut WnkaBtInfo;
    let cpus = (phys + core::mem::size_of::<WnkaBtInfo>() as u64) as *mut WnkaCpuInfo;
    let ctx = (phys + 1024) as *mut ApParkingContext;

    // Index 0 is the BSP; it never runs the parking procedure.
    let mut index = 1usize;
    unsafe {
        (*cpus.add(0)).lapic_id = bsp_apic_id;
        (*cpus.add(0)).acpi_id = bsp_apic_id;
        (*cpus.add(0)).is_bsp = 1;

        for n in 0..enabled {
            if n == bsp_num || index >= WNKA_MAX_CPUS { continue; }
            if let Ok(pi) = mp.get_processor_info(n) {
                if !pi.is_enabled() { continue; }
                let id = pi.processor_id as u32;
                let stack = phys + (index as u64) * (WNKA_AP_STACK_BYTES as u64);
                let info = cpus.add(index);
                (*info).lapic_id = id;
                (*info).acpi_id = id;
                (*info).is_bsp = 0;
                (*info).temp_stack_top = stack + WNKA_AP_STACK_BYTES as u64;
                index += 1;
            }
        }

        (*ctx).next_slot = 0;
        (*ctx).ap_count = (index - 1) as u32;
        (*ctx).cpu_infos = cpus;

        (*btin).magic = WNKA_BTIN_MAGIC;
        (*btin).version = WNKA_BTIN_VERSION;
        (*btin).size = core::mem::size_of::<WnkaBtInfo>() as u32;
        (*btin).smp_enabled = if index > 1 { 1 } else { 0 };
        (*btin).cpu_count = index as u32;
        (*btin).bsp_lapic_id = bsp_apic_id;
        (*btin).cpus_addr = cpus as u64;
    }

    if index < 2 {
        debug_log(debug, "[ubtm] no usable APs; single-core\n");
        return Some((phys, block_size as u64));
    }

    // Non-blocking start with an EFI_EVENT before ExitBootServices.  The
    // parking procedure intentionally never returns, so the event is never
    // signalled; it exists only to select MP Services' nonblocking path.
    let event = match unsafe {
        bt.create_event(EventType::empty(), Tpl::APPLICATION, None, None)
    } {
        Ok(e) => e,
        Err(_) => {
            unsafe { (*btin).smp_enabled = 0; (*btin).cpu_count = 1; }
            return Some((phys, block_size as u64));
        }
    };
    if mp.startup_all_aps(
        false,
        ap_parking_procedure,
        ctx as *mut core::ffi::c_void,
        Some(event),
        None,
    ).is_err() {
        debug_log(debug, "[ubtm] StartupAllAPs failed; single-core\n");
        unsafe { (*btin).smp_enabled = 0; (*btin).cpu_count = 1; }
        return Some((phys, block_size as u64));
    }

    debug_log(debug, "[ubtm] WnkaBTIN v4: APs parked in 64-bit long mode\r\n");

    Some((phys, block_size as u64))
}

#[repr(C)]
pub struct BootInfo {
    pub magic: u64,
    pub version: u32,
    pub flags: u32,
    pub framebuffer: FramebufferInfo,
    pub memory_map: *const u8,
    pub memory_map_size: usize,
    pub descriptor_size: usize,
    pub rsdp: u64,
    pub boot_services: *const core::ffi::c_void,
    pub modules: *const ModuleInfo,
    pub module_count: usize,
    pub cmdline: *const u8,
    pub cmdline_len: usize,
    pub monitor_hz: u32,
    pub _reserved: u32,
    // v3 fields
    pub cpu_hw: *const CpuHardwareInfo,
    pub stats: *const BootStats,
    pub initrd_addr: u64,
    pub initrd_size: u64,
    // v4: optional installer archive.
    pub initrd2_addr: u64,
    pub initrd2_size: u64,
    // v5: SMBIOS entry point (physical, 0 when not reported) and EDID blob.
    pub smbios_entry: u64,
    pub smbios_len: u64,
    pub edid_size: u32,
    pub edid: [u8; 256],
    // v6: WnkaBTIN v4 SMP handoff (physical address and total byte size).
    pub btin_addr: u64,
    pub btin_size: u64,
}

// ==================== WnkaBTIN v4 ABI ====================
// Mirror of kernel/include/boot/btin.h.  Keep offsets and sizes in sync.
pub const WNKA_BTIN_MAGIC: u64 = 0x344E4954424B4E57; // "WNKBTIN4"
pub const WNKA_BTIN_VERSION: u32 = 4;
const WNKA_MAX_CPUS: usize = 8;
const WNKA_AP_STACK_BYTES: usize = 16 * 1024;

#[repr(C)]
pub struct WnkaCpuInfo {
    pub lapic_id: u32,
    pub acpi_id: u32,
    pub is_bsp: u8,
    pub reserved0: [u8; 3],
    pub ready: u32,
    pub temp_stack_top: u64,
    pub kernel_cr3: u64,
    pub goto_address: u64,
    pub kernel_stack_top: u64,
    pub kernel_context: u64,
    pub reserved1: u64,
}

#[repr(C)]
pub struct WnkaBtInfo {
    pub magic: u64,
    pub version: u32,
    pub size: u32,
    pub smp_enabled: u8,
    pub reserved0: [u8; 3],
    pub cpu_count: u32,
    pub bsp_lapic_id: u32,
    pub reserved1: u32,
    pub cpus_addr: u64,
    pub reserved2: u64,
}

// Compile-time ABI parity with kernel/include/boot/btin.h.  A mismatch here
// corrupts the handoff silently, so catch it before the image is built.
const _: () = assert!(core::mem::size_of::<WnkaCpuInfo>() == 64);
const _: () = assert!(core::mem::offset_of!(WnkaCpuInfo, temp_stack_top) == 16);
const _: () = assert!(core::mem::offset_of!(WnkaCpuInfo, kernel_cr3) == 24);
const _: () = assert!(core::mem::offset_of!(WnkaCpuInfo, goto_address) == 32);
const _: () = assert!(core::mem::offset_of!(WnkaCpuInfo, kernel_stack_top) == 40);
const _: () = assert!(core::mem::size_of::<WnkaBtInfo>() == 48);
const _: () = assert!(core::mem::offset_of!(WnkaBtInfo, cpu_count) == 20);
const _: () = assert!(core::mem::offset_of!(WnkaBtInfo, cpus_addr) == 32);

// Argument handed to every AP's EFI_AP_PROCEDURE.  APs claim a unique slot
// with an atomic increment, then park on that CPU's descriptor.
#[repr(C)]
struct ApParkingContext {
    next_slot: u32,
    ap_count: u32,
    cpu_infos: *mut WnkaCpuInfo,
    _reserved: u64,
}

type KernelEntryPoint = extern "sysv64" fn(boot_info: *const BootInfo) -> !;

// EDK2's MpInitLib registers its own ExitBootServices notification that wakes
// every AP with INIT-SIPI-SIPI and moves it into the firmware's OS handoff loop.
// EBS notifications are dispatched in reverse registration order, so the last
// event created here runs first.  Entering the kernel directly from that
// callback leaves the APs in our long-mode parking loop: the firmware callback
// never gets a chance to reset them.
#[repr(C)]
struct KernelHandoff {
    entry: usize,
    boot_info: *const BootInfo,
}

static mut KERNEL_HANDOFF: KernelHandoff = KernelHandoff {
    entry: 0,
    boot_info: core::ptr::null(),
};

unsafe extern "efiapi" fn enter_kernel_on_ebs(
    _event: uefi::Event,
    _context: Option<core::ptr::NonNull<core::ffi::c_void>>,
) {
    let handoff = &*core::ptr::addr_of!(KERNEL_HANDOFF);
    if handoff.entry == 0 || handoff.boot_info.is_null() {
        return;
    }
    let entry: KernelEntryPoint = core::mem::transmute(handoff.entry);
    entry(handoff.boot_info);
}

// AP parking routine.  Called by UEFI MP Services in long mode with the
// firmware's identity mapping still active.  After `cli` it switches to its
// EfiLoaderData stack and polls goto_address.  Once the kernel publishes CR3
// and the entry point, it loads the kernel PML4 and jumps with RDI = CpuInfo.
extern "efiapi" fn ap_parking_procedure(arg: *mut core::ffi::c_void) {
    let ctx = arg as *mut ApParkingContext;
    unsafe {
        let counter = &*(core::ptr::addr_of!((*ctx).next_slot) as *const AtomicU32);
        let slot = counter.fetch_add(1, Ordering::SeqCst) as usize;
        let info = (*ctx).cpu_infos.add(slot + 1);
        let stack = (*info).temp_stack_top;
        core::arch::asm!(
            "cli",
            "mov rsp, {stack}",
            "2:",
            "pause",             // yield the timeslice while parked
            "cmp qword ptr [rdi + 32], 0",
            "je 2b",             // park until the kernel releases this AP
            "pause",
            "mov rax, [rdi + 24]", // kernel_cr3
            "mov cr3, rax",
            "mov rax, [rdi + 32]", // goto_address
            "jmp rax",
            stack = in(reg) stack,
            in("rdi") info,
            options(noreturn)
        );
    }
}

#[derive(Copy, Clone, PartialEq)]
enum EntryAction {
    LoadKernel, Submenu, Reboot, Shutdown, Back,
    HardwareInfo, BootConfig, PayloadStatus, MemoryMap, ResetScreen,
}

#[derive(Copy, Clone)]
struct BootEntry<'a> {
    name: &'a str,
    filename: &'a str,
    is_autorun: bool,
    action: EntryAction,
}

fn to_utf16(s: &str, buf: &mut [u16]) -> usize {
    let mut len = 0;
    for b in s.bytes() {
        if len >= buf.len() - 1 { break; }
        buf[len] = b as u16;
        len += 1;
    }
    buf[len] = 0;
    len
}

fn parse_bool(v: &str) -> bool {
    v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes")
        || v.eq_ignore_ascii_case("on") || v == "1"
}

fn validate_elf_header(kernel_buffer_addr: u64, kernel_size: usize, header: &Header) -> Result<(), &'static str> {
    if &header.e_ident[0..4] != b"\x7fELF" { return Err("Invalid ELF magic"); }
    if header.e_ident[4] != 2 { return Err("Unsupported ELF class: expected ELF64"); }
    if header.e_ident[5] != 1 { return Err("Unsupported ELF encoding: expected little-endian"); }
    if header.e_machine != EM_X86_64 { return Err("Unsupported ELF machine type: expected x86_64"); }
    if header.e_entry == 0 { return Err("ELF entry point is null"); }
    if header.e_phoff == 0 || header.e_phnum == 0 { return Err("ELF has no program headers"); }

    let phdr_size = header.e_phentsize as usize;
    if phdr_size < core::mem::size_of::<ProgramHeader>() {
        return Err("ELF program header size is too small");
    }

    let kernel_size_u64 = kernel_size as u64;
    let phdr_table_end = header
        .e_phoff
        .checked_add((header.e_phnum as u64).saturating_mul(header.e_phentsize as u64))
        .ok_or("Program header table overflow")?;
    if phdr_table_end > kernel_size_u64 {
        return Err("Program header table extends past end of kernel image");
    }

    let phdr_offset = header.e_phoff as usize;
    let phdr_count = header.e_phnum as usize;
    for i in 0..phdr_count {
        let phdr_ptr = (kernel_buffer_addr as usize + phdr_offset + i * phdr_size) as *const ProgramHeader;
        let phdr = unsafe { core::ptr::read_unaligned(phdr_ptr) };
        if phdr.p_type != PT_LOAD { continue; }
        if phdr.p_offset as u64 > kernel_size_u64 {
            return Err("ELF load segment offset exceeds kernel size");
        }
        let segment_end = phdr.p_offset.checked_add(phdr.p_filesz)
            .ok_or("ELF segment file size overflow")?;
        if segment_end > kernel_size_u64 {
            return Err("ELF load segment extends past end of kernel image");
        }
        if phdr.p_filesz > phdr.p_memsz { return Err("ELF segment filesz > memsz"); }
        if phdr.p_paddr == 0 { return Err("ELF load segment has invalid physical address"); }
        if phdr.p_memsz == 0 { return Err("ELF load segment has zero memory size"); }
    }
    Ok(())
}

fn checksum_is_zero(bytes: &[u8]) -> bool {
    bytes.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)) == 0
}

unsafe fn validate_rsdp(address: u64) -> Option<u8> {
    if address == 0 { return None; }
    let rsdp = address as *const u8;
    let signature = unsafe { core::slice::from_raw_parts(rsdp, 8) };
    if signature != b"RSD PTR " { return None; }
    let legacy = unsafe { core::slice::from_raw_parts(rsdp, 20) };
    if !checksum_is_zero(legacy) { return None; }
    let revision = unsafe { *rsdp.add(15) };
    if revision < 2 { return Some(1); }
    let length = unsafe { core::ptr::read_unaligned(rsdp.add(20).cast::<u32>()) } as usize;
    if !(36..=4096).contains(&length) { return None; }
    let extended = unsafe { core::slice::from_raw_parts(rsdp, length) };
    checksum_is_zero(extended).then_some(2)
}

fn find_rsdp(config_tables: &[uefi::table::cfg::ConfigTableEntry]) -> (u64, u8) {
    let mut legacy_rsdp = (0, 0);
    for entry in config_tables {
        let address = entry.address as u64;
        if entry.guid == ACPI2_GUID {
            if let Some(revision) = unsafe { validate_rsdp(address) } {
                return (address, revision);
            }
        } else if entry.guid == ACPI_GUID && legacy_rsdp.0 == 0 {
            if let Some(revision) = unsafe { validate_rsdp(address) } {
                legacy_rsdp = (address, revision);
            }
        }
    }
    legacy_rsdp
}

fn halt_with_error(system_table: &mut SystemTable<Boot>, msg: &str) -> ! {
    let _ = writeln!(system_table.stdout(), "");
    let _ = writeln!(system_table.stdout(), "[ERROR] {}", msg);
    let _ = writeln!(system_table.stdout(), "");
    let _ = writeln!(system_table.stdout(), "System halted.");
    loop { system_table.boot_services().stall(1_000_000); }
}

fn show_load_error(system_table: &mut SystemTable<Boot>, filename: &str, reason: &str) {
    let _ = writeln!(system_table.stdout(), "");
    let _ = writeln!(system_table.stdout(), "[ERROR] Could not boot {}", filename);
    let _ = writeln!(system_table.stdout(), "        {}", reason);
    let _ = writeln!(system_table.stdout(), "Press any key to return to the boot menu...");
    let _ = system_table.stdin().reset(false);
    loop {
        if let Ok(Some(_)) = system_table.stdin().read_key() { break; }
        system_table.boot_services().stall(10_000);
    }
}

fn read_boot_config(bt: &uefi::table::boot::BootServices, cfg_buffer: &mut [u8]) -> usize {
    let fs_handles = match bt.locate_handle_buffer(SearchType::ByProtocol(&SimpleFileSystem::GUID)) {
        Ok(handles) => handles,
        Err(_) => return 0,
    };
    for &handle in fs_handles.iter() {
        if let Ok(mut fs) = bt.open_protocol_exclusive::<SimpleFileSystem>(handle) {
            if let Ok(mut root_dir) = fs.open_volume() {
                if let Ok(file) = root_dir.open(cstr16!("boot.cfg"), FileMode::Read, FileAttribute::empty()) {
                    if let Ok(FileType::Regular(mut reg)) = file.into_type() {
                        if let Ok(len) = reg.read(cfg_buffer) {
                            if len > 0 { return len; }
                        }
                    }
                }
            }
        }
    }
    0
}

fn detect_payloads(bt: &uefi::table::boot::BootServices) -> (bool, bool, bool) {
    let fs_handles = match bt.locate_handle_buffer(SearchType::ByProtocol(&SimpleFileSystem::GUID)) {
        Ok(handles) => handles,
        Err(_) => return (false, false, false),
    };
    let mut has_unknown_os = false;
    let mut has_kernel = false;
    let mut has_pe = false;
    for &handle in fs_handles.iter() {
        let Ok(mut fs) = bt.open_protocol_exclusive::<SimpleFileSystem>(handle) else { continue; };
        let Ok(mut root_dir) = fs.open_volume() else { continue; };
        has_unknown_os |= root_dir.open(cstr16!("kernel.elf"), FileMode::Read, FileAttribute::empty()).is_ok();
        has_kernel |= root_dir.open(cstr16!("wok.elf"), FileMode::Read, FileAttribute::empty()).is_ok();
        has_pe |= root_dir.open(cstr16!("wnka_pe.elf"), FileMode::Read, FileAttribute::empty()).is_ok();
        if has_unknown_os && has_kernel && has_pe { break; }
    }
    (has_unknown_os, has_kernel, has_pe)
}

fn payload_exists(bt: &uefi::table::boot::BootServices, filename: &str) -> bool {
    let mut path_buffer = [0u16; 64];
    let path_len = to_utf16(filename, &mut path_buffer);
    let Ok(path) = CStr16::from_u16_with_nul(&path_buffer[..=path_len]) else { return false; };
    let Ok(fs_handles) = bt.locate_handle_buffer(SearchType::ByProtocol(&SimpleFileSystem::GUID)) else { return false; };
    for &handle in fs_handles.iter() {
        let Ok(mut fs) = bt.open_protocol_exclusive::<SimpleFileSystem>(handle) else { continue; };
        let Ok(mut root_dir) = fs.open_volume() else { continue; };
        if let Ok(file) = root_dir.open(path, FileMode::Read, FileAttribute::empty()) {
            if matches!(file.into_type(), Ok(FileType::Regular(_))) { return true; }
        }
    }
    false
}

fn show_boot_config(system_table: &mut SystemTable<Boot>, cfg_buffer: &[u8], cfg_len: usize) {
    let _ = system_table.stdout().clear();
    let _ = writeln!(system_table.stdout(), "========================================");
    let _ = writeln!(system_table.stdout(), "            Boot Configuration");
    let _ = writeln!(system_table.stdout(), "========================================");
    let _ = writeln!(system_table.stdout(), "");
    if cfg_len == 0 {
        let _ = writeln!(system_table.stdout(), "No boot.cfg found.");
    } else {
        let text = core::str::from_utf8(&cfg_buffer[..cfg_len]).unwrap_or("<invalid UTF-8>");
        for line in text.lines() {
            let _ = writeln!(system_table.stdout(), "{}", line);
        }
    }
    let _ = writeln!(system_table.stdout(), "");
    let _ = writeln!(system_table.stdout(), "Press any key to return...");
    let _ = system_table.stdin().reset(false);
    loop {
        if let Ok(Some(_)) = system_table.stdin().read_key() { break; }
        system_table.boot_services().stall(10_000);
    }
}

#[derive(Clone, Copy)]
struct BootConfig<'a> {
    timeout: Option<isize>,
    resolution: Option<(usize, usize)>,
    screen_auto: bool,
    default_entry: Option<&'a str>,
    no_exit_boot_services: bool,
    debug: bool,
    safe_mode: bool,
    module_names: [&'a str; MAX_MODULES],
    module_count: usize,
    cmdline: Option<&'a str>,
    initrd: Option<&'a str>,
    initrd2: Option<&'a str>,
    ubtm_gop_gfx: bool,
    kernel_own_video: bool,
    monitor_hz: u32,
    smp_enabled: bool,
}

fn is_no_exit_boot_services_key(key: &str) -> bool {
    key.eq_ignore_ascii_case("no_exit_boot_servise")
        || key.eq_ignore_ascii_case("no_exit_boot_service")
        || key.eq_ignore_ascii_case("no_exit_boot_services")
        || key.eq_ignore_ascii_case("no_boot_service_exit")
        || key.eq_ignore_ascii_case("no_boot_services_exit")
        || key.eq_ignore_ascii_case("nobootserviseexit")
        || key.eq_ignore_ascii_case("skip_exit_boot_services")
}

fn parse_boot_config(cfg_bytes: &[u8]) -> BootConfig<'_> {
    let mut config = BootConfig {
        timeout: Some(15),
        resolution: None,
        screen_auto: false,
        default_entry: None,
        no_exit_boot_services: false,
        debug: false,
        safe_mode: false,
        module_names: [""; MAX_MODULES],
        module_count: 0,
        cmdline: None,
        initrd: None,
        initrd2: None,
        ubtm_gop_gfx: false,
        kernel_own_video: false,
        monitor_hz: 0,
        smp_enabled: true,
    };
    let Ok(text) = core::str::from_utf8(cfg_bytes) else { return config; };

    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') { continue; }
        if is_no_exit_boot_services_key(line) {
            config.no_exit_boot_services = true;
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue; };
        let key = key.trim();
        let value = value.trim();

        if key.eq_ignore_ascii_case("time") || key.eq_ignore_ascii_case("timeout") {
            if value.eq_ignore_ascii_case("off") || value.eq_ignore_ascii_case("none") {
                config.timeout = None;
            } else if let Ok(seconds) = value.parse::<isize>() {
                config.timeout = if seconds > 0 { Some(seconds) } else { None };
            }
        } else if key.eq_ignore_ascii_case("screen") {
            if value.eq_ignore_ascii_case("auto") {
                config.resolution = None;
                config.screen_auto = true;
            } else if let Some((width, height)) = value.split_once('x').or_else(|| value.split_once('X')) {
                if let (Ok(width), Ok(height)) = (width.trim().parse::<usize>(), height.trim().parse::<usize>()) {
                    if width > 0 && height > 0 {
                        config.resolution = Some((width, height));
                        config.screen_auto = false;
                    }
                }
            }
        } else if key.eq_ignore_ascii_case("default") && !value.is_empty() {
            config.default_entry = Some(value);
        } else if key.eq_ignore_ascii_case("debug") || key.eq_ignore_ascii_case("debug_output") {
            config.debug = parse_bool(value);
        } else if key.eq_ignore_ascii_case("safe_mode") {
            config.safe_mode = parse_bool(value);
        } else if key.eq_ignore_ascii_case("module") {
            if config.module_count < MAX_MODULES && !value.is_empty() {
                config.module_names[config.module_count] = value;
                config.module_count += 1;
            }
        } else if key.eq_ignore_ascii_case("cmdline") {
            if !value.is_empty() { config.cmdline = Some(value); }
        } else if key.eq_ignore_ascii_case("initrd") {
            if value.eq_ignore_ascii_case("none") || value.eq_ignore_ascii_case("off")
                || value.eq_ignore_ascii_case("no") || value == "0"
            {
                config.initrd = None;
            } else if !value.is_empty() {
                config.initrd = Some(value);
            }
        } else if key.eq_ignore_ascii_case("initrd2")
            || key.eq_ignore_ascii_case("initrd_installer")
            || key.eq_ignore_ascii_case("initrd_extra")
        {
            if value.eq_ignore_ascii_case("none") || value.eq_ignore_ascii_case("off")
                || value.eq_ignore_ascii_case("no") || value == "0"
            {
                config.initrd2 = None;
            } else if !value.is_empty() {
                config.initrd2 = Some(value);
            }
        } else if key.eq_ignore_ascii_case("ubtm_gop_gfx") || key.eq_ignore_ascii_case("gfx_menu") {
            config.ubtm_gop_gfx = parse_bool(value);
        } else if key.eq_ignore_ascii_case("kernel_not_gop_gfx")
            || key.eq_ignore_ascii_case("kernel_own_video")
            || key.eq_ignore_ascii_case("headless")
        {
            config.kernel_own_video = parse_bool(value);
        } else if key.eq_ignore_ascii_case("monitor_hz") {
            if let Ok(hz) = value.parse::<u32>() {
                if (24..=240).contains(&hz) { config.monitor_hz = hz; }
            }
        } else if key.eq_ignore_ascii_case("smp") {
            config.smp_enabled = parse_bool(value);
        } else if is_no_exit_boot_services_key(key) {
            if parse_bool(value) { config.no_exit_boot_services = true; }
            else if value.eq_ignore_ascii_case("false") || value.eq_ignore_ascii_case("no")
                || value.eq_ignore_ascii_case("off") || value == "0"
            { config.no_exit_boot_services = false; }
        }
    }
    config
}

fn show_payload_status(system_table: &mut SystemTable<Boot>, has_unknown_os: bool, has_kernel: bool, has_pe: bool) {
    let _ = system_table.stdout().clear();
    let _ = writeln!(system_table.stdout(), "========================================");
    let _ = writeln!(system_table.stdout(), "             Payload Status");
    let _ = writeln!(system_table.stdout(), "========================================");
    let _ = writeln!(system_table.stdout(), "");
    let _ = writeln!(system_table.stdout(), " Unknown OS payload : {}", if has_unknown_os { "FOUND" } else { "MISSING" });
    let _ = writeln!(system_table.stdout(), " Wnka kernel        : {}", if has_kernel { "FOUND" } else { "MISSING" });
    let _ = writeln!(system_table.stdout(), " PE image           : {}", if has_pe { "FOUND" } else { "MISSING" });
    let _ = writeln!(system_table.stdout(), "");
    let _ = writeln!(system_table.stdout(), "Press any key to return...");
    let _ = system_table.stdin().reset(false);
    loop {
        if let Ok(Some(_)) = system_table.stdin().read_key() { break; }
        system_table.boot_services().stall(10_000);
    }
}

fn show_memory_map(system_table: &mut SystemTable<Boot>) {
    let _ = system_table.stdout().clear();
    let _ = writeln!(system_table.stdout(), "========================================");
    let _ = writeln!(system_table.stdout(), "              Memory Map");
    let _ = writeln!(system_table.stdout(), "========================================");
    let _ = writeln!(system_table.stdout(), "");
    let mmap_sizes = system_table.boot_services().memory_map_size();
    let desc_size = mmap_sizes.entry_size;
    let buf_size = mmap_sizes.map_size + 8 * desc_size;
    let pages = (buf_size + 4095) / 4096;
    if let Ok(addr) = system_table.boot_services().allocate_pages(AllocateType::AnyPages, MemoryType::LOADER_DATA, pages) {
        let slice = unsafe { core::slice::from_raw_parts_mut(addr as *mut u8, buf_size) };
        if let Ok(mmap) = system_table.boot_services().memory_map(slice) {
            let _ = writeln!(system_table.stdout(), " Map entries : {}", mmap.entries().count());
            let _ = writeln!(system_table.stdout(), " Entry size  : {} bytes", desc_size);
            let _ = writeln!(system_table.stdout(), "");
            let mut idx = 0usize;
            for desc in mmap.entries() {
                let _ = writeln!(system_table.stdout(), " [{:02}] type={} pages={} phys=0x{:x}", idx, desc.ty.0, desc.page_count, desc.phys_start);
                idx += 1;
                if idx >= 16 { break; }
            }
        } else {
            let _ = writeln!(system_table.stdout(), "Failed to read memory map.");
        }
    } else {
        let _ = writeln!(system_table.stdout(), "Unable to allocate temporary map buffer.");
    }
    let _ = writeln!(system_table.stdout(), "");
    let _ = writeln!(system_table.stdout(), "Press any key to return...");
    let _ = system_table.stdin().reset(false);
    loop {
        if let Ok(Some(_)) = system_table.stdin().read_key() { break; }
        system_table.boot_services().stall(10_000);
    }
}

fn show_hardware_info(system_table: &mut SystemTable<Boot>, rsdp_addr: u64) {
    let _ = system_table.stdout().clear();
    let _ = writeln!(system_table.stdout(), "========================================");
    let _ = writeln!(system_table.stdout(), "         Hardware Information");
    let _ = writeln!(system_table.stdout(), "========================================");
    let _ = writeln!(system_table.stdout(), "");
    let mut gop_found = false;
    let mut gop_w: u64 = 0;
    let mut gop_h: u64 = 0;
    let mut gop_stride: u64 = 0;
    let mut gop_fb: u64 = 0;
    {
        if let Ok(gop_handle) = system_table.boot_services().get_handle_for_protocol::<GraphicsOutput>() {
            let params = OpenProtocolParams {
                handle: gop_handle,
                agent: system_table.boot_services().image_handle(),
                controller: None,
            };
            if let Ok(mut gop) = unsafe {
                system_table.boot_services().open_protocol::<GraphicsOutput>(params, OpenProtocolAttributes::GetProtocol)
            } {
                let info = gop.current_mode_info();
                let (w, h) = info.resolution();
                let stride = info.stride();
                let fb = gop.frame_buffer().as_mut_ptr() as u64;
                gop_w = w as u64; gop_h = h as u64; gop_stride = stride as u64; gop_fb = fb;
                gop_found = true;
            }
        }
    }
    if gop_found {
        let _ = writeln!(system_table.stdout(), " [Graphics]");
        let _ = writeln!(system_table.stdout(), "   Resolution : {}x{}", gop_w, gop_h);
        let _ = writeln!(system_table.stdout(), "   Stride     : {}", gop_stride);
        let _ = writeln!(system_table.stdout(), "   Framebuffer: 0x{:x}", gop_fb);
    } else {
        let _ = writeln!(system_table.stdout(), " [Graphics] GOP not available");
    }
    let _ = writeln!(system_table.stdout(), "");
    let _ = writeln!(system_table.stdout(), " [ACPI]");
    if rsdp_addr != 0 {
        let _ = writeln!(system_table.stdout(), "   RSDP       : 0x{:x}", rsdp_addr);
    } else {
        let _ = writeln!(system_table.stdout(), "   RSDP       : not found");
    }
    let _ = writeln!(system_table.stdout(), "");
    let _ = writeln!(system_table.stdout(), " [UEFI]");
    let cfg_count = system_table.config_table().len();
    let _ = writeln!(system_table.stdout(), "   Config tables: {}", cfg_count);
    let _ = writeln!(system_table.stdout(), "   Boot services: active");
    let _ = writeln!(system_table.stdout(), "");
    let _ = writeln!(system_table.stdout(), " [Memory]");
    let mmap_sizes = system_table.boot_services().memory_map_size();
    let _ = writeln!(system_table.stdout(), "   Map size   : {} bytes", mmap_sizes.map_size);
    let _ = writeln!(system_table.stdout(), "   Entry size : {} bytes", mmap_sizes.entry_size);
    let desc_size = mmap_sizes.entry_size;
    let buf_size = mmap_sizes.map_size + 8 * desc_size;
    let pages = (buf_size + 4095) / 4096;
    let mut total_mb: u64 = 0;
    let mut usable_mb: u64 = 0;
    let mut mem_ok = false;
    if let Ok(addr) = system_table.boot_services().allocate_pages(AllocateType::AnyPages, MemoryType::LOADER_DATA, pages) {
        let slice = unsafe { core::slice::from_raw_parts_mut(addr as *mut u8, buf_size) };
        if let Ok(mmap) = system_table.boot_services().memory_map(slice) {
            let mut total_pages: u64 = 0;
            let mut usable_pages: u64 = 0;
            for desc in mmap.entries() {
                total_pages += desc.page_count;
                if desc.ty.0 == 7 { usable_pages += desc.page_count; }
            }
            total_mb = (total_pages * 4) / 1024;
            usable_mb = (usable_pages * 4) / 1024;
            mem_ok = true;
        }
    }
    if mem_ok {
        let _ = writeln!(system_table.stdout(), "   Total      : ~{} MB", total_mb);
        let _ = writeln!(system_table.stdout(), "   Usable     : ~{} MB", usable_mb);
    } else {
        let _ = writeln!(system_table.stdout(), "   Failed to read memory map");
    }
    let _ = writeln!(system_table.stdout(), "");
    let _ = writeln!(system_table.stdout(), "Press any key to return...");
    let _ = system_table.stdin().reset(false);
    loop {
        if let Ok(Some(_)) = system_table.stdin().read_key() { break; }
        system_table.boot_services().stall(10_000);
    }
}

#[entry]
fn main(_image_handle: Handle, mut system_table: SystemTable<Boot>) -> Status {
    // --- NEW IN 0.0.4v: boot time measurement ---
    let tsc_start = unsafe { read_tsc() };

    if uefi::helpers::init(&mut system_table).is_err() {
        let _ = writeln!(system_table.stdout(), "Failed to initialize utilities");
        loop { system_table.boot_services().stall(1_000_000); }
    }
    let _ = system_table.stdout().clear();
    let _ = system_table.boot_services().set_watchdog_timer(0, 0x10000, None);
    let _ = writeln!(system_table.stdout(), "========================================");
    let _ = writeln!(system_table.stdout(), "WnkaUBTM {}", WNKA_UBTM_VERSION);

    let mut fb_info = FramebufferInfo {
        base_address: 0, width: 0, height: 0,
        pixels_per_scan_line: 0, pixel_format: 2, _pad: 0,
    };
    let (rsdp_addr, acpi_kind) = find_rsdp(system_table.config_table());
    let (has_unknown_os, has_kernel, has_pe) = {
        let bt = system_table.boot_services();
        detect_payloads(bt)
    };
    let mut cfg_buffer = [0u8; 2048];
    let cfg_len = {
        let bt = system_table.boot_services();
        read_boot_config(bt, &mut cfg_buffer)
    };
    let boot_config = parse_boot_config(&cfg_buffer[..cfg_len]);
    init_debug_serial(boot_config.debug);
    debug_log(boot_config.debug, "[BOOT] WnkaUBTM ");
    debug_log(boot_config.debug, WNKA_UBTM_VERSION);
    debug_log(boot_config.debug, " starting\r\n");
    if rsdp_addr != 0 {
        debug_log(boot_config.debug, "[ACPI] RSDP signature and checksum valid before menu\r\n");
    } else {
        debug_log(boot_config.debug, "[ACPI] no valid RSDP found\r\n");
    }
    if cfg_len == 0 {
        let _ = writeln!(system_table.stdout(), "[INFO] boot.cfg not found; using defaults.");
    }

    let mut boot_attempt_failed = false;
    let (mut kernel_buffer_addr, kernel_size, entry_point_addr, phdr_offset, phdr_size, phdr_count) = 'boot_attempt: loop {
        let mut parsed_timeout = if boot_config.safe_mode || boot_attempt_failed { None } else { boot_config.timeout };
        let parsed_res = if boot_config.safe_mode { None } else { boot_config.resolution };
        let mut main_entries: [BootEntry; 10] = [BootEntry {
            name: "", filename: "", is_autorun: false, action: EntryAction::LoadKernel,
        }; 10];
        let mut main_count = 0;
        let mut entry_available = [false; 9];

        if cfg_len > 0 {
            if let Ok(cfg_str) = core::str::from_utf8(&cfg_buffer[..cfg_len]) {
                for line in cfg_str.lines() {
                    let line = line.trim();
                    if line.is_empty() || line.starts_with('#') { continue; }
                    if let Some((name, value)) = line.split_once('=') {
                        let name = name.trim();
                        let filename = value.trim();
                        let is_setting = name.eq_ignore_ascii_case("time")
                            || name.eq_ignore_ascii_case("timeout")
                            || name.eq_ignore_ascii_case("screen")
                            || name.eq_ignore_ascii_case("default")
                            || is_no_exit_boot_services_key(name)
                            || name.eq_ignore_ascii_case("debug")
                            || name.eq_ignore_ascii_case("debug_output")
                            || name.eq_ignore_ascii_case("safe_mode")
                            || name.eq_ignore_ascii_case("text_mode")
                            || name.eq_ignore_ascii_case("force_text_mode")
                            || name.eq_ignore_ascii_case("module")
                            || name.eq_ignore_ascii_case("cmdline")
                            || name.eq_ignore_ascii_case("initrd")
                            || name.eq_ignore_ascii_case("initrd2")
                            || name.eq_ignore_ascii_case("initrd_installer")
                            || name.eq_ignore_ascii_case("initrd_extra")
                            || name.eq_ignore_ascii_case("ubtm_gop_gfx")
                            || name.eq_ignore_ascii_case("gfx_menu")
                            || name.eq_ignore_ascii_case("kernel_not_gop_gfx")
                            || name.eq_ignore_ascii_case("kernel_own_video")
                            || name.eq_ignore_ascii_case("headless")
                            || name.eq_ignore_ascii_case("monitor_hz");
                        if !is_setting && !name.is_empty() && !filename.is_empty() && main_count < 9 {
                            main_entries[main_count] = BootEntry { name, filename, is_autorun: false, action: EntryAction::LoadKernel };
                            main_count += 1;
                        }
                        continue;
                    }
                    if is_no_exit_boot_services_key(line) { continue; }
                    if main_count < 9 {
                        main_entries[main_count] = BootEntry { name: line, filename: line, is_autorun: false, action: EntryAction::LoadKernel };
                        main_count += 1;
                    }
                }
            }
        }

        if main_count == 0 {
            main_entries[main_count] = BootEntry { name: "WKernelU4X", filename: "kernel.elf", is_autorun: true, action: EntryAction::LoadKernel };
            main_count += 1;
        }
        if main_count == 0 {
            if has_unknown_os {
                main_entries[main_count] = BootEntry { name: "Untitled OS", filename: "kernel.elf", is_autorun: false, action: EntryAction::LoadKernel };
                main_count += 1;
            }
            if has_kernel {
                main_entries[main_count] = BootEntry { name: "WKernelU4X", filename: "wok.elf", is_autorun: false, action: EntryAction::LoadKernel };
                main_count += 1;
            }
            if has_pe {
                main_entries[main_count] = BootEntry { name: "WKernelU4X (Install)", filename: "wnka_pe.elf", is_autorun: false, action: EntryAction::LoadKernel };
                main_count += 1;
            }
        }

        for i in 0..main_count {
            entry_available[i] = {
                let bt = system_table.boot_services();
                payload_exists(bt, main_entries[i].filename)
            };
            debug_log(boot_config.debug, if entry_available[i] { "[CONFIG] entry found: " } else { "[CONFIG] entry missing: " });
            debug_log(boot_config.debug, main_entries[i].filename);
            debug_log(boot_config.debug, "\r\n");
        }
        let payload_count = main_count;
        if main_count < 10 {
            main_entries[main_count] = BootEntry { name: "Advanced Options ->", filename: "", is_autorun: false, action: EntryAction::Submenu };
            main_count += 1;
        }
        if main_count == 0 {
            halt_with_error(&mut system_table, "No bootable payloads found!\n        Make sure boot.cfg exists or\n        kernel.elf / wok.elf / wnka_pe.elf is present.");
        }
        let advanced_entries: [BootEntry; 8] = [
            BootEntry { name: "Boot Config",      filename: "", is_autorun: false, action: EntryAction::BootConfig },
            BootEntry { name: "Payload Status",  filename: "", is_autorun: false, action: EntryAction::PayloadStatus },
            BootEntry { name: "Memory Map",       filename: "", is_autorun: false, action: EntryAction::MemoryMap },
            BootEntry { name: "Hardware Info",    filename: "", is_autorun: false, action: EntryAction::HardwareInfo },
            BootEntry { name: "Reset Screen",     filename: "", is_autorun: false, action: EntryAction::ResetScreen },
            BootEntry { name: "Reboot",           filename: "", is_autorun: false, action: EntryAction::Reboot },
            BootEntry { name: "Shutdown",         filename: "", is_autorun: false, action: EntryAction::Shutdown },
            BootEntry { name: "<- Back",          filename: "", is_autorun: false, action: EntryAction::Back },
        ];
        let advanced_count = 8;
        let mut current_is_main = true;
        let mut selected = 0usize;
        let mut default_entry_found = false;
        for i in 0..payload_count {
            if entry_available[i] { selected = i; break; }
        }
        if let Some(default_entry) = boot_config.default_entry {
            for i in 0..payload_count {
                if entry_available[i] && main_entries[i].name.eq_ignore_ascii_case(default_entry) {
                    selected = i; default_entry_found = true; break;
                }
            }
        }
        if !default_entry_found {
            for i in 0..main_count {
                if i < payload_count && entry_available[i] && main_entries[i].is_autorun {
                    selected = i; break;
                }
            }
        }
        let mut redraw = true;
        let mut timeout = parsed_timeout.unwrap_or(-1);
        let mut ticks = 0;
        let _ = system_table.stdin().reset(false);
        let target_filename: &str;

        'menu_loop: loop {
            let (entries, count) = if current_is_main {
                (&main_entries[..], main_count)
            } else {
                (&advanced_entries[..], advanced_count)
            };
            if redraw {
                let _ = system_table.stdout().clear();
                let _ = writeln!(system_table.stdout(), "========================================");
                if current_is_main {
                    let _ = writeln!(system_table.stdout(), "           WnkaUBTM");
                } else {
                    let _ = writeln!(system_table.stdout(), "       Advanced Options");
                }
                let _ = writeln!(system_table.stdout(), "========================================");
                let _ = writeln!(system_table.stdout(), "");
                for i in 0..count {
                    if i == selected {
                        if current_is_main && i < payload_count && !entry_available[i] {
                            let _ = writeln!(system_table.stdout(), "   -> [ {} ] (MISSING)", entries[i].name);
                        } else {
                            let _ = writeln!(system_table.stdout(), "   -> [ {} ]", entries[i].name);
                        }
                    } else {
                        if current_is_main && i < payload_count && !entry_available[i] {
                            let _ = writeln!(system_table.stdout(), "      [ {} ] (MISSING)", entries[i].name);
                        } else {
                            let _ = writeln!(system_table.stdout(), "      [ {} ]", entries[i].name);
                        }
                    }
                }
                let _ = writeln!(system_table.stdout(), "");
                if current_is_main && selected < payload_count && entry_available[selected] && parsed_timeout.is_some() && timeout > 0 {
                    let _ = writeln!(system_table.stdout(), " Booting automatically in {} seconds...", timeout);
                    let _ = writeln!(system_table.stdout(), " (Press any arrow key to stop timer)");
                } else {
                    let _ = writeln!(system_table.stdout(), " Use UP/DOWN to select, ENTER to confirm.");
                }
                redraw = false;
            }
            let mut key_pressed = false;
            if let Ok(Some(key)) = system_table.stdin().read_key() {
                key_pressed = true;
                parsed_timeout = None;
                match key {
                    Key::Special(ScanCode::UP) => { if selected > 0 { selected -= 1; } }
                    Key::Special(ScanCode::DOWN) => { if selected < count - 1 { selected += 1; } }
                    Key::Printable(c) => {
                        let code = u16::from(c);
                        if code == 13 || code == 10 {
                            let chosen = &entries[selected];
                            match chosen.action {
                                EntryAction::LoadKernel => {
                                    if current_is_main && selected < payload_count && !entry_available[selected] {
                                        debug_log(boot_config.debug, "[ERROR] selected payload is missing\r\n");
                                        show_load_error(&mut system_table, chosen.filename, "File was not found during config validation.");
                                        redraw = true; continue 'menu_loop;
                                    }
                                    debug_log(boot_config.debug, "[BOOT] selected payload: ");
                                    debug_log(boot_config.debug, chosen.filename);
                                    debug_log(boot_config.debug, "\r\n");
                                    target_filename = chosen.filename;
                                    break 'menu_loop;
                                }
                                EntryAction::HardwareInfo => { show_hardware_info(&mut system_table, rsdp_addr); redraw = true; continue 'menu_loop; }
                                EntryAction::BootConfig => { show_boot_config(&mut system_table, &cfg_buffer[..cfg_len], cfg_len); redraw = true; continue 'menu_loop; }
                                EntryAction::PayloadStatus => { show_payload_status(&mut system_table, has_unknown_os, has_kernel, has_pe); redraw = true; continue 'menu_loop; }
                                EntryAction::MemoryMap => { show_memory_map(&mut system_table); redraw = true; continue 'menu_loop; }
                                EntryAction::ResetScreen => { let _ = system_table.stdout().clear(); redraw = true; continue 'menu_loop; }
                                EntryAction::Submenu => { current_is_main = false; selected = 0; redraw = true; continue 'menu_loop; }
                                EntryAction::Back => { current_is_main = true; selected = 0; redraw = true; continue 'menu_loop; }
                                EntryAction::Reboot => {
                                    let _ = writeln!(system_table.stdout(), "\nRebooting...");
                                    system_table.runtime_services().reset(ResetType::COLD, Status::SUCCESS, None);
                                }
                                EntryAction::Shutdown => {
                                    let _ = writeln!(system_table.stdout(), "\nShutting down...");
                                    system_table.runtime_services().reset(ResetType::SHUTDOWN, Status::SUCCESS, None);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            if key_pressed { redraw = true; continue; }
            system_table.boot_services().stall(10_000);
            if current_is_main && selected < payload_count && entry_available[selected] {
                if let Some(t) = parsed_timeout {
                    if t > 0 {
                        ticks += 1;
                        if ticks >= 100 {
                            ticks = 0; timeout -= 1; redraw = true;
                            if timeout <= 0 {
                                let chosen = &main_entries[selected];
                                if chosen.action == EntryAction::LoadKernel {
                                    if selected < payload_count && entry_available[selected] {
                                        target_filename = chosen.filename;
                                        debug_log(boot_config.debug, "[BOOT] timeout selected payload\r\n");
                                        break 'menu_loop;
                                    }
                                    parsed_timeout = None;
                                    debug_log(boot_config.debug, "[ERROR] timeout target missing; staying in menu\r\n");
                                    redraw = true;
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut available_res = [(0usize, 0usize); 32];
        let mut res_count = 0;
        {
            if let Ok(gop_handle) = system_table.boot_services().get_handle_for_protocol::<GraphicsOutput>() {
                let params = OpenProtocolParams { handle: gop_handle, agent: _image_handle, controller: None };
                if let Ok(gop) = unsafe {
                    system_table.boot_services().open_protocol::<GraphicsOutput>(params, OpenProtocolAttributes::GetProtocol)
                } {
                    for mode in gop.modes(system_table.boot_services()) {
                        let info = mode.info();
                        let (w, h) = info.resolution();
                        if w <= 1920 && h <= 1080 && w > 0 && h > 0 {
                            let mut dup = false;
                            for i in 0..res_count {
                                if available_res[i] == (w, h) { dup = true; break; }
                            }
                            if !dup && res_count < 32 {
                                available_res[res_count] = (w, h);
                                res_count += 1;
                            }
                        }
                    }
                }
            }
        }
        for i in 0..res_count {
            for j in (i + 1)..res_count {
                if available_res[j].0 * available_res[j].1 < available_res[i].0 * available_res[i].1 {
                    available_res.swap(i, j);
                }
            }
        }
        let mut res_selected = 0usize;
        if let Some((cfg_w, cfg_h)) = parsed_res {
            for i in 0..res_count {
                if available_res[i].0 == cfg_w && available_res[i].1 == cfg_h {
                    res_selected = i + 1; break;
                }
            }
        }
        if res_selected == 0 && !boot_config.safe_mode && !boot_config.screen_auto && !boot_config.kernel_own_video {
            redraw = true;
            let _ = system_table.stdin().reset(false);
            loop {
                if redraw {
                    let _ = system_table.stdout().clear();
                    let _ = writeln!(system_table.stdout(), "========================================");
                    let _ = writeln!(system_table.stdout(), "       Select Screen Resolution");
                    let _ = writeln!(system_table.stdout(), "========================================");
                    let _ = writeln!(system_table.stdout(), "");
                    if res_selected == 0 {
                        let _ = writeln!(system_table.stdout(), "   -> [ AUTO (Default) ]");
                    } else {
                        let _ = writeln!(system_table.stdout(), "      [ AUTO (Default) ]");
                    }
                    for i in 0..res_count {
                        let (w, h) = available_res[i];
                        if res_selected == i + 1 {
                            let _ = writeln!(system_table.stdout(), "   -> [ {}x{} ]", w, h);
                        } else {
                            let _ = writeln!(system_table.stdout(), "      [ {}x{} ]", w, h);
                        }
                    }
                    let _ = writeln!(system_table.stdout(), "\n Use UP/DOWN to select, ENTER to continue.");
                    redraw = false;
                }
                if let Ok(Some(key)) = system_table.stdin().read_key() {
                    match key {
                        Key::Special(ScanCode::UP) => { if res_selected > 0 { res_selected -= 1; redraw = true; } }
                        Key::Special(ScanCode::DOWN) => { if res_selected < res_count { res_selected += 1; redraw = true; } }
                        Key::Printable(c) => {
                            let code = u16::from(c);
                            if code == 13 || code == 10 { break; }
                        }
                        _ => {}
                    }
                }
                system_table.boot_services().stall(10_000);
            }
        }
        let final_res = if res_selected == 0 { None } else { Some(available_res[res_selected - 1]) };
        if let Some((target_w, target_h)) = final_res {
            if !boot_config.kernel_own_video {
                debug_log(boot_config.debug, "[VIDEO] applying configured GOP mode\r\n");
                if let Ok(gop_handle) = system_table.boot_services().get_handle_for_protocol::<GraphicsOutput>() {
                    let params = OpenProtocolParams { handle: gop_handle, agent: _image_handle, controller: None };
                    if let Ok(mut gop) = unsafe {
                        system_table.boot_services().open_protocol::<GraphicsOutput>(params, OpenProtocolAttributes::GetProtocol)
                    } {
                        for mode in gop.modes(system_table.boot_services()) {
                            let info = mode.info();
                            let (w, h) = info.resolution();
                            if w == target_w && h == target_h {
                                let _ = gop.set_mode(&mode); break;
                            }
                        }
                    }
                }
            }
        }

        let _ = system_table.stdout().clear();
        let _ = writeln!(system_table.stdout(), "Loading {}...", target_filename);
        debug_log(boot_config.debug, "[BOOT] reading payload\r\n");
        let read_result = {
            let bt = system_table.boot_services();
            read_kernel_elf(bt, target_filename)
        };

        let (kernel_buffer_addr, kernel_size);
        match read_result {
            Ok((addr, sz)) => { kernel_buffer_addr = addr; kernel_size = sz; }
            Err(e) => {
                boot_attempt_failed = true;
                debug_log(boot_config.debug, "[ERROR] payload read failed\r\n");
                show_load_error(&mut system_table, target_filename, e);
                continue 'boot_attempt;
            }
        }

        let _ = writeln!(system_table.stdout(), "[WnkaUBTM] Loading {} ({} bytes)", target_filename, kernel_size);
        let _ = writeln!(system_table.stdout(), "-> Parsing ELF64 header...");
        if kernel_size < core::mem::size_of::<Header>() {
            boot_attempt_failed = true;
            let pages = (kernel_size + 4095) / 4096;
            let _ = unsafe { system_table.boot_services().free_pages(kernel_buffer_addr, pages) };
            debug_log(boot_config.debug, "[ERROR] ELF header is truncated\r\n");
            show_load_error(&mut system_table, target_filename, "File is too small to contain an ELF64 header.");
            continue 'boot_attempt;
        }
        let header = unsafe { &*(kernel_buffer_addr as *const Header) };
        if let Err(err) = validate_elf_header(kernel_buffer_addr, kernel_size, header) {
            boot_attempt_failed = true;
            let pages = (kernel_size + 4095) / 4096;
            let _ = unsafe { system_table.boot_services().free_pages(kernel_buffer_addr, pages) };
            debug_log(boot_config.debug, "[ERROR] ELF validation failed\r\n");
            show_load_error(&mut system_table, target_filename, err);
            continue 'boot_attempt;
        }
        let entry_point_addr = header.e_entry;
        let _ = writeln!(system_table.stdout(), "[WnkaUBTM] Entry Point: 0x{:x}", entry_point_addr);
        debug_log(boot_config.debug, "[ELF] header validated\r\n");
        let phdr_offset = header.e_phoff as usize;
        let phdr_size = header.e_phentsize as usize;
        let phdr_count = header.e_phnum as usize;
        break 'boot_attempt (kernel_buffer_addr, kernel_size, entry_point_addr, phdr_offset, phdr_size, phdr_count);
    };

    let image_pages = (kernel_size + 4095) / 4096;
    let mut bounce_attempts = 0usize;
    loop {
        let buf_start = kernel_buffer_addr;
        let buf_end = kernel_buffer_addr + kernel_size as u64;
        let mut overlaps = false;
        for i in 0..phdr_count {
            let phdr_ptr = (kernel_buffer_addr as usize + phdr_offset + i * phdr_size) as *const ProgramHeader;
            let phdr = unsafe { core::ptr::read_unaligned(phdr_ptr) };
            if phdr.p_type != PT_LOAD { continue; }
            let seg_start = phdr.p_paddr;
            let seg_end = seg_start + (((phdr.p_memsz as usize + 4095) / 4096) * 4096) as u64;
            if buf_start < seg_end && seg_start < buf_end { overlaps = true; break; }
        }
        if !overlaps { break; }
        bounce_attempts += 1;
        if bounce_attempts > 8 { halt_with_error(&mut system_table, "Cannot place image buffer outside segment ranges"); }
        debug_log(boot_config.debug, "[ELF] image buffer overlaps a segment, bouncing\r\n");
        let bounce = match system_table.boot_services().allocate_pages(AllocateType::AnyPages, MemoryType::LOADER_DATA, image_pages) {
            Ok(a) => a,
            Err(_) => halt_with_error(&mut system_table, "Bounce buffer allocation failed"),
        };
        unsafe {
            core::ptr::copy_nonoverlapping(kernel_buffer_addr as *const u8, bounce as *mut u8, kernel_size);
            let _ = system_table.boot_services().free_pages(kernel_buffer_addr, image_pages);
        }
        kernel_buffer_addr = bounce;
    }

    for i in 0..phdr_count {
        let phdr_ptr = (kernel_buffer_addr as usize + phdr_offset + i * phdr_size) as *const ProgramHeader;
        let phdr = unsafe { core::ptr::read_unaligned(phdr_ptr) };
        if phdr.p_type != PT_LOAD { continue; }
        if phdr.p_paddr % 4096 != 0 { halt_with_error(&mut system_table, "ELF load segment address is not page-aligned"); }
        let seg_pages = (phdr.p_memsz as usize + 4095) / 4096;
        let phys_addr = phdr.p_paddr;
        if let Err(status) = system_table.boot_services().allocate_pages(AllocateType::Address(phys_addr), MemoryType::LOADER_DATA, seg_pages) {
            let _ = writeln!(system_table.stdout(), "[DEBUG] alloc failed: p_paddr=0x{:x} pages={} status={:?}", phys_addr, seg_pages, status);
            halt_with_error(&mut system_table, "Failed to allocate pages for ELF load segment.\n        Range occupied by firmware: relink kernel elsewhere.");
        }
        unsafe {
            let src = (kernel_buffer_addr as usize + phdr.p_offset as usize) as *const u8;
            let dest = phys_addr as *mut u8;
            core::ptr::copy_nonoverlapping(src, dest, phdr.p_filesz as usize);
            if phdr.p_memsz > phdr.p_filesz {
                core::ptr::write_bytes((phys_addr + phdr.p_filesz) as *mut u8, 0, (phdr.p_memsz - phdr.p_filesz) as usize);
            }
        }
    }

    unsafe { let _ = system_table.boot_services().free_pages(kernel_buffer_addr, image_pages); }
    debug_log(boot_config.debug, "[ELF] segments loaded, image buffer freed\r\n");

    let mut module_count = 0usize;
    let mut modules_ptr: *const ModuleInfo = core::ptr::null();
    let mut cmdline_ptr: *const u8 = core::ptr::null();
    let mut cmdline_len = 0usize;

    if boot_config.module_count > 0 || boot_config.cmdline.is_some() {
        let names_addr = match system_table.boot_services().allocate_pages(AllocateType::AnyPages, MemoryType::LOADER_DATA, 1) {
            Ok(a) => a,
            Err(_) => halt_with_error(&mut system_table, "Failed to allocate module names buffer"),
        };
        let names = unsafe { core::slice::from_raw_parts_mut(names_addr as *mut u8, 4096) };
        let mut name_off = 0usize;

        if boot_config.module_count > 0 {
            let arr_addr = match system_table.boot_services().allocate_pages(AllocateType::AnyPages, MemoryType::LOADER_DATA, 1) {
                Ok(a) => a,
                Err(_) => halt_with_error(&mut system_table, "Failed to allocate module table"),
            };
            let arr = unsafe { core::slice::from_raw_parts_mut(arr_addr as *mut ModuleInfo, MAX_MODULES) };
            for slot in arr.iter_mut() {
                *slot = ModuleInfo { address: 0, size: 0, name_ptr: core::ptr::null(), name_len: 0, kind: 0, flags: 0 };
            }
            for i in 0..boot_config.module_count {
                let mname = boot_config.module_names[i];
                let bt = system_table.boot_services();
                match read_kernel_elf(bt, mname) {
                    Ok((addr, size)) => {
                        let kind = if mname.ends_with(".wpk") { 1 } else if mname.ends_with(".img") { 2 } else { 0 };
                        let nlen = mname.len().min(4096 - name_off - 1);
                        names[name_off..name_off + nlen].copy_from_slice(&mname.as_bytes()[..nlen]);
                        let name_ptr = (names_addr as usize + name_off) as *const u8;
                        name_off += nlen;
                        arr[module_count] = ModuleInfo { address: addr, size: size as u64, name_ptr, name_len: nlen, kind, flags: 0 };
                        module_count += 1;
                        debug_log(boot_config.debug, "[MODULE] loaded: ");
                        debug_log(boot_config.debug, mname);
                        debug_log(boot_config.debug, "\r\n");
                    }
                    Err(e) => {
                        debug_log(boot_config.debug, "[MODULE] skipped: ");
                        debug_log(boot_config.debug, mname);
                        debug_log(boot_config.debug, " (");
                        debug_log(boot_config.debug, e);
                        debug_log(boot_config.debug, ")\r\n");
                    }
                }
            }
            modules_ptr = arr_addr as *const ModuleInfo;
        }

        if let Some(cl) = boot_config.cmdline {
            let clen = cl.len().min(4096 - name_off - 1);
            names[name_off..name_off + clen].copy_from_slice(&cl.as_bytes()[..clen]);
            names[name_off + clen] = 0;
            cmdline_ptr = (names_addr as usize + name_off) as *const u8;
            cmdline_len = clen;
        }
    }

    // Load the optional initrd as a plain file into boot-services memory.  The
    // kernel maps loader data and treats it as reserved, so it stays alive
    // after the handoff.
    let mut initrd_addr = 0u64;
    let mut initrd_size = 0usize;
    if let Some(initrd_name) = boot_config.initrd {
        debug_log(boot_config.debug, "[INITRD] loading\r\n");
        let read_result = {
            let bt = system_table.boot_services();
            read_kernel_elf(bt, initrd_name)
        };
        match read_result {
            Ok((addr, size)) => {
                initrd_addr = addr;
                initrd_size = size;
                let _ = writeln!(system_table.stdout(), "-> InitRD: {} ({} bytes)", initrd_name, size);
            }
            Err(e) => {
                debug_log(boot_config.debug, "[INITRD] skipped: ");
                debug_log(boot_config.debug, e);
                debug_log(boot_config.debug, "\r\n");
            }
        }
    }

    // Optional second archive: the installer payload (scripts + metadata).
    let mut initrd2_addr = 0u64;
    let mut initrd2_size = 0usize;
    if let Some(initrd_name) = boot_config.initrd2 {
        debug_log(boot_config.debug, "[INITRD2] loading\r\n");
        let read_result = {
            let bt = system_table.boot_services();
            read_kernel_elf(bt, initrd_name)
        };
        match read_result {
            Ok((addr, size)) => {
                initrd2_addr = addr;
                initrd2_size = size;
                let _ = writeln!(system_table.stdout(), "-> InitRD2: {} ({} bytes)", initrd_name, size);
            }
            Err(e) => {
                debug_log(boot_config.debug, "[INITRD2] skipped: ");
                debug_log(boot_config.debug, e);
                debug_log(boot_config.debug, "\r\n");
            }
        }
    }

    let _ = writeln!(system_table.stdout(), "-> Searching for ACPI tables...");
    if acpi_kind == 2 {
        let _ = writeln!(system_table.stdout(), "   [+] Found ACPI 2.0 RSDP at 0x{:x}", rsdp_addr);
    } else if acpi_kind == 1 {
        let _ = writeln!(system_table.stdout(), "   [+] Found ACPI 1.0 RSDP at 0x{:x}", rsdp_addr);
    }
    let _ = writeln!(system_table.stdout(), "-> ALL PREPARATIONS COMPLETE.");
    let _ = writeln!(system_table.stdout(), "-> GRABBING GOP (CONSOLE TEXT WILL FREEZE NOW!)...");

    let mut gop_success = false;
    if let Ok(gop_handle) = system_table.boot_services().get_handle_for_protocol::<GraphicsOutput>() {
        let params = OpenProtocolParams { handle: gop_handle, agent: _image_handle, controller: None };
        if let Ok(mut gop) = unsafe {
            system_table.boot_services().open_protocol::<GraphicsOutput>(params, OpenProtocolAttributes::GetProtocol)
        } {
            let mode_info = gop.current_mode_info();
            if !boot_config.kernel_own_video {
                let (width, height) = mode_info.resolution();
                fb_info.base_address = gop.frame_buffer().as_mut_ptr() as u64;
                fb_info.width = width as u64;
                fb_info.height = height as u64;
                fb_info.pixels_per_scan_line = mode_info.stride() as u64;
                fb_info.pixel_format = match mode_info.pixel_format() {
                    PixelFormat::Rgb => 0,
                    PixelFormat::Bgr => 1,
                    _ => 2,
                };
                unsafe { core::ptr::write_bytes(fb_info.base_address as *mut u8, 0, gop.frame_buffer().size()); }
            }
            gop_success = true;
        }
    }
    if !gop_success && !boot_config.kernel_own_video {
        halt_with_error(&mut system_table, "Graphics Output Protocol not found\n        Cannot initialize framebuffer.");
    }

    // Park APs in 64-bit long mode and publish WnkaBTIN v4 before the final
    // memory map and ExitBootServices.  All allocations are EfiLoaderData so
    // the kernel's allocator never reclaims the handoff block or AP stacks.
    let smp_info = setup_smp(system_table.boot_services(), &boot_config,
                             boot_config.debug);
    let mmap_sizes = system_table.boot_services().memory_map_size();
    let desc_size = mmap_sizes.entry_size;
    let mmap_buf_size = mmap_sizes.map_size + (8 * desc_size);
    let pages = (mmap_buf_size + 4095) / 4096;
    let mmap_ptr = match system_table.boot_services().allocate_pages(AllocateType::AnyPages, MemoryType::LOADER_DATA, pages) {
        Ok(addr) => addr as *mut u8,
        Err(_) => core::ptr::null_mut(),
    };
    if mmap_ptr.is_null() { halt_with_error(&mut system_table, "Failed to allocate memory for UEFI Memory Map"); }
        let mmap_slice = unsafe { core::slice::from_raw_parts_mut(mmap_ptr, mmap_buf_size) };
    let total_bytes;
    let handoff_desc_size;
    let mut mmap_success = false;
    
    // 1. Count RAM and validate the memory map WHILE boot services are still active
    let mut total_ram_mb = 0u64;
    if let Ok(mmap) = system_table.boot_services().memory_map(mmap_slice) {
        mmap_success = true;
        for desc in mmap.entries() {
            if desc.ty.0 == 7 { // EfiConventionalMemory
                total_ram_mb += (desc.page_count * 4) / 1024;
            }
        }
    }
    if !mmap_success { halt_with_error(&mut system_table, "Failed to retrieve UEFI Memory Map"); }

    // 2. ALLOCATE MEMORY FOR V3 HERE, while boot services are alive!
    let v3_data_addr = match system_table.boot_services().allocate_pages(
        AllocateType::AnyPages, 
        MemoryType::LOADER_DATA, 
        1
    ) {
        Ok(addr) => addr,
        Err(_) => halt_with_error(&mut system_table, "Failed to allocate v3 BootInfo data"),
    };

    let tsc_end = unsafe { read_tsc() };
    let cpu_brand = unsafe { get_cpu_brand() };
    
    let cpu_hw_ptr = v3_data_addr as *mut CpuHardwareInfo;
    unsafe {
        *cpu_hw_ptr = CpuHardwareInfo {
            vendor: *b"GenuineIntel\0\0\0\0",
            brand: cpu_brand,
            features: 0,
            total_ram_mb,
        };
    }

    let stats_ptr = (v3_data_addr as usize + core::mem::size_of::<CpuHardwareInfo>()) as *mut BootStats;
    unsafe {
        *stats_ptr = BootStats {
            tsc_start,
            tsc_end,
            boot_device_type: 1, // 1 = SATA (placeholder)
            _pad: [0; 3],
        };
    }

    // v5: capture EDID while UEFI boot services are still available.
    let mut edid_blob = [0u8; 256];
    let edid_len = read_edid(&mut system_table, &mut edid_blob);
    if edid_len != 0 {
        debug_log(boot_config.debug, "[EDID] captured from UEFI EDID protocol\r\n");
    }

    let boot_services_ptr = if boot_config.no_exit_boot_services {
        system_table.boot_services() as *const _ as *const core::ffi::c_void
    } else { core::ptr::null() };

    // Register this last: EDK2 dispatches EBS notifications in reverse
    // registration order, so our callback runs before MpInitLib resets the
    // parked APs.  It transfers control straight to the kernel.
    if !boot_config.no_exit_boot_services {
        if unsafe {
            system_table.boot_services().create_event(
                EventType::SIGNAL_EXIT_BOOT_SERVICES,
                Tpl::CALLBACK,
                Some(enter_kernel_on_ebs),
                None,
            )
        }.is_err() {
            halt_with_error(&mut system_table, "Failed to create EBS handoff event");
        }
    }

    // Refresh the memory map after every allocation, then copy it into the
    // EfiLoaderData buffer that the kernel receives in BootInfo.
    {
        let mmap_slice = unsafe { core::slice::from_raw_parts_mut(mmap_ptr, mmap_buf_size) };
        match system_table.boot_services().memory_map(mmap_slice) {
            Ok(mmap) => {
                handoff_desc_size = core::mem::size_of::<MemoryDescriptor>();
                total_bytes = mmap.entries().count() * handoff_desc_size;
                if total_bytes > mmap_buf_size {
                    halt_with_error(&mut system_table, "Final UEFI memory map too large");
                }
                for (index, descriptor) in mmap.entries().enumerate() {
                    unsafe { mmap_ptr.cast::<MemoryDescriptor>().add(index).write(*descriptor); }
                }
                debug_log(boot_config.debug, "[MEMORY] using final pre-exit memory map\r\n");
            }
            Err(_) => halt_with_error(&mut system_table, "Failed to retrieve final UEFI Memory Map"),
        }
    }

    // Assemble the final BootInfo (using the already prepared v3_data_addr pointers)
    let mut flags = 0u32;
    if gop_success && !boot_config.kernel_own_video { flags |= FLAG_FB_VALID; }
    if boot_config.ubtm_gop_gfx { flags |= FLAG_UBTM_GFX; }
    if boot_config.kernel_own_video { flags |= FLAG_KERNEL_OWNS_VIDEO; }
    if !cmdline_ptr.is_null() { flags |= FLAG_CMDLINE; }

    let boot_info = BootInfo {
        magic: WNKA_BOOTINFO_MAGIC,
        version: WNKA_BOOTINFO_VERSION, // v3
        flags,
        framebuffer: fb_info,
        memory_map: mmap_ptr as *const u8,
        memory_map_size: total_bytes,
        descriptor_size: handoff_desc_size,
        rsdp: rsdp_addr,
        boot_services: boot_services_ptr,
        modules: modules_ptr,
        module_count,
        cmdline: cmdline_ptr,
        cmdline_len,
        monitor_hz: boot_config.monitor_hz,
        _reserved: 0,
        cpu_hw: cpu_hw_ptr,
        stats: stats_ptr,
        initrd_addr,
        initrd_size: initrd_size as u64,
        initrd2_addr,
        initrd2_size: initrd2_size as u64,
        // SMBIOS entry point is discovered by the kernel in the spec-defined
        // BIOS region (see smbios.cpp); firmware protocols are optional.
        smbios_entry: 0,
        smbios_len: 0,
        edid_size: edid_len as u32,
        edid: edid_blob,
        btin_addr: smp_info.map(|(addr, _)| addr).unwrap_or(0),
        btin_size: smp_info.map(|(_, size)| size).unwrap_or(0),
    };

    unsafe {
        KERNEL_HANDOFF.entry = entry_point_addr as usize;
        KERNEL_HANDOFF.boot_info = &boot_info;
    }

    if boot_config.no_exit_boot_services {
        let entry: KernelEntryPoint = unsafe { core::mem::transmute(entry_point_addr) };
        entry(&boot_info);
    }

    // ExitBootServices signals the callback registered above; it never returns.
    let _ = system_table.exit_boot_services(MemoryType::LOADER_DATA);
    loop { unsafe { core::arch::asm!("hlt"); } }
}

fn read_kernel_elf(bt: &uefi::table::boot::BootServices, filename: &str) -> Result<(u64, usize), &'static str> {
    let mut path_u16 = [0u16; 64];
    let len = to_utf16(filename, &mut path_u16);
    let target_cstr = match CStr16::from_u16_with_nul(&path_u16[..=len]) {
        Ok(c) => c,
        Err(_) => return Err("Invalid filename string"),
    };
    let fs_handles = bt.locate_handle_buffer(SearchType::ByProtocol(&SimpleFileSystem::GUID)).map_err(|_| "No FS handles")?;
    let mut found_file = None;
    let mut found_size = 0usize;
    for &handle in fs_handles.iter() {
        let mut fs = match bt.open_protocol_exclusive::<SimpleFileSystem>(handle) {
            Ok(fs) => fs, Err(_) => continue,
        };
        let mut root_dir = match fs.open_volume() { Ok(rd) => rd, Err(_) => continue };
        if let Ok(file) = root_dir.open(target_cstr, FileMode::Read, FileAttribute::empty()) {
            if let Ok(FileType::Regular(mut reg)) = file.into_type() {
                let mut info_buffer = [0u8; 512];
                if let Ok(info) = reg.get_info::<FileInfo>(&mut info_buffer) {
                    let sz = info.file_size() as usize;
                    if sz > 0 && sz <= MAX_KERNEL_SIZE {
                        found_file = Some(reg); found_size = sz; break;
                    }
                }
            }
        }
    }
    let mut reg = match found_file { Some(f) => f, None => return Err("Target file not found") };
    let kernel_size = found_size;
    let pages = (kernel_size + 4095) / 4096;
    let kernel_buffer_addr = bt.allocate_pages(AllocateType::AnyPages, MemoryType::LOADER_DATA, pages).map_err(|_| "Failed to allocate memory")?;
    let buf = unsafe { core::slice::from_raw_parts_mut(kernel_buffer_addr as *mut u8, kernel_size) };
    let mut total = 0usize;
    let mut zero_reads = 0;
    while total < kernel_size {
        let remaining = kernel_size - total;
        let chunk = remaining.min(READ_CHUNK);
        match reg.read(&mut buf[total..total + chunk]) {
            Ok(0) => { zero_reads += 1; if zero_reads > 3 { break; } bt.stall(50_000); }
            Ok(n) => { total += n; zero_reads = 0; }
            Err(_) => { zero_reads += 1; if zero_reads > 3 { break; } bt.stall(50_000); }
        }
    }
    if total != kernel_size {
        let _ = unsafe { bt.free_pages(kernel_buffer_addr, pages) };
        return Err("Short read while loading payload");
    }
    Ok((kernel_buffer_addr, total))
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    loop { unsafe { core::arch::asm!("hlt"); } }
}

#[no_mangle]
pub extern "C" fn wcslen(mut s: *const u16) -> usize {
    let mut len = 0;
    unsafe { while *s != 0 { len += 1; s = s.add(1); } }
    len
}