// SPDX-License-Identifier: MIT

//! Local APIC.
//!
//! Each CPU's local APIC: its timer (the scheduler's tick), inter-processor interrupts, and the
//! INIT / start-up sequence that wakes the other CPUs.
//!
//! The registers are reached in one of two ways. In *x2APIC* mode, which the kernel uses if the CPU
//! has it, they are model-specific registers, and an IPI is one write. That matters most in a
//! virtual machine, where each access may be an exit to the hypervisor. In the older *xAPIC* mode
//! they are memory-mapped at [`APIC_BASE`], which the boot page tables map (uncached) in the kernel
//! half of every address space; every CPU sees its own APIC there, and an IPI takes three accesses.
//! Either way, access is limited to the registers in [`Reg`], which is what makes it safe. External
//! interrupts still come from the 8259 PICs: the boot CPU's APIC passes them through (LINT0 in
//! `ExtINT` mode, the PC's "virtual wire"), and the other CPUs mask them, so device IRQs always
//! reach the boot CPU.
//!
//! The APIC has no clock of its own that the kernel knows: whoever calibrates the timer or
//! starts a CPU passes a `wait` function that busy-waits for some microseconds (the PC platform
//! measures with the PIT).
//!
//! Every CPU records its APIC id when it enables its APIC ([`init`]), so that the rest of the
//! kernel can name CPUs by their index ([`send_reschedule`]).

use super::boot::APIC_BASE;
use super::cpu;
use super::percpu::{self, MAX_CPUS};
use super::x86::Msr;
use core::arch::asm;
use core::arch::x86_64::__cpuid;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// The local APIC registers the kernel uses, by offset (SDM 11.4.1); in x2APIC mode, [`msr`]
/// says which MSR each is.
#[derive(Clone, Copy)]
#[repr(u64)]
enum Reg {
    /// The APIC id: in bits 24..32 in xAPIC mode, the whole register in x2APIC mode.
    Id = 0x20,
    /// Task priority: 0 accepts every interrupt.
    TaskPriority = 0x80,
    /// End of interrupt: write 0.
    EndOfInterrupt = 0xB0,
    /// Spurious interrupt vector, and the APIC's software enable bit.
    Spurious = 0xF0,
    /// Interrupt command register, low half: writing it sends the IPI. In x2APIC mode it is the
    /// whole 64-bit register, with the destination APIC id in bits 32..64.
    CommandLow = 0x300,
    /// Interrupt command register, high half: the destination APIC id in bits 24..32. Only in
    /// xAPIC mode.
    CommandHigh = 0x310,
    /// The timer's local vector table entry.
    LvtTimer = 0x320,
    /// LINT0's local vector table entry (the PICs, on a PC).
    LvtLint0 = 0x350,
    /// LINT1's local vector table entry (NMI, on a PC).
    LvtLint1 = 0x360,
    /// The timer's initial count.
    TimerInitial = 0x380,
    /// The timer's current count.
    TimerCurrent = 0x390,
    /// The timer's divide configuration.
    TimerDivide = 0x3E0,
}

/// IA32_APIC_BASE bit 11: the APIC is enabled.
const APIC_GLOBAL_ENABLE: u64 = 1 << 11;
/// IA32_APIC_BASE bit 10: x2APIC mode (only with [`APIC_GLOBAL_ENABLE`], and set after it).
const APIC_X2APIC_ENABLE: u64 = 1 << 10;
/// The CPUID leaf with the feature bits, and the one in ECX that says the CPU has x2APIC mode.
const CPUID_FEATURES: u32 = 1;
const CPUID_X2APIC: u32 = 1 << 21;
/// The first MSR of the registers in x2APIC mode.
const X2APIC_MSRS: u32 = 0x800;
/// Where the APIC id is in [`Reg::Id`] and [`Reg::CommandHigh`] in xAPIC mode.
const XAPIC_ID_SHIFT: u32 = 24;
/// Where the destination is in the 64-bit [`Reg::CommandLow`] of x2APIC mode.
const X2APIC_DESTINATION_SHIFT: u32 = 32;
/// IA32_APIC_BASE bits 12 and up: where the registers are.
const APIC_BASE_MASK: u64 = !0xFFF;
/// The spurious-vector register's software enable bit.
const SOFTWARE_ENABLE: u32 = 1 << 8;
/// A local vector table entry's mask bit.
const LVT_MASKED: u32 = 1 << 16;
/// The timer's periodic mode (in [`Reg::LvtTimer`]).
const TIMER_PERIODIC: u32 = 1 << 17;
/// Delivery modes (in an LVT entry or [`Reg::CommandLow`]).
const DELIVERY_NMI: u32 = 0b100 << 8;
const DELIVERY_INIT: u32 = 0b101 << 8;
const DELIVERY_STARTUP: u32 = 0b110 << 8;
const DELIVERY_EXTINT: u32 = 0b111 << 8;
/// [`Reg::CommandLow`]: the IPI has not been delivered yet (xAPIC mode).
const DELIVERY_PENDING: u32 = 1 << 12;
/// [`Reg::CommandLow`]: level assert (required for INIT).
const LEVEL_ASSERT: u32 = 1 << 14;
/// [`Reg::TimerDivide`]: count at the bus clock divided by 16.
const DIVIDE_BY_16: u32 = 0b011;

