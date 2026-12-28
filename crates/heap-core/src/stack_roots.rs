//! Narrow the conservative scan only in managed frames with known unwind and GC data.
mod gc_info;
mod unwind;

use crate::{
    code_map::ExecutionManager,
    core_dump::{CoreDump, Platform, Thread},
    runtime::ContractDescriptor,
};
use gc_info::{Base, Location};
use std::{collections::HashMap, ops::Range};

#[derive(Clone, Copy)]
struct Context {
    sp: u64,
    ip: u64,
    registers: [Option<u64>; 32],
    saved_at: [Option<u64>; 32],
    end: u64,
    active: bool,
}

// Linux NT_PRSTATUS order for RAX..R15 in GCInfo numbering.
const AMD64: [usize; 16] = [10, 11, 12, 5, 19, 4, 13, 14, 9, 8, 7, 6, 3, 2, 1, 0];

fn register_index(platform: Platform, reg: usize) -> Option<usize> {
    if platform.is_arm64() {
        (reg < 32).then_some(reg)
    } else {
        AMD64.get(reg).copied()
    }
}

impl Context {
    fn seed(
        dump: &CoreDump,
        d: &ContractDescriptor,
        thread: u64,
        t: &Thread,
        end: u64,
    ) -> Option<Self> {
        let mut ctx = Self {
            sp: t.stack_pointer,
            ip: t.instruction_pointer,
            end,
            registers: [None; 32],
            saved_at: [None; 32],
            active: true,
        };
        let field = |ty, name| thread.checked_add(d.offset(ty, name)?);
        // A catch handler can require a different GC offset in the parent.
        if dump.u64(field("Thread", "ExceptionTracker")?)? != 0 {
            return None;
        }
        if dump.u32(field("Thread", "PreemptiveGCDisabled")?)? & 1 != 0 {
            for (reg, value) in ctx.registers.iter_mut().enumerate() {
                if let Some(index) = register_index(dump.platform, reg) {
                    *value = Some(*t.registers.get(index)?);
                }
            }
            return Some(ctx);
        }
        // Native code can spill nonvolatile registers anywhere below the transition.
        // Only the saved FP, SP and return PC are known for an inlined P/Invoke.
        let frame = dump.u64(field("Thread", "Frame")?)?;
        if !(ctx.sp..end).contains(&frame) {
            return None;
        }
        let id = dump.u64(frame)?;
        if id == 0 || Some(&id) != d.globals.get("InlinedCallFrameIdentifier") {
            return None;
        }
        let read = |name| dump.u64(frame.checked_add(d.offset("InlinedCallFrame", name)?)?);
        ctx.sp = read("CallSiteSP")?;
        ctx.ip = read("CallerReturnAddress")?;
        ctx.registers[if dump.platform.is_arm64() { 29 } else { 5 }] = Some(read("CalleeSavedFP")?);
        ctx.active = false;
        if dump.platform == Platform::MacOSArm64 {
            ctx.ip &= 0x0000_7fff_ffff_ffff;
        }
        (ctx.sp >= t.stack_pointer && ctx.sp <= frame && ctx.sp & 7 == 0 && ctx.ip != 0)
            .then_some(ctx)
    }
}

#[derive(Default)]
pub(crate) struct StackRoots {
    // Frames can have gaps when the unwind information is usable but GCInfo is not.
    frames: Vec<Range<u64>>,
    slots: HashMap<u64, bool>,
    registers: Option<[Option<bool>; 32]>,
}

