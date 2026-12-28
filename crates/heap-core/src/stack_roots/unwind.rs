//! CoreCLR uses Windows RUNTIME_FUNCTION and unwind codes on Unix too.
//! See src/coreclr/unwinder/{amd64,arm64}/unwinder.cpp.
use super::Context;
use crate::{
    bytes::ReadBytes,
    code_map::{Arm64Unwind, CodeBlock},
    core_dump::{CoreDump, Platform},
};

pub(super) fn caller(dump: &CoreDump, frame: &Context, code: &CodeBlock) -> Option<Context> {
    let arm = dump.platform.is_arm64();
    let begin = code
        .unwind_base
        .checked_add(dump.u32(code.unwind)? as u64)?;
    let rva = dump.u32(code.unwind.checked_add(if arm { 4 } else { 8 })?)?;
    if rva & 3 != 0 {
        return None; // Packed or chained unwind data.
    }
    let data = code.unwind_base.checked_add(u64::from(rva))?;
    let pc = frame.ip.checked_sub(begin)?;
    let mut next = *frame;
    let sp_reg = if arm {
        arm64(dump, &mut next, data, pc)?;
        if dump.platform == Platform::MacOSArm64 {
            next.ip &= 0x0000_7fff_ffff_ffff;
        }
        31
    } else {
        amd64(dump, &mut next, data, pc)?;
        4
    };
    if next.ip == 0
        || next.sp < frame.sp
        || next.sp > frame.end
        || next.sp & 7 != 0
        || (arm && (next.sp & 15 != 0 || next.ip & 3 != 0))
        || (next.ip == frame.ip && next.sp == frame.sp)
    {
        return None;
    }
    // A register can retain a save location several frames below its owner.
    for reg in 0..32 {
        if next.saved_at[reg].is_some_and(|addr| addr >= next.sp) {
            return None;
        }
        let preserved = if arm {
            (19..=29).contains(&reg)
        } else {
            matches!(reg, 3 | 5 | 12..=15)
        };
        if !preserved {
            next.registers[reg] = None;
            next.saved_at[reg] = None;
        }
    }
    next.registers[sp_reg] = Some(next.sp);
    next.active = false;
    Some(next)
}

fn slot(dump: &CoreDump, frame: &Context, addr: u64) -> Option<u64> {
    if addr < frame.sp || addr & 7 != 0 || addr.checked_add(8)? > frame.end {
        return None;
    }
    dump.u64(addr)
}

fn restore(dump: &CoreDump, frame: &mut Context, reg: usize, addr: u64) -> Option<()> {
    frame.registers[reg] = Some(slot(dump, frame, addr)?);
    frame.saved_at[reg] = Some(addr);
    Some(())
}

fn amd64(dump: &CoreDump, frame: &mut Context, data: u64, pc: u64) -> Option<()> {
    let header = dump.bytes(data, 4)?;
    if header[0] & !0x18 != 1 {
        return None; // Version 1, optional handler, no chained records.
    }
    if frame.active && pc >= u64::from(header[1]) {
        // Version 1 has no epilog table. Once SP may already have been
        // adjusted, replaying the full prolog could pop a different frame.
        let mut ins = frame.ip;
        while matches!(dump.u8(ins)?, 0x40..=0x4f | 0xf2 | 0xf3) {
            ins = ins.checked_add(1)?;
            if ins - frame.ip >= 15 {
                return None;
            }
        }
        match dump.u8(ins)? {
            0x58..=0x5f | 0xc2 | 0xc3 | 0xc9 | 0xe9 | 0xeb => return None,
            0xff if (dump.u8(ins.checked_add(1)?)? >> 3) & 7 == 4 => return None,
            _ => (),
        }
    }

    let codes = dump.bytes(data.checked_add(4)?, usize::from(header[2]) * 2)?;
    let fp = usize::from(header[3] & 15);
    let mut base = frame.sp;
    if fp != 0 {
        // SAVE_NONVOL can precede SET_FPREG in unwind order. With localloc
        // its offset is relative to the fixed frame, not the current SP.
        let mut scan = &codes[..];
        loop {
            let (offset, op, _, operand) = amd_op(&mut scan)?;
            if matches!(op, 3 | 11) {
                if offset <= pc {
                    let scale = if op == 11 {
                        operand
                    } else {
                        u64::from(header[3] >> 4)
                    };
                    base = frame.registers[fp]?.checked_sub(scale * 16)?;
                }
                break;
            }
        }
    }
    let mut sp = frame.sp;
    let mut remaining = &codes[..];
    while !remaining.is_empty() {
        let (offset, op, info, operand) = amd_op(&mut remaining)?;
        if offset > pc {
            continue;
        }

        match op {
            0 => {
                // PUSH_NONVOL
                restore(dump, frame, info.into(), sp)?;
                sp = sp.checked_add(8)?;
            }
            1 => sp = sp.checked_add(if info == 0 { operand * 8 } else { operand })?,
            2 => sp = sp.checked_add(8 * (1 + u64::from(info)))?,
            3 | 11 if fp != 0 => sp = base,
            4 | 5 => {
                // SAVE_NONVOL[_FAR]
                let displacement = if op == 4 { operand * 8 } else { operand };
                restore(dump, frame, info.into(), base.checked_add(displacement)?)?;
            }
            8 | 9 => (), // XMM registers never hold GC references.
            _ => return None,
        }
    }
    frame.ip = slot(dump, frame, sp)?;
    frame.sp = sp.checked_add(8)?;
    Some(())
}