/// The vector of the APIC timer: the scheduler's tick.
pub(crate) const TIMER_VECTOR: u8 = 0xF0;
/// The vector of the IPI that makes a CPU look at the scheduler again.
pub(crate) const RESCHEDULE_VECTOR: u8 = 0xF1;
/// The vector the APIC uses for spurious interrupts, which need no end of interrupt.
pub(crate) const SPURIOUS_VECTOR: u8 = 0xFF;

/// The scheduler's tick.
pub(crate) const TICK_MS: u32 = 10;
/// APIC timer counts per tick, measured by [`calibrate_timer`].
static TIMER_COUNT: AtomicU32 = AtomicU32::new(0);
/// Each CPU's APIC id, by CPU index (recorded by [`init`]).
static APIC_IDS: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];

/// Whether the APICs are in x2APIC mode: the boot CPU decides, for all ([`init`]).
static X2APIC: AtomicBool = AtomicBool::new(false);

fn x2apic() -> bool {
    X2APIC.load(Ordering::Relaxed)
}

/// Whether this CPU's APIC has the x2APIC mode.
fn has_x2apic() -> bool {
    __cpuid(CPUID_FEATURES).ecx & CPUID_X2APIC != 0
}

/// The model-specific register that is `reg` in x2APIC mode (SDM 11.12.1.2).
fn msr(reg: Reg) -> u32 {
    X2APIC_MSRS + (reg as u32 >> 4)
}

fn read(reg: Reg) -> u32 {
    if x2apic() {
        let v: u32;
        // SAFETY: In x2APIC mode, `reg` is this MSR (none of the callers reads one that is not
        // there). Reading it has no side effects.
        unsafe {
            asm!("rdmsr", in("ecx") msr(reg), out("eax") v, out("edx") _,
                 options(nomem, nostack, preserves_flags))
        };
        return v;
    }
    let addr = (APIC_BASE + reg as u64) as *const u32;
    // SAFETY: The boot page tables map the APIC's registers at `APIC_BASE` (uncached, in every
    // address space), and `init` checked that the APIC is there; `reg` is one of its 32-bit
    // registers. Reading them has no effect on memory.
    unsafe { core::ptr::read_volatile(addr) }
}

fn write(reg: Reg, v: u32) {
    if x2apic() {
        write_msr(reg, v as u64);
        return;
    }
    let addr = (APIC_BASE + reg as u64) as *mut u32;
    // SAFETY: As in `read`. The APIC cannot access memory, so no value written to it can
    // affect memory safety.
    unsafe { core::ptr::write_volatile(addr, v) }
}

/// Writes `reg` in x2APIC mode. Only [`Reg::CommandLow`] has 64 bits.
fn write_msr(reg: Reg, v: u64) {
    // SAFETY: As in `write`, for the MSR that is `reg` in x2APIC mode.
    unsafe {
        asm!("wrmsr", in("ecx") msr(reg), in("eax") v as u32, in("edx") (v >> 32) as u32,
             options(nostack, preserves_flags))
    };
}

