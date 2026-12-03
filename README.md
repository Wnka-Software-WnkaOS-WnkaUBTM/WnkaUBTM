# WnkaUBTM

**Version:** 0.0.5v Direct  
**Architecture:** x86-64  
**Platform:** UEFI  
**Implementation language:** Rust

WnkaUBTM is an x86-64 UEFI bootloader written in Rust. It is responsible for loading an operating system kernel, preparing the initial execution environment, collecting firmware and hardware information, and transferring control to the kernel.

The implementation uses native UEFI interfaces for memory management, filesystem access, graphics discovery, processor enumeration, and firmware interaction. It provides a boot information interface that separates firmware-dependent initialization from kernel initialization.

WnkaUBTM is designed as a standalone boot component. It does not require GRUB, systemd-boot, or another boot manager.

## 1. Architecture and responsibilities

The bootloader operates between the UEFI firmware and the operating system kernel.

Its responsibilities include:

- UEFI system table initialization and protocol access.
- Filesystem discovery through Simple File System Protocol.
- Boot configuration loading and parsing.
- Boot entry management and selection.
- ELF64 kernel image validation and loading.
- Physical memory allocation for kernel segments.
- InitRD and auxiliary module loading.
- CPU identification through CPUID.
- UEFI memory map collection.
- ACPI RSDP discovery and validation.
- GOP framebuffer discovery and configuration.
- EDID information retrieval.
- Initial multiprocessor preparation through UEFI MP Services.
- BootInfo v6 construction.
- WnkaBTIN v4 construction.
- UEFI Boot Services lifecycle management.
- Firmware reset and shutdown operations.
- Serial debugging output through COM1.

The bootloader does not implement virtual memory management, process scheduling, system calls, userspace execution, or general-purpose device drivers. These components are expected to be initialized by the kernel.

## 2. UEFI implementation

### 2.1 Firmware environment

WnkaUBTM is executed as a UEFI application and obtains firmware interfaces through the UEFI System Table.

The implementation uses the following firmware interfaces:

- UEFI Boot Services.
- UEFI Runtime Services.
- Simple Text Input and Output.
- Simple File System Protocol.
- Graphics Output Protocol.
- EDID Active Protocol.
- MP Services Protocol.
- UEFI configuration tables.

Boot Services are used during the pre-boot phase for memory allocation, protocol discovery, filesystem operations, and event management.

Runtime Services are used for firmware-controlled operations such as system reset and shutdown.

### 2.2 Filesystem discovery

Filesystem access is implemented through the UEFI Simple File System Protocol.

The bootloader enumerates available filesystem handles instead of assuming that all boot files reside on a single fixed volume.

The filesystem layer supports:

- Filesystem handle discovery.
- Volume opening.
- Root directory access.
- File opening and reading.
- File metadata retrieval.
- File and volume handle cleanup.

The bootloader searches available filesystem instances for `boot.cfg` and the payloads referenced by the boot configuration.

Paths are resolved through the UEFI filesystem interfaces. The bootloader does not implement its own FAT driver.

### 2.3 Boot Services lifecycle

UEFI Boot Services are required during the majority of the boot process.

The normal boot path terminates Boot Services through `ExitBootServices` before transferring control to the kernel.

A separate `no_exit_boot_services` option allows Boot Services to remain available during the handoff.

In this mode, the corresponding firmware interface pointer is passed to the kernel through the boot information structure.

The kernel must account for the selected handoff mode and must not assume that Boot Services have been terminated when the option is enabled.

### 2.4 Watchdog management

The bootloader provides control over the UEFI watchdog timer.

This prevents firmware watchdog expiration from interrupting extended boot operations when the timer is not required.

### 2.5 Reset and shutdown

System reset and shutdown are performed through UEFI Runtime Services.

WnkaUBTM does not implement platform-specific ACPI power management for these operations.

## 3. Boot configuration system

The boot configuration is stored in `boot.cfg`.

The file defines boot entries, kernel paths, command-line arguments, auxiliary payloads, and selected boot parameters.

### 3.1 Configuration parameters