impl StackRoots {
    pub fn collect(dump: &CoreDump, d: &ContractDescriptor) -> HashMap<u64, Self> {
        let manager = ExecutionManager::new(dump, d);
        let mut result = HashMap::new();
        for (thread, _, t) in d.thread_contexts(dump) {
            let Some(segment) = dump.segment_index(t.stack_pointer) else {
                continue;
            };
            let end = dump.segments[segment].end();
            let Some(ctx) = Context::seed(dump, d, thread, t, end) else {
                continue;
            };
            let mut roots = Self::default();
            if let Some(offset) = d.offset("Thread", "GCFrame")
                && thread
                    .checked_add(offset)
                    .and_then(|a| dump.u64(a))
                    .and_then(|f| roots.protect_gc_frames(dump, d, f))
                    .is_none()
            {
                continue;
            }
            roots.walk(dump, &manager, ctx);
            if !roots.frames.is_empty() {
                result.insert(t.stack_pointer, roots);
            }
        }
        result
    }

    fn protect_gc_frames(
        &mut self,
        dump: &CoreDump,
        d: &ContractDescriptor,
        mut frame: u64,
    ) -> Option<()> {
        let mut remaining = 65536u64;
        for _ in 0..1024 {
            if frame == 0 {
                return Some(());
            }
            let field = |name| frame.checked_add(d.offset("GCFrame", name)?);
            let start = dump.u64(field("ObjRefs")?)?;
            let count = dump.u32(field("NumObjRefs")?)? as u64;
            remaining = remaining.checked_sub(count)?;
            let end = start.checked_add(count * 8)?;
            for slot in (start..end).step_by(8) {
                self.slots.insert(slot, true);
            }
            frame = dump.u64(field("Next")?)?;
        }
        None
    }

    fn walk(&mut self, dump: &CoreDump, manager: &ExecutionManager<'_>, mut frame: Context) {
        for _ in 0..4096 {
            let Some(code) = manager.code_block(frame.ip) else {
                break;
            };
            let Some(caller) = unwind::caller(dump, &frame, &code) else {
                break;
            };
            if let Ok(offset) = u32::try_from(frame.ip - code.start)
                && let Some(live) =
                    gc_info::decode(dump, code.gc_info, code.gc_version, offset, frame.active)
                && self.record(dump.platform, &frame, &caller, &live).is_some()
            {
                self.frames.push(frame.sp..caller.sp);
            } else {
                self.preserve_registers(dump.platform, &frame);
            }
            frame = caller;
        }
        self.preserve_registers(dump.platform, &frame);
    }

    fn preserve_registers(&mut self, platform: Platform, frame: &Context) {
        // An unwalked caller may own a spill in a decoded callee.
        for (reg, value) in frame.registers.iter().enumerate() {
            if value.is_some()
                && let Some(index) = register_index(platform, reg)
            {
                if let Some(address) = frame.saved_at[reg] {
                    self.slots.insert(address, true);
                } else if let Some(registers) = self.registers.as_mut() {
                    registers[index] = Some(true);
                }
            }
        }
    }

    fn record(
        &mut self,
        platform: Platform,
        frame: &Context,
        caller: &Context,
        live: &gc_info::Live,
    ) -> Option<()> {
        let scratch = if frame.active {
            0
        } else {
            u64::from(live.scratch_size)
        };
        let start = frame.sp.checked_add(scratch)?;
        if start > caller.sp {
            return None;
        }
        // Commit only complete frames. A missing frame base leaves all candidates visible.
        let mut registers = if frame.active {
            Some([None; 32])
        } else {
            self.registers
        };
        let mut slots = Vec::with_capacity(live.slots.len());
        for slot in &live.slots {
            let address = match slot.location {
                Location::Register(reg) => {
                    let index = register_index(platform, reg)?;
                    if let Some(address) = frame.saved_at[reg] {
                        address
                    } else {
                        if let Some(regs) = &mut registers {
                            regs[index] = Some(regs[index].unwrap_or(false) || slot.interior);
                        }
                        continue;
                    }
                }
                Location::Stack(base, offset) => {
                    let base = match base {
                        Base::Sp => frame.sp,
                        Base::CallerSp => caller.sp,
                        Base::Register(reg) => frame.registers[reg]?,
                    };
                    let address = base.checked_add_signed(i64::from(offset))?;
                    if address & 7 != 0 || !(frame.sp..frame.end).contains(&address) {
                        return None;
                    }
                    if address < start {
                        continue;
                    }
                    address
                }
            };
            slots.push((address, slot.interior));
        }
        self.registers = registers;
        for (address, interior) in slots {
            self.slots
                .entry(address)
                .and_modify(|v| *v |= interior)
                .or_insert(interior);
        }
        Some(())
    }