fn amd_op(codes: &mut &[u8]) -> Option<(u64, u8, u8, u64)> {
    let offset = u64::from(codes.u8(0)?);
    let op = codes.u8(1)? & 15;
    let info = codes[1] >> 4;
    let (size, operand) = match (op, info) {
        (0 | 2 | 3, _) => (2, 0),
        (1, 0) | (4 | 8, _) => (4, u64::from(codes.u16(2)?)),
        (1, 1) | (5 | 9 | 11, _) => (6, u64::from(codes.u32(2)?)),
        _ => return None,
    };
    *codes = &codes[size..];
    Some((offset, op, info, operand))
}

fn arm64(dump: &CoreDump, frame: &mut Context, data: u64, pc: u64) -> Option<()> {
    let Arm64Unwind {
        length,
        scopes,
        count,
        single,
        words,
        codes,
    } = Arm64Unwind::read(dump, data)?;
    if pc & 3 != 0 || pc >= u64::from(length) * 4 {
        return None;
    }
    let bytes = dump.bytes(codes, words as usize * 4)?;
    let mut codes = &bytes[..];
    if frame.active {
        let pc = (pc / 4) as u32;
        let prolog = scope_size(codes)?;
        let skip = if pc < prolog {
            prolog - pc
        } else if single {
            let epilog = codes.get(count as usize..)?;
            let first = length.checked_sub(scope_size(epilog)? + 1)?;
            if pc >= first {
                codes = epilog;
            }
            pc.saturating_sub(first)
        } else {
            let mut skip = 0;
            for i in 0..count {
                let entry = dump.u32(scopes + u64::from(i) * 4)?;
                let Some(offset) = pc.checked_sub(entry & 0x3ffff) else {
                    break;
                };
                let epilog = codes.get((entry >> 22) as usize..)?;
                if offset < epilog.len() as u32 && offset <= scope_size(epilog)? {
                    codes = epilog;
                    skip = offset;
                    break;
                }
            }
            skip
        };
        for _ in 0..skip {
            arm_op(&mut codes)?;
        }
    }
    let mut sp = frame.sp;
    let mut extra = 0;
    loop {
        let op = arm_op(&mut codes)?;
        let b = op.get(1).copied().unwrap_or(0);
        let reg = usize::from(19 + (op[0] & 3) * 4 + (b >> 6));
        let z = i64::from(b & 63);
        if extra != 0 && !matches!(op[0], 0x20..=0x3f | 0xc8..=0xcf | 0xd8..=0xdb | 0xe6) {
            return None;
        }
        // Save offsets are in words. Negative denotes a pre-indexed store.
        let (first, count, offset) = match op[0] {
            0x00..=0x1f => (0, 0, -2 * i64::from(op[0])),
            0x20..=0x3f => (19, 2 + extra, -i64::from(op[0] & 31)),
            0x40..=0x7f => (29, 2, i64::from(op[0] & 63)),
            0x80..=0xbf => (29, 2, -1 - i64::from(op[0] & 63)),
            0xc0..=0xc7 => (0, 0, -2 * i64::from(u16::from_be_bytes([op[0] & 7, b]))),
            0xc8..=0xcb => (reg, 2 + extra, z),
            0xcc..=0xcf => (reg, 2 + extra, -1 - z),
            0xd0..=0xd3 => (reg, 1, z),
            0xd4..=0xd5 => (
                usize::from(19 + (op[0] & 1) * 8 + (b >> 5)),
                1,
                -1 - i64::from(b & 31),
            ),
            0xd6..=0xd7 => (usize::from(19 + (op[0] & 1) * 8 + (b >> 6) * 2), 2, z), // SAVE_LRPAIR
            0xd8..=0xd9 | 0xdc..=0xdd => (0, 0, 0),
            0xda..=0xdb => (0, 0, -1 - z),
            0xde => (0, 0, -1 - i64::from(b & 31)),
            0xe0 => (
                0,
                0,
                -2 * i64::from(u32::from_be_bytes([0, b, op[2], op[3]])),
            ),
            0xe1 | 0xe2 => {
                // SET_FP, ADD_FP
                sp = frame.registers[29]?.checked_sub(u64::from(b) * 8)?;
                continue;
            }
            0xe3 | 0xe5 | 0xfc => continue, // NOP, END_C, PAC
            0xe4 => break,
            0xe6 => {
                extra += 2;
                continue;
            }
            _ => return None,
        };
        extra = 0;
        if first + count > 31 {
            return None;
        }
        let addr = sp.checked_add(offset.max(0) as u64 * 8)?;
        for i in 0..count {
            let reg = if i == 1 && matches!(op[0], 0xd6 | 0xd7) {
                30
            } else {
                first + i
            };
            restore(dump, frame, reg, addr.checked_add(i as u64 * 8)?)?;
        }
        sp = sp.checked_add((-offset).max(0) as u64 * 8)?;
    }
    frame.ip = frame.registers[30]?;
    frame.sp = sp;
    Some(())
}