| Parameter | Function |
|---|---|
| `timeout` | Automatic boot menu timeout |
| `default` | Default boot entry index |
| `name` | Boot entry display name |
| `kernel` | Kernel ELF image path |
| `cmdline` | Kernel command-line string |
| `initrd` | Primary InitRD image path |
| `initrd2` | Secondary InitRD image path |
| `module` | Additional module path |
| `resolution` | Requested framebuffer resolution |
| `smp` | SMP initialization setting |
| `safe_mode` | Enables the implemented safe-mode behavior |
| `no_exit_boot_services` | Controls whether UEFI Boot Services remain active |
| `ubtm_gop_gfx` | Sets the GOP graphics boot flag |
| `kernel_owns_video` | Indicates kernel framebuffer ownership |

### 3.2 Configuration example

```ini
timeout=5
default=0

[boot]
name=WnkaOS
kernel=kernel.elf
cmdline=root=initrd
initrd=initrd.tar
initrd2=installer.tar
resolution=1280x800
smp=1
```

Configuration paths are resolved through the available UEFI filesystem handles.

### 3.3 Boot entry management

The boot menu maintains a collection of configured boot entries.

Each entry contains the information required to locate and load its associated kernel image.

The menu provides:

- Manual entry selection.
- Default entry selection.
- Automatic boot after the configured timeout.
- Payload availability checks.
- Boot configuration inspection.
- Advanced Options access.

The menu uses UEFI text output. It is not a graphical framebuffer-based interface.

## 4. ELF64 loader

The ELF loader is responsible for validating the kernel executable and placing its loadable segments into physical memory.

The implementation targets ELF64 images for the x86-64 architecture.

### 4.1 ELF identification

Before processing the executable, the loader validates its ELF identification fields.

The checks include:

- ELF magic number.
- 64-bit ELF class.
- Little-endian byte order.
- x86-64 machine architecture.
- Program header table bounds.

Malformed or unsupported images are rejected.

### 4.2 Program header processing

The loader processes the ELF program header table and selects `PT_LOAD` entries.

For each loadable segment, the following information is used:

- `p_offset` — offset of the segment data in the ELF file.
- `p_filesz` — size of the file-backed segment.
- `p_memsz` — total memory size of the segment.
- `p_paddr` — physical destination address.

The loader validates the file range and segment size relationships before copying the segment.

### 4.3 Physical segment placement

Memory is allocated for the loadable segments at the physical addresses specified by `p_paddr`.

The segment data is copied from the temporary ELF image buffer into its final physical destination.

This allows the kernel to be loaded at physical addresses expected by its early initialization code.

### 4.4 BSS initialization

When `p_memsz` exceeds `p_filesz`, the remaining memory region must be zero-initialized.

WnkaUBTM clears this region after copying the file-backed segment data.

This provides the expected initial state for zero-initialized global and static kernel data.

### 4.5 Image buffer handling

The ELF image is initially loaded into a temporary memory buffer.

The loader accounts for possible overlap between this buffer and the final segment destinations.

This prevents segment copying from overwriting data that has not yet been processed.

### 4.6 ELF loading limitations

The current implementation is a kernel image loader rather than a complete ELF runtime linker.

It does not implement general-purpose dynamic linking, shared library resolution, userspace executable loading, or a complete relocation engine.

## 5. Memory management and firmware memory map

WnkaUBTM uses UEFI memory allocation services during the boot process.

The firmware memory map is collected and made available to the kernel.

The memory map provides the kernel with information about physical memory regions and their firmware-defined types.

This information is required for early physical memory management.

The bootloader does not establish the kernel's complete virtual memory layout. Page tables and the final memory management configuration are responsibilities of the kernel.

## 6. Hardware discovery

### 6.1 CPU identification

The processor brand string is obtained through CPUID.

The resulting information is included in the hardware information passed to the kernel.

The current implementation does not provide a complete CPU feature enumeration interface.

### 6.2 ACPI discovery

WnkaUBTM searches UEFI configuration tables for the ACPI Root System Description Pointer.

The discovered RSDP is checked using its signature and checksum.

The resulting ACPI information is passed to the kernel.

The bootloader does not parse the complete ACPI table hierarchy or initialize ACPI devices.

### 6.3 SMBIOS

SMBIOS discovery is left to the kernel.

The bootloader does not currently populate an SMBIOS entry point in its boot information structure.