/// Enables this CPU's local APIC, and records its id; the boot CPU's passes the PIC's
/// interrupts through.
///
/// The boot CPU chooses the mode, x2APIC if it can, and the others follow.
///
/// # Panics
///
/// Panics if the APIC's registers are not at [`APIC_BASE`], where the boot page tables map them, or
/// if the boot CPU has x2APIC mode and this one does not.
pub(crate) fn init(boot_cpu: bool) {
    let base = cpu::rdmsr(Msr::ApicBase);
    assert!(
        base & APIC_BASE_MASK & 0xF_FFFF_FFFF == APIC_BASE,
        "local APIC at {:#x}, not at {:#x}",
        base & APIC_BASE_MASK,
        APIC_BASE
    );
    // Two steps: from disabled, the APIC can only go to xAPIC mode.
    cpu::wrmsr(Msr::ApicBase, base | APIC_GLOBAL_ENABLE);
    if boot_cpu {
        X2APIC.store(has_x2apic(), Ordering::Relaxed);
    }
    if x2apic() {
        assert!(
            has_x2apic(),
            "this CPU has no x2APIC mode, the boot CPU has"
        );
        cpu::wrmsr(
            Msr::ApicBase,
            base | APIC_GLOBAL_ENABLE | APIC_X2APIC_ENABLE,
        );
    }
    if boot_cpu {
        let mode = if x2apic() { "x2APIC" } else { "xAPIC" };
        crate::println!("[kernel] local APIC in {} mode", mode);
    }
    write(Reg::Spurious, SOFTWARE_ENABLE | SPURIOUS_VECTOR as u32);
    write(Reg::TaskPriority, 0);
    if boot_cpu {
        write(Reg::LvtLint0, DELIVERY_EXTINT);
        write(Reg::LvtLint1, DELIVERY_NMI);
    } else {
        write(Reg::LvtLint0, LVT_MASKED);
        write(Reg::LvtLint1, LVT_MASKED);
    }
    write(Reg::LvtTimer, LVT_MASKED);
    APIC_IDS[percpu::index()].store(id(), Ordering::Relaxed);
}

/// This CPU's APIC id.
pub(crate) fn id() -> u32 {
    let id = read(Reg::Id);
    if x2apic() {
        id
    } else {
        id >> XAPIC_ID_SHIFT
    }
}

/// Acknowledges the interrupt being handled (not for spurious ones).
pub(crate) fn end_of_interrupt() {
    write(Reg::EndOfInterrupt, 0);
}

/// Measures the APIC timer: how many counts make a tick, with `wait(us)` as the ruler.
pub(crate) fn calibrate_timer(wait: fn(u32)) {
    write(Reg::TimerDivide, DIVIDE_BY_16);
    write(Reg::LvtTimer, LVT_MASKED);
    write(Reg::TimerInitial, u32::MAX);
    wait(TICK_MS * 1000);
    let elapsed = u32::MAX - read(Reg::TimerCurrent);
    write(Reg::TimerInitial, 0);
    TIMER_COUNT.store(elapsed.max(1000), Ordering::Relaxed);
}

/// Starts this CPU's periodic tick (interrupts must be enabled to see it).
pub(crate) fn start_timer() {
    write(Reg::TimerDivide, DIVIDE_BY_16);
    write(Reg::LvtTimer, TIMER_PERIODIC | TIMER_VECTOR as u32);
    write(Reg::TimerInitial, TIMER_COUNT.load(Ordering::Relaxed));
}

/// Sends an IPI with `command` (delivery mode and vector) to the CPU with APIC id `apic_id`.
///
/// It does not wait for the delivery: the next IPI does, where that is needed.
fn send(apic_id: u32, command: u32) {
    if x2apic() {
        // SAFETY: Fences only order memory accesses. Unlike a write to a mapped register, one to
        // an x2APIC MSR may overtake earlier stores, which the interrupted CPU is to see (SDM
        // 11.12.3).
        unsafe { asm!("mfence", "lfence", options(nostack, preserves_flags)) };
        write_msr(
            Reg::CommandLow,
            (apic_id as u64) << X2APIC_DESTINATION_SHIFT | command as u64,
        );
        return;
    }
    while read(Reg::CommandLow) & DELIVERY_PENDING != 0 {
        core::hint::spin_loop();
    }
    write(Reg::CommandHigh, apic_id << XAPIC_ID_SHIFT);
    write(Reg::CommandLow, command);
}

/// Interrupts CPU `cpu` (an index, not an APIC id) with the reschedule IPI.
pub(crate) fn send_reschedule(cpu: usize) {
    send(
        APIC_IDS[cpu].load(Ordering::Relaxed),
        RESCHEDULE_VECTOR as u32,
    );
}

/// Starts the CPU with APIC id `apic_id` at physical address `page` (below 1 MiB, page aligned)
/// in real mode: INIT, then the start-up IPI twice, as the MultiProcessor Specification says,
/// with `wait(us)` for the delays in between. `started` tells whether it is running yet, so
/// that the second IPI can be skipped.
pub(crate) fn start_cpu(apic_id: u32, page: u64, wait: fn(u32), started: impl Fn() -> bool) {
    send(apic_id, DELIVERY_INIT | LEVEL_ASSERT);
    wait(10_000);
    for _ in 0..2 {
        send(apic_id, DELIVERY_STARTUP | (page >> 12) as u32);
        wait(200);
        if started() {
            return;
        }
    }
}
