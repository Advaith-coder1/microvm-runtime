//! VMM core: owns the KVM system/VM/vCPU handles, the guest memory, and the device bus.
//! Handles the vCPU exit loop and exposes vCPU state save/restore for snapshots.

use kvm_bindings::{kvm_regs, kvm_sregs, kvm_userspace_memory_region, KVM_MAX_CPUID_ENTRIES, KVM_MEM_LOG_DIRTY_PAGES};
use kvm_ioctls::{Cap, Kvm, VcpuExit, VcpuFd, VmFd};

use crate::devices::{Devices, IoAction};
use crate::error::{Error, KvmExt, Result};
use crate::memory::GuestMemory;

/// Location of the TSS and identity-map pages. Required by KVM on Intel hosts before vCPU creation.
pub const TSS_ADDR: usize = 0xfffb_d000;
pub const IDENTITY_MAP_ADDR: u64 = 0xfffb_c000;
const KVM_API_VERSION: i32 = 12;

/// Architectural vCPU state, saved and restored verbatim for snapshots.
#[derive(Clone, Copy)]
pub struct VcpuState {
    pub regs: kvm_regs,
    pub sregs: kvm_sregs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    /// Guest executed HLT.
    Halt,
    /// Guest wrote to the snapshot port. The vCPU state is at the instruction after the OUT.
    Snapshot,
    /// Guest wrote to the debug-exit port with this code.
    DebugExit(u8),
}

pub struct Vm {
    vcpu: VcpuFd,
    vm: VmFd,
    _kvm: Kvm,
    devices: Devices,
    dirty_log: bool,
    // Declared last so it is dropped after the VM and vCPU file descriptors.
    mem: GuestMemory,
}

impl Vm {
    /// Creates a VM with `mem` registered at guest physical 0 and one vCPU.
    pub fn new(mem: GuestMemory, devices: Devices, dirty_log: bool) -> Result<Self> {
        let kvm = Kvm::new().kvm()?;
        let api = kvm.get_api_version();
        if api != KVM_API_VERSION {
            return Err(Error::Kvm(format!("API version {api}, expected {KVM_API_VERSION}")));
        }
        if !kvm.check_extension(Cap::UserMemory) {
            return Err(Error::Kvm("KVM_CAP_USER_MEMORY unsupported".into()));
        }
        let vm = kvm.create_vm().kvm()?;
        vm.set_tss_address(TSS_ADDR).kvm()?;
        vm.set_identity_map_address(IDENTITY_MAP_ADDR).kvm()?;

        let flags = if dirty_log { KVM_MEM_LOG_DIRTY_PAGES } else { 0 };
        let region = kvm_userspace_memory_region {
            slot: 0,
            flags,
            guest_phys_addr: 0,
            memory_size: mem.len() as u64,
            userspace_addr: mem.host_addr(),
        };
        // SAFETY: `mem` is owned by the returned Vm and outlives the VM file descriptor (field order).
        unsafe { vm.set_user_memory_region(region).kvm()? };

        let vcpu = vm.create_vcpu(0).kvm()?;
        let cpuid = kvm.get_supported_cpuid(KVM_MAX_CPUID_ENTRIES).kvm()?;
        vcpu.set_cpuid2(&cpuid).kvm()?;

        Ok(Self { vcpu, vm, _kvm: kvm, devices, dirty_log, mem })
    }

    pub fn memory(&self) -> &GuestMemory {
        &self.mem
    }

    pub fn memory_mut(&mut self) -> &mut GuestMemory {
        &mut self.mem
    }

    pub fn get_state(&self) -> Result<VcpuState> {
        Ok(VcpuState {
            regs: self.vcpu.get_regs().kvm()?,
            sregs: self.vcpu.get_sregs().kvm()?,
        })
    }

    pub fn set_state(&mut self, s: &VcpuState) -> Result<()> {
        self.vcpu.set_sregs(&s.sregs).kvm()?;
        self.vcpu.set_regs(&s.regs).kvm()?;
        Ok(())
    }

    /// Returns the KVM_GET_DIRTY_LOG bitmap (one bit per page) and clears it in the kernel.
    /// Covers guest writes since the previous call, or since VM creation for the first call.
    pub fn dirty_bitmap(&self) -> Result<Vec<u64>> {
        if !self.dirty_log {
            return Err(Error::Vmm("dirty logging is disabled for this VM".into()));
        }
        self.vm.get_dirty_log(0, self.mem.len()).kvm()
    }

    /// Runs the vCPU until a terminal condition. Device I/O is serviced inline.
    /// Calling `run` again after `Exit::Snapshot` resumes the guest.
    pub fn run(&mut self) -> Result<Exit> {
        loop {
            let exit = self.vcpu.run().kvm()?;
            match exit {
                VcpuExit::IoIn(port, data) => self.devices.io_in(port, data),
                VcpuExit::IoOut(port, data) => match self.devices.io_out(port, data)? {
                    IoAction::None => {}
                    IoAction::Snapshot => return Ok(Exit::Snapshot),
                    IoAction::Exit(code) => return Ok(Exit::DebugExit(code)),
                },
                VcpuExit::MmioRead(addr, data) => self.devices.mmio_read(addr, data),
                VcpuExit::MmioWrite(addr, data) => self.devices.mmio_write(addr, data)?,
                VcpuExit::Hlt => return Ok(Exit::Halt),
                VcpuExit::Shutdown => return Err(Error::Vmm("guest shutdown (likely triple fault)".into())),
                VcpuExit::FailEntry(reason, cpu) => {
                    return Err(Error::Vmm(format!("KVM_EXIT_FAIL_ENTRY reason={reason:#x} cpu={cpu}")))
                }
                VcpuExit::InternalError => return Err(Error::Vmm("KVM internal error".into())),
                other => return Err(Error::Unsupported(format!("VM exit {other:?}"))),
            }
        }
    }
}
