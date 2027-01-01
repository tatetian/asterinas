// SPDX-License-Identifier: MPL-2.0

//! Registers and their definition used by IOMMU.

mod capability;
mod command;
mod extended_cap;
mod invalidation;
mod status;

use core::{ops::Range, ptr::NonNull};

use align_ext::AlignExt;
use bit_field::BitField;
pub(super) use capability::{Capability, CapabilitySagaw};
use command::GlobalCommand;
use extended_cap::ExtendedCapability;
pub(super) use extended_cap::ExtendedCapabilityFlags;
use invalidation::InvalidationRegisters;
use spin::Once;
use status::GlobalStatus;
use volatile::{
    VolatileRef,
    access::{ReadOnly, ReadWrite, WriteOnly},
};

use super::{
    IommuError, dma_remapping::RootTable, interrupt_remapping::IntRemappingTable,
    invalidate::queue::Queue,
};
use crate::{
    arch::{
        iommu::{
            fault,
            invalidate::{
                QUEUE,
                descriptor::{InterruptEntryCache, InvalidationWait},
            },
        },
        kernel::acpi::{dmar::Dmar, remapping::Drhd},
    },
    debug,
    io::{IoMem, IoMemAllocatorBuilder, Sensitive},
    mm::{CachePolicy, PAGE_SIZE, Paddr, PageFlags},
    sync::{LocalIrqDisabled, SpinLock},
};

#[derive(Clone, Copy, Debug)]
pub(super) struct IommuVersion {
    major: u8,
    minor: u8,
}

impl IommuVersion {
    /// Major version number
    #[expect(dead_code)]
    pub(super) fn major(&self) -> u8 {
        self.major
    }

    /// Minor version number
    #[expect(dead_code)]
    pub(super) fn minor(&self) -> u8 {
        self.minor
    }
}

/// Important registers used by IOMMU.
#[derive(Debug)]
pub(super) struct IommuRegisters {
    version: VolatileRef<'static, u32, ReadOnly>,
    capability: VolatileRef<'static, u64, ReadOnly>,
    extended_capability: VolatileRef<'static, u64, ReadOnly>,
    global_command: VolatileRef<'static, u32, WriteOnly>,
    global_status: VolatileRef<'static, u32, ReadOnly>,
    root_table_address: VolatileRef<'static, u64, ReadWrite>,
    context_command: VolatileRef<'static, u64, ReadWrite>,

    interrupt_remapping_table_addr: VolatileRef<'static, u64, ReadWrite>,

    invalidate: InvalidationRegisters,
}

impl IommuRegisters {
    /// Reads the version of IOMMU
    #[expect(dead_code)]
    pub(super) fn read_version(&self) -> IommuVersion {
        let version = self.version.as_ptr().read();
        IommuVersion {
            major: version.get_bits(4..8) as u8,
            minor: version.get_bits(0..4) as u8,
        }
    }

    /// Reads the capability of IOMMU
    pub(super) fn read_capability(&self) -> Capability {
        Capability::new(self.capability.as_ptr().read())
    }

    /// Reads the extended Capability of IOMMU
    pub(super) fn read_extended_capability(&self) -> ExtendedCapability {
        ExtendedCapability::new(self.extended_capability.as_ptr().read())
    }

    /// Reads the global Status of IOMMU
    pub(super) fn read_global_status(&self) -> GlobalStatus {
        GlobalStatus::from_bits_truncate(self.global_status.as_ptr().read())
    }

    /// Enables DMA remapping with static RootTable
    pub(super) fn enable_dma_remapping(
        &mut self,
        root_table: &'static SpinLock<RootTable, LocalIrqDisabled>,
    ) {
        // Set root table address
        self.root_table_address
            .as_mut_ptr()
            .write(root_table.lock().root_paddr() as u64);
        self.write_global_command(GlobalCommand::SRTP, true);
        while !self.read_global_status().contains(GlobalStatus::RTPS) {}

        // Enable DMA remapping
        self.write_global_command(GlobalCommand::TE, true);
        while !self.read_global_status().contains(GlobalStatus::TES) {}
    }