### 6.4 Memory information

Available RAM information is obtained from the UEFI memory map.

The bootloader passes the relevant information to the kernel without implementing a separate hardware memory detection subsystem.

## 7. Graphics initialization and framebuffer handoff

WnkaUBTM uses the UEFI Graphics Output Protocol to obtain framebuffer information.

The graphics subsystem provides the kernel with the information required to access the framebuffer after boot.

### 7.1 GOP information

The collected information includes:

- Framebuffer physical address.
- Horizontal resolution.
- Vertical resolution.
- Pixels per scanline.
- Pixel format.
- Pixel channel masks where available.
- Framebuffer-related metadata.

### 7.2 Resolution selection

A requested resolution can be specified in `boot.cfg`.

The bootloader uses the available GOP modes to configure the requested display mode when supported by the firmware.

The selected framebuffer information is then passed to the kernel.

### 7.3 EDID

The bootloader accesses EDID information through the UEFI EDID Active Protocol.

This provides display identification information exposed by the firmware.

### 7.4 Kernel framebuffer ownership

The boot information structure contains framebuffer-related flags, including the kernel ownership option.

The kernel is responsible for initializing its own graphics subsystem and deciding how to use the framebuffer after handoff.

## 8. SMP initialization

WnkaUBTM contains an initial multiprocessor startup implementation based on the UEFI PI MP Services Protocol.

The implementation prepares application processors before transferring control to the kernel.

### 8.1 Processor enumeration

The MP Services interface is used to identify the available processors and distinguish the bootstrap processor from application processors.

The current implementation supports a maximum of eight logical processors.

### 8.2 Temporary stacks

Temporary stack memory is allocated for application processors.

Each processor receives its own stack region to avoid stack sharing during the transition.

### 8.3 AP startup

The bootloader prepares per-CPU information and uses the firmware multiprocessor interface to start application processors.

The AP startup procedure prepares the processor for the kernel handoff path.

### 8.4 Kernel execution context

WnkaBTIN contains the information required by the AP startup procedure, including:

- Per-CPU information.
- Temporary stack information.
- Kernel CR3.
- Kernel entry point.
- Kernel stack information.

The AP startup code uses this information to transition into the kernel execution environment.

### 8.5 SMP limitations

This is an initial firmware-assisted SMP handoff implementation.

It does not replace kernel-side CPU initialization, interrupt controller configuration, scheduler initialization, or inter-processor communication.

The kernel remains responsible for completing multiprocessor initialization.

## 9. InitRD and auxiliary modules

WnkaUBTM supports loading auxiliary binary payloads alongside the kernel.

### 9.1 InitRD

Two InitRD paths are supported:

- Primary InitRD.
- Secondary InitRD.

Both are loaded into memory and their locations and sizes are provided to the kernel.

The bootloader treats these files as binary payloads. It does not inspect or validate their archive formats.

### 9.2 Additional modules

The boot configuration supports additional module entries.

The implementation supports up to eight module entries.

Module metadata includes the loaded payload information and a type value determined by the filename extension.

Recognized extensions include:

| Extension | Module type |
|---|---:|
| `.wpk` | 1 |
| `.img` | 2 |
| Other | 0 |

Modules are loaded as data. The bootloader does not execute them or interpret their internal contents.

## 10. Boot information interfaces

The bootloader and kernel communicate through explicitly defined boot information structures.

These structures contain firmware-derived data and information about memory allocations performed during boot.

### 10.1 BootInfo v6

BootInfo v6 is the primary boot information interface.

It provides the kernel with boot-time information such as:

- Boot information version and identification.
- Memory map information.
- Framebuffer metadata.
- ACPI information.
- CPU information.
- InitRD information.
- Secondary InitRD information.
- Additional module metadata.
- Kernel-related boot parameters.
- Firmware interface information where applicable.
- Multiprocessor boot information.

The structure is intended to be consumed by the kernel during its earliest initialization stages.

### 10.2 WnkaBTIN v4

WnkaBTIN v4 provides the information required for multiprocessor handoff.

Its data includes per-CPU execution information and the addresses needed by the AP startup path.

The implementation defines and checks the layout of the relevant structures, including:

- `WnkaCpuInfo`.
- `WnkaBtInfo`.

The current layout uses a 64-byte `WnkaCpuInfo` structure and a 48-byte `WnkaBtInfo` structure.

The defined CPU information offsets include:

| Field | Offset |
|---|---:|
| Temporary stack top | 16 |
| Kernel CR3 | 24 |
| Kernel entry point | 32 |
| Kernel stack top | 40 |

The boot information structures form part of the bootloader/kernel ABI. Changes to their layout must be coordinated with the kernel implementation.

## 11. Advanced Options

The boot menu includes an Advanced Options section.

Available operations include:

- Boot configuration inspection.
- Payload status inspection.
- Memory map display.
- Hardware information display.
- Screen reset.
- System reboot.
- System shutdown.

The memory map display is intended for diagnostics and prints a limited number of entries.

## 12. Diagnostics and debugging

WnkaUBTM provides serial diagnostics through COM1.

Serial output is useful when the graphical display is unavailable, firmware output is unreliable, or the kernel fails during early initialization.

The diagnostic output covers boot stages and relevant error conditions, including:

- Firmware initialization.
- Filesystem discovery.
- Configuration loading.
- Kernel image loading.
- ELF validation.
- Memory allocation.
- Hardware discovery.
- SMP preparation.
- Boot handoff.

The serial interface is intended for development and low-level debugging.

## 13. Boot sequence

The normal boot process follows this general sequence:

1. UEFI loads the WnkaUBTM executable.
2. The bootloader obtains the UEFI System Table.
3. Available filesystem handles are discovered.
4. The bootloader searches for and reads `boot.cfg`.
5. Boot entries are constructed.
6. The text-based boot menu is initialized.
7. The selected boot entry is resolved.
8. The kernel ELF image is loaded into a temporary buffer.
9. ELF headers and program header boundaries are validated.
10. Physical memory is allocated for loadable segments.
11. Kernel segments are copied to their destination addresses.
12. BSS regions are zero-initialized.
13. InitRD images are loaded.
14. Additional module payloads are loaded.
15. CPU and firmware information is collected.
16. The ACPI RSDP is located and validated.
17. GOP and EDID information is collected.
18. The UEFI memory map is obtained.
19. SMP startup structures are prepared.
20. BootInfo v6 is constructed.
21. WnkaBTIN v4 is constructed.
22. The configured UEFI handoff path is executed.
23. Control is transferred to the kernel entry point.

## 14. Implementation constraints

The current implementation has several limitations that are relevant when integrating it with a kernel.

- The target architecture is x86-64.
- The ELF loader handles kernel loadable segments but is not a dynamic linker.
- The maximum kernel image buffer size is 16 MiB.
- File reads use chunks of up to 64 KiB.
- The module list is limited to eight entries.
- SMP preparation supports up to eight logical processors.
- The boot menu is text-based.
- SMBIOS discovery is delegated to the kernel.
- The bootloader does not validate InitRD archive formats.
- The kernel must implement its own memory management and device initialization.
- The kernel and bootloader must agree on the BootInfo and WnkaBTIN layouts.
- Some handoff behavior depends on firmware protocol support and implementation details.

## 15. Kernel integration

A kernel intended to boot through WnkaUBTM must understand the boot information ABI.

At minimum, the kernel must be able to:

1. Validate the BootInfo identification and version.
2. Read the memory map.
3. Identify the loaded kernel image and its memory layout.
4. Locate InitRD images and additional modules.
5. Initialize physical memory management.
6. Establish its own page table configuration.
7. Initialize the interrupt subsystem.
8. Complete processor initialization.
9. Initialize the framebuffer or its own graphics driver.
10. Continue with kernel-specific initialization.

The kernel must not assume that firmware-owned resources remain available after `ExitBootServices`.

When Boot Services retention is enabled, the kernel must explicitly handle that configuration.

## 16. Project status

WnkaUBTM 0.0.5v Direct provides the firmware-facing boot infrastructure and the initial handoff interface required by WnkaOS and other compatible kernels.

The implementation focuses on direct kernel loading, firmware information transfer, and early multiprocessor preparation.

It is not intended to provide operating system functionality itself.

## License

GPL-3.0