fn arm_op<'a>(codes: &mut &'a [u8]) -> Option<&'a [u8]> {
    let size = match codes.first()? {
        0x00..=0xbf | 0xe1 | 0xe3..=0xe6 | 0xfc => 1,
        0xc0..=0xde | 0xe2 => 2,
        0xe0 => 4,
        _ => return None,
    };
    let (op, rest) = codes.split_at_checked(size)?;
    *codes = rest;
    Some(op)
}

fn scope_size(mut codes: &[u8]) -> Option<u32> {
    let mut size = 0;
    while !matches!(arm_op(&mut codes)?[0], 0xe4 | 0xe5) {
        size += 1;
    }
    Some(size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core_dump::{Layout, Segment};

    fn fixture(platform: Platform, xdata: &[u8], stack: &[u64]) -> (CoreDump, Context, CodeBlock) {
        let mut bytes = vec![0; 1024];
        bytes[0] = 128; // BeginAddress
        bytes[4] = if platform.is_arm64() { 32 } else { 192 };
        bytes[8] = 32;
        bytes[32..32 + xdata.len()].copy_from_slice(xdata);
        bytes[160] = 0xc3;
        for (dst, value) in bytes[256..].chunks_exact_mut(8).zip(stack) {
            dst.copy_from_slice(&value.to_le_bytes());
        }
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), &bytes).unwrap();
        let layout = Layout {
            platform,
            segments: vec![Segment {
                address: 0x1000,
                size: bytes.len() as u64,
                file_offset: 0,
                writable: true,
                executable: true,
            }],
            files: vec![],
            threads: vec![],
            exited_thread_stacks: Default::default(),
            shared_cache_ranges: vec![],
            residency: None,
        };
        let dump = CoreDump::open(file.path(), None, Some(layout)).unwrap();
        let frame = Context {
            sp: 0x1100,
            end: 0x1400,
            ip: 0x10a0,
            active: false,
            registers: [None; 32],
            saved_at: [None; 32],
        };
        let code = CodeBlock {
            start: 0x1080,
            unwind: 0x1000,
            unwind_base: 0x1000,
            gc_info: 0,
            gc_version: 4,
        };
        (dump, frame, code)
    }

    #[test]
    fn amd64_saves_relative_to_fixed_frame_with_localloc() {
        let data = [
            1, 22, 9, 0xf5, 22, 0xc4, 1, 0, // save R12 at fixed SP + 8
            17, 11, 16, 0, 0, 0, // Unix SET_FPREG_LARGE, RBP = fixed SP + 256
            9, 1, 33, 0, // allocate 264
            2, 0x30, 1, 0x50, // push RBX, RBP
        ];
        let mut stack = [0; 40];
        stack[5] = 12;
        stack[37..].copy_from_slice(&[3, 5, 0x4000]);
        let (dump, mut frame, code) = fixture(Platform::LinuxX64, &data, &stack);
        frame.registers[5] = Some(frame.sp + 32 + 256);
        frame.registers[0] = Some(99);
        let next = caller(&dump, &frame, &code).unwrap();
        assert_eq!((next.ip, next.sp), (0x4000, frame.sp + 320));
        assert_eq!(next.saved_at[12], Some(frame.sp + 40));
        assert_eq!(next.registers[12], Some(12));
        assert_eq!(next.registers[3], Some(3));
        assert_eq!(next.registers[5], Some(5));
        assert_eq!(next.registers[0], None);

        frame.active = true; // ret, stack already adjusted
        assert!(caller(&dump, &frame, &code).is_none());
        frame.ip = code.start + 1;
        frame.sp = next.sp - 16;
        frame.registers[5] = None;
        let partial = caller(&dump, &frame, &code).unwrap();
        assert_eq!((partial.ip, partial.sp), (next.ip, next.sp));
        assert_eq!(partial.registers[5], Some(5));
        assert_eq!(partial.registers[3], None);
    }

    #[test]
    fn arm64_register_pairs_and_partial_epilog() {
        // SET_FP, SAVE_NEXT, SAVE_REGP X19, SAVE_FPLR_X, END.
        let data = [16, 0, 0x60, 0x10, 0xe1, 0xe6, 0xc8, 2, 0x85, 0xe4, 0, 0];
        let (dump, mut frame, code) = fixture(
            Platform::MacOSArm64,
            &data,
            &[0x1180, 0xa500_0000_0000_4000, 19, 20, 21, 22],
        );
        frame.registers[29] = Some(frame.sp);
        frame.registers[23] = Some(23);
        frame.saved_at[23] = Some(frame.sp - 16);
        let next = caller(&dump, &frame, &code).unwrap();
        assert_eq!((next.ip, next.sp), (0x4000, frame.sp + 48));
        assert_eq!(next.saved_at[19], Some(frame.sp + 16));
        assert_eq!(next.saved_at[22], Some(frame.sp + 40));
        assert_eq!(next.saved_at[23], frame.saved_at[23]);
        assert_eq!(next.registers[29], Some(0x1180));
        assert_eq!(next.registers[30], None);

        frame.active = true;
        frame.ip = code.start + 14 * 4;
        frame.registers[19] = Some(19);
        let partial = caller(&dump, &frame, &code).unwrap();
        assert_eq!((partial.ip, partial.sp), (next.ip, next.sp));
        assert_eq!(partial.registers[19], Some(19));
        assert_eq!(partial.saved_at[19], None);
        assert!(!partial.active);
    }

    #[test]
    fn arm64_extended_header_and_explicit_epilog_scope() {
        let data = [
            16, 0, 0, 0, 1, 0, 1, 0, // one scope, one code word
            8, 0, 0, 0, // epilog starts at instruction 8
            0x81, 0xe4, 0, 0,
        ];
        let (dump, mut frame, code) = fixture(Platform::LinuxArm64, &data, &[0x1180, 0x4000]);
        frame.active = true;
        let before = caller(&dump, &frame, &code).unwrap();
        assert_eq!((before.ip, before.sp), (0x4000, frame.sp + 16));
        frame.end = frame.sp + 8;
        assert!(caller(&dump, &frame, &code).is_none());
        frame.registers[30] = Some(0x4000);
        for pc in [0, 9] {
            frame.ip = code.start + pc * 4;
            let leaf = caller(&dump, &frame, &code).unwrap();
            assert_eq!((leaf.ip, leaf.sp), (0x4000, frame.sp));
        }
    }

    #[test]
    fn rejects_unknown_opcodes_and_truncated_operands() {
        assert!(arm_op(&mut &[0xdf][..]).is_none());
        assert!(arm_op(&mut &[0xe0, 0, 0][..]).is_none());
        assert!(amd_op(&mut &[1, 0x11, 1, 0][..]).is_none());
        assert!(amd_op(&mut &[1, 0x0f][..]).is_none());
    }
}