    /// Enables Interrupt Remapping with IntRemappingTable
    pub(super) fn enable_interrupt_remapping(&mut self, table: &'static IntRemappingTable) {
        assert!(
            self.read_extended_capability()
                .flags()
                .contains(ExtendedCapabilityFlags::IR)
        );
        // Set interrupt remapping table address
        self.interrupt_remapping_table_addr
            .as_mut_ptr()
            .write(table.encode());
        self.write_global_command(GlobalCommand::SIRTP, true);
        while !self.read_global_status().contains(GlobalStatus::IRTPS) {}

        // Enable Interrupt Remapping
        self.write_global_command(GlobalCommand::IRE, true);
        while !self.read_global_status().contains(GlobalStatus::IRES) {}

        // Disable Compatibility format interrupts
        if self.read_global_status().contains(GlobalStatus::CFIS) {
            self.write_global_command(GlobalCommand::CFI, false);
            while self.read_global_status().contains(GlobalStatus::CFIS) {}
        }
    }

    pub(super) fn enable_queued_invalidation(&mut self, queue: &Queue) {
        assert!(
            self.read_extended_capability()
                .flags()
                .contains(ExtendedCapabilityFlags::QI)
        );
        self.invalidate.queue_tail.as_mut_ptr().write(0);

        let mut write_value = queue.base_paddr() as u64;
        // By default, we set descriptor width to 128-bit(0)
        let descriptor_width = 0b0;
        write_value |= descriptor_width << 11;

        let write_queue_size = {
            let mut queue_size = queue.size();
            assert!(queue_size.is_power_of_two());
            let mut write_queue_size = 0;

            if descriptor_width == 0 {
                // 2^(write_queue_size + 8) = number of entries = queue_size
                assert!(queue_size >= (1 << 8));
                queue_size >>= 8;
            } else {
                // 2^(write_queue_size + 7) = number of entries = queue_size
                assert!(queue_size >= (1 << 7));
                queue_size >>= 7;
            };

            while queue_size & 0b1 == 0 {
                queue_size >>= 1;
                write_queue_size += 1;
            }
            write_queue_size
        };

        write_value |= write_queue_size;

        self.invalidate.queue_addr.as_mut_ptr().write(write_value);

        // Enable queued invalidation
        self.write_global_command(GlobalCommand::QIE, true);
        while !self.read_global_status().contains(GlobalStatus::QIES) {}

        // Clear the Invalidation Completion Status Register
        self.invalidate.completion_status.as_mut_ptr().write(1);
    }

    // Invalidates Interrupt-remapping cache.
    pub(super) fn invalidate_interrupt_cache(&mut self) {
        if !self.read_global_status().contains(GlobalStatus::QIES) {
            self.global_invalidation();
            return;
        }

        let mut queue = QUEUE.get().unwrap().lock();

        // Currently, we don't support asynchronous processing in the queue. Therefore, when we
        // lock the queue, we know that it is empty and that the Invalidation Completion Status
        // Register has been cleared.

        // Construct an Interrupt Entry Cache Invalidate Descriptor.
        queue.append_descriptor(InterruptEntryCache::global_invalidation().0);
        // Construct an Invalidation Wait Descriptor. We need to set the interrupt flag so that the
        // Invalidation Completion Status Register can report the completion status.
        queue.append_descriptor(InvalidationWait::with_interrupt_flag().0);

        // Update the queue tail.
        let tail = queue.tail();
        self.invalidate
            .queue_tail
            .as_mut_ptr()
            .write((tail << 4) as u64);

        // Wait for completion.
        while self.invalidate.completion_status.as_ptr().read() == 0 {}
        // Clear the Invalidation Completion Status Register.
        self.invalidate.completion_status.as_mut_ptr().write(1);
    }