    pub fn frame_count(&self) -> usize {
        self.frames.len()
    }

    // None excludes the word. The boolean allows interior pointers for byrefs and unclassified words.
    pub fn stack_slot(&self, address: u64) -> Option<bool> {
        let i = self.frames.partition_point(|r| r.end <= address);
        if self.frames.get(i).is_some_and(|r| r.contains(&address)) {
            self.slots.get(&address).copied()
        } else {
            Some(true)
        }
    }

    pub fn register(&self, index: usize) -> Option<bool> {
        match &self.registers {
            Some(regs) => regs.get(index).copied().flatten(),
            None => Some(true),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gc_info::{Live, Slot};

    fn frame(sp: u64) -> Context {
        Context {
            sp,
            ip: 0x4000,
            registers: [None; 32],
            saved_at: [None; 32],
            end: 0x2000,
            active: false,
        }
    }

    #[test]
    fn stack_maps_preserve_caller_spills_and_leave_gaps_conservative() {
        let mut roots = StackRoots::default();
        let mut current = frame(0x1100);
        current.registers[29] = Some(0x1110);
        current.saved_at[19] = Some(0x10f0);
        let live = Live {
            slots: vec![
                Slot {
                    location: Location::Register(19),
                    interior: true,
                },
                Slot {
                    location: Location::Stack(Base::Sp, 0),
                    interior: false,
                },
                Slot {
                    location: Location::Stack(Base::Register(29), 8),
                    interior: false,
                },
                Slot {
                    location: Location::Stack(Base::CallerSp, -16),
                    interior: true,
                },
            ],
            scratch_size: 8,
        };
        roots
            .record(Platform::MacOSArm64, &current, &frame(0x1200), &live)
            .unwrap();
        roots.frames = vec![0x1000..0x1100, 0x1100..0x1200, 0x1300..0x1400];
        assert_eq!(roots.stack_slot(0x10f0), Some(true));
        assert_eq!(roots.stack_slot(0x1100), None);
        assert_eq!(roots.stack_slot(0x1118), Some(false));
        assert_eq!(roots.stack_slot(0x11f0), Some(true));
        assert_eq!(roots.stack_slot(0x1200), Some(true));
        assert_eq!(roots.stack_slot(0x1300), None);
        current.registers[21] = Some(0xdeadbeef);
        current.saved_at[21] = Some(0x10f8);
        roots.preserve_registers(Platform::MacOSArm64, &current);
        assert_eq!(roots.stack_slot(0x10f8), Some(true));
    }

    #[test]
    fn missing_frame_base_keeps_all_registers_and_slots() {
        let mut roots = StackRoots::default();
        let mut current = frame(0x1000);
        current.active = true;
        let mut live = Live {
            slots: vec![
                Slot {
                    location: Location::Register(3),
                    interior: false,
                },
                Slot {
                    location: Location::Stack(Base::Register(5), -8),
                    interior: true,
                },
            ],
            scratch_size: 0,
        };
        assert!(
            roots
                .record(Platform::LinuxX64, &current, &frame(0x1100), &live)
                .is_none()
        );
        assert_eq!(roots.register(5), Some(true));
        assert_eq!(roots.register(10), Some(true));
        assert_eq!(roots.stack_slot(0x1080), Some(true));
        live.slots.pop();
        roots
            .record(Platform::LinuxX64, &current, &frame(0x1100), &live)
            .unwrap();
        assert_eq!(roots.register(5), Some(false)); // RBX
        assert_eq!(roots.register(10), None); // RAX
    }
}