    fn global_invalidation(&mut self) {
        // Set ICC(63) to 1 to requests invalidation and CIRG(62:61) to 01 to indicate global invalidation request.
        self.context_command
            .as_mut_ptr()
            .write(0xA000_0000_0000_0000);

        // Wait for invalidation complete (ICC set to 0).
        let mut value = 0x8000_0000_0000_0000;
        while (value & 0x8000_0000_0000_0000) != 0 {
            value = self.context_command.as_ptr().read();
        }

        // Set IVT(63) to 1 to requests IOTLB invalidation and IIRG(61:60) to 01 to indicate global invalidation request.
        self.invalidate
            .iotlb_invalidate
            .as_mut_ptr()
            .write(0x9000_0000_0000_0000);
    }

    /// Writes value to the global command register. This function will not wait until the command
    /// is serviced. User need to check the global status register.
    fn write_global_command(&mut self, command: GlobalCommand, enable: bool) {
        const ONE_SHOT_STATUS_MASK: u32 = 0x96FF_FFFF;
        let status = self.global_status.as_ptr().read() & ONE_SHOT_STATUS_MASK;
        if enable {
            self.global_command
                .as_mut_ptr()
                .write(status | command.bits());
        } else {
            self.global_command
                .as_mut_ptr()
                .write(status & !command.bits());
        }
    }

    /// Reserves the registers of a remapping unit, so that peripheral drivers cannot access them.
    ///
    /// This method returns the physical address range of the registers.
    fn reserve_registers(drhd: &Drhd, io_mem_builder: &IoMemAllocatorBuilder) -> Range<Paddr> {
        let base_address = drhd.register_base_addr() as usize;
        assert_ne!(base_address, 0, "IOMMU address should not be zero");

        // The unit may not be in the linear mapping, so create a temporary mapping to access it.
        let first_page = io_mem_builder.reserve(
            base_address..base_address + PAGE_SIZE,
            CachePolicy::Uncacheable,
        );
        // SAFETY: We trust the ACPI tables, so this is the first page of the registers of an IOMMU.
        // The offsets are valid and reading the capability registers does not have side effects.
        let (capability, extended_capability) = unsafe {
            (
                Capability::new(first_page.read_once(Capability::REG_OFFSET)),
                ExtendedCapability::new(first_page.read_once(ExtendedCapability::REG_OFFSET)),
            )
        };

        // Old firmware does not report the size. But the unit itself reports the offsets of the
        // registers that may not be in the first page.
        let size = drhd
            .register_set_size_bytes()
            .max(used_register_size_bytes(&capability, &extended_capability).align_up(PAGE_SIZE));
        if size > PAGE_SIZE {
            io_mem_builder.remove(base_address + PAGE_SIZE..base_address + size);
        }

        base_address..base_address + size
    }

    /// Creates an instance from base address
    fn new(io_mem_builder: &IoMemAllocatorBuilder) -> Option<Self> {
        let dmar = Dmar::new()?;
        debug!("DMAR: {:#x?}", dmar);

        // Reserve the registers of all the units, including those that we don't use.
        //
        // TODO: Add support for multiple DMA remapping hardware unit definitions (DRHDs). Note
        // that we select the last one here, since DRHDs that control specific devices tend to be
        // reported first.
        //
        // For example, Intel(R) Virtualization Technology for Directed I/O (Revision 5.0), 8.4
        // DMA Remapping Hardware Unit Definition Structure says "If a DRHD structure with
        // INCLUDE_PCI_ALL flag Set is reported for a Segment, it must be enumerated by BIOS
        // after all other DRHD structures for the same Segment".
        let mut last_registers = None;
        for drhd in dmar.drhd_iter() {
            last_registers = Some(Self::reserve_registers(drhd, io_mem_builder));
        }
        let registers = last_registers.expect("no DRHD structure found in the DMAR table");
        debug!("registers: {:#x?}", registers);

        // The registers may not be in the linear mapping, so map them separately.
        //
        // SAFETY:
        // 1. The kernel page table is activated because `io_mem_builder` exists.
        // 2. We trust the ACPI tables, so the registers are in the I/O memory region.
        // 3. The I/O memory is `Sensitive`.
        let io_mem =
            unsafe { IoMem::<Sensitive>::new(registers, PageFlags::RW, CachePolicy::Uncacheable) };
        let base = NonNull::new(io_mem.leak()).unwrap();

        // SAFETY:
        // - We trust the ACPI tables (as well as the DRHD in them), from which the base address is
        //   obtained, so it is a valid IOMMU base address. All the registers are mapped forever.
        // - `reserve_registers` guarantees that we have exclusive ownership of all the IOMMU
        //   registers, including those at the offsets that the capability registers report.
        let iommu_regs = unsafe {
            fault::init(base);

            Self {
                version: VolatileRef::new_read_only(base.cast::<u32>()),
                capability: VolatileRef::new_read_only(
                    base.add(Capability::REG_OFFSET).cast::<u64>(),
                ),
                extended_capability: VolatileRef::new_read_only(
                    base.add(ExtendedCapability::REG_OFFSET).cast::<u64>(),
                ),
                global_command: VolatileRef::new_restricted(
                    WriteOnly,
                    base.add(0x18).cast::<u32>(),
                ),
                global_status: VolatileRef::new_read_only(base.add(0x1C).cast::<u32>()),
                root_table_address: VolatileRef::new(base.add(0x20).cast::<u64>()),
                context_command: VolatileRef::new(base.add(0x28).cast::<u64>()),

                interrupt_remapping_table_addr: VolatileRef::new(base.add(0xb8).cast::<u64>()),

                invalidate: InvalidationRegisters::new(base),
            }
        };

        debug!("registers: {:#x?}", iommu_regs);
        debug!("capability: {:#x?}", iommu_regs.read_capability());
        debug!(
            "extend capability: {:#x?}",
            iommu_regs.read_extended_capability()
        );

        Some(iommu_regs)
    }
}

/// Returns the size in bytes of the area that contains all the registers we may use.
fn used_register_size_bytes(
    capability: &Capability,
    extended_capability: &ExtendedCapability,
) -> usize {
    // Each fault recording register has 16 bytes.
    let fault_recording_end =
        (capability.fault_recording_register_offset() + capability.fault_recording_number() + 1)
            * 16;
    // There are two IOTLB registers, each of which has 8 bytes.
    let iotlb_end = (extended_capability.iotlb_register_offset() + 1) * 16;

    fault_recording_end.max(iotlb_end) as usize
}

pub(super) static IOMMU_REGS: Once<SpinLock<IommuRegisters, LocalIrqDisabled>> = Once::new();

pub(super) fn init(io_mem_builder: &IoMemAllocatorBuilder) -> Result<(), IommuError> {
    let iommu_regs = IommuRegisters::new(io_mem_builder).ok_or(IommuError::NoIommu)?;
    IOMMU_REGS.call_once(|| SpinLock::new(iommu_regs));
    Ok(())
}

#[cfg(ktest)]
mod test {
    use super::*;
    use crate::prelude::ktest;

    #[ktest]
    fn used_register_size_covers_registers_at_reported_offsets() {
        let used_size =
            |fault_recording_offset: u64, num_fault_recording: u64, iotlb_offset: u64| {
                used_register_size_bytes(
                    &Capability::new(
                        (fault_recording_offset / 16) << 24 | (num_fault_recording - 1) << 40,
                    ),
                    &ExtendedCapability::new((iotlb_offset / 16) << 8),
                )
            };

        // All the registers are in the first page.
        assert_eq!(used_size(0x220, 1, 0xf0), 0x230);
        assert_eq!(used_size(0x220, 1, 0x500), 0x510);
        // The fault recording registers start in the first page and end in the second page.
        assert_eq!(used_size(0xff0, 2, 0xf0), 0x1010);
        // The registers are in the following pages.
        assert_eq!(used_size(0x3ff0, 256, 0xf0), 0x4ff0);
        assert_eq!(used_size(0x220, 1, 0x3ff0), 0x4000);
    }
}
