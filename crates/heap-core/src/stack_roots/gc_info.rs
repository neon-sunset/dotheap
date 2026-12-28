//! CoreCLR GCInfo v4/v5, following the cDAC GCInfoDecoder and the native Unix ABIs.

use crate::core_dump::{CoreDump, Cursor};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Base {
    Sp,
    CallerSp,
    Register(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Location {
    Register(usize),
    Stack(Base, i32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Slot {
    pub(super) location: Location,
    pub(super) interior: bool,
}

#[derive(Debug)]
pub(super) struct Live {
    pub(super) slots: Vec<Slot>,
    pub(super) scratch_size: u32,
}

pub(super) fn decode(
    dump: &CoreDump,
    address: u64,
    version: u32,
    offset: u32,
    active: bool,
) -> Option<Live> {
    let mut cursor = Cursor::new(dump, true);
    let byte = |i: usize| cursor.u8(address.checked_add(i as u64)?);
    Bits { byte, pos: 0 }.decode(dump.platform.is_arm64(), version, offset, active)
}

// Limit work on corrupt tables. GCInfo has no enclosing byte count.
const MAX_ENTRIES: u32 = 1 << 16;

struct Bits<F> {
    byte: F,
    pos: usize,
}

impl<F: FnMut(usize) -> Option<u8>> Bits<F> {
    fn take(&mut self, width: u32) -> Option<u32> {
        if width > 32 {
            return None;
        }
        let mut value = 0;
        let mut shift = 0;
        while shift < width {
            let bit = (self.pos % 8) as u32;
            let n = (8 - bit).min(width - shift);
            let byte = (self.byte)(self.pos / 8)?;
            value |= ((u32::from(byte) >> bit) & ((1 << n) - 1)) << shift;
            self.pos += n as usize;
            shift += n;
        }
        Some(value)
    }

    fn bit_at(&mut self, pos: usize) -> Option<bool> {
        Some((self.byte)(pos / 8)? & (1 << (pos % 8)) != 0)
    }

    fn bit(&mut self) -> Option<bool> {
        let value = self.bit_at(self.pos)?;
        self.pos += 1;
        Some(value)
    }

    // Low groups first, with a continuation bit above each group.
    fn var(&mut self, base: u32, signed: bool) -> Option<i64> {
        let mut value = 0i64;
        let mut shift = 0;
        while shift < 32 {
            let group = self.take(base + 1)?;
            value |= i64::from(group & ((1 << base) - 1)) << shift;
            shift += base;
            if group < (1 << base) {
                if signed && group >= (1 << (base - 1)) {
                    value -= 1 << shift;
                }
                return Some(value);
            }
        }
        None
    }

    fn uint(&mut self, base: u32) -> Option<u32> {
        self.var(base, false)?.try_into().ok()
    }

    fn int(&mut self, base: u32) -> Option<i32> {
        self.var(base, true)?.try_into().ok()
    }

    fn decode(&mut self, arm64: bool, version: u32, offset: u32, active: bool) -> Option<Live> {
        if !matches!(version, 4 | 5) || (arm64 && !offset.is_multiple_of(4)) {
            return None;
        }
        // Call sites are encoded at the return PC, in instruction units on arm64.
        let offset = if arm64 { offset / 4 } else { offset };
        let fat = self.bit()?;
        let flags = if fat {
            self.take(10)?
        } else {
            self.take(1)? << 6
        };
        let length = self.uint(8)?;
        // Varargs need a separate argument scan. Bits 1 and 3 are reserved.
        if flags & 0xb != 0 || offset >= length {
            return None;
        }
        if flags & 0x34 != 0 {
            self.uint(5)?; // prolog for GS cookie or generic context
        }
        if flags & 4 != 0 {
            self.uint(3)?; // epilog
            self.int(6)?; // GS cookie slot
        }
        if flags & 0x30 != 0 {
            self.int(6)?; // generic context slot
        }
        let frame = if flags & 0x40 != 0 {
            let reg = if fat {
                self.uint(if arm64 { 2 } else { 3 })?
            } else {
                0
            };
            let reg = reg ^ if arm64 { 29 } else { 5 };
            if !valid_register(reg, arm64) {
                return None;
            }
            Some(Base::Register(reg as usize))
        } else {
            None
        };
        if flags & 0x100 != 0 {
            self.uint(4)?; // EnC preserved area
            if arm64 {
                self.uint(4)?; // fixed frame size
            }
        }
        if flags & 0x200 != 0 {
            self.int(6)?; // reverse P/Invoke frame
        }
        let scratch_size = if fat {
            self.uint(3)?.checked_mul(8)?
        } else {
            0
        };
        let points = self.uint(if arm64 { 3 } else { 2 })?;
        let ranges = if fat { self.uint(1)? } else { 0 };

        let state = self.state(points, ranges, length, offset, active)?;
        let (mut slots, tracked) = self.slots(arm64, frame)?;
        if tracked > 0 {
            let live = match state {
                State::Untracked if points > 0 => vec![false; tracked],
                State::Untracked => return None,
                State::Call { index, points } => self.call(index, points, tracked)?,
                State::Range { position, total } => self.chunk(position, total, tracked)?,
            };
            let mut live = live.into_iter();
            slots.retain(|slot| {
                // Untracked slots follow all tracked slots and have no live bits.
                live.next().unwrap_or(true)
                    && (active
                        || match slot.location {
                            Location::Register(reg) if arm64 => matches!(reg, 19..=28),
                            Location::Register(reg) => matches!(reg, 3 | 5 | 12..=15),
                            Location::Stack(..) => true,
                        })
            });
        }
        Some(Live {
            slots,
            scratch_size,
        })
    }

    fn state(
        &mut self,
        points: u32,
        ranges: u32,
        length: u32,
        offset: u32,
        active: bool,
    ) -> Option<State> {
        // The encoder emits either call sites or interruptible ranges.
        Some(match (points, ranges) {
            (0..=MAX_ENTRIES, 0) => {
                let width = u32::BITS - (length - 1).leading_zeros();
                let mut previous = None;
                let mut index = None;
                for i in 0..points {
                    let pc = self.take(width)?;
                    if pc >= length || previous.is_some_and(|prev| pc <= prev) {
                        return None;
                    }
                    previous = Some(pc);
                    if pc == offset {
                        index = Some(i);
                    }
                }
                match index {
                    Some(index) => State::Call { index, points },
                    // The JIT can omit calls with no live tracked slots.
                    // See GcInfoDecoder::CouldBeSafePoint.
                    None if !active => State::Untracked,
                    None => return None,
                }
            }
            (0, 1..=MAX_ENTRIES) => {
                // Chunk offsets concatenate the interruptible ranges without gaps.
                let mut end = 0u32;
                let mut total = 0;
                let mut position = None;
                for _ in 0..ranges {
                    let start = end.checked_add(self.uint(6)?)?;
                    let len = self.uint(6)?.checked_add(1)?;
                    end = start.checked_add(len)?;
                    if end > length {
                        return None;
                    }
                    if (start..end).contains(&offset) {
                        position = Some(total + (offset - start));
                    }
                    total += len;
                }
                State::Range {
                    position: position?,
                    total,
                }
            }
            _ => return None,
        })
    }

    fn slots(&mut self, arm64: bool, frame: Option<Base>) -> Option<(Vec<Slot>, usize)> {
        let registers = if self.bit()? {
            self.uint(if arm64 { 3 } else { 2 })?
        } else {
            0
        };
        let (stack, untracked) = if self.bit()? {
            (self.uint(2)?, self.uint(1)?)
        } else {
            (0, 0)
        };
        let tracked = registers.checked_add(stack)?;
        let total = tracked.checked_add(untracked)?;
        if total > MAX_ENTRIES {
            return None;
        }
        let mut slots = Vec::with_capacity(total as usize);
        // A zero flag starts delta encoding for the rest of that slot group.
        let mut reg = 0u32;
        let mut flags = 0;
        for i in 0..registers {
            if i == 0 || flags != 0 {
                reg = self.uint(3)?;
                flags = self.take(2)?;
            } else {
                reg = reg.checked_add(self.uint(2)?)?.checked_add(1)?;
            }
            if !valid_register(reg, arm64) {
                return None;
            }
            slots.push(Slot {
                location: Location::Register(reg as usize),
                interior: flags & 1 != 0,
            });
        }
        for count in [stack, untracked] {
            let mut offset = 0i32;
            for i in 0..count {
                let base = match self.take(2)? {
                    0 => Base::CallerSp,
                    1 => Base::Sp,
                    2 => frame?,
                    _ => return None,
                };
                if i == 0 || flags != 0 {
                    offset = self.int(6)?;
                    flags = self.take(2)?;
                } else {
                    offset = offset.checked_add_unsigned(self.uint(4)?)?;
                }
                slots.push(Slot {
                    location: Location::Stack(base, offset.checked_mul(8)?),
                    interior: flags & 1 != 0,
                });
            }
        }
        Some((slots, tracked as usize))
    }

    fn call(&mut self, index: u32, points: u32, tracked: usize) -> Option<Vec<bool>> {
        if !self.bit()? {
            self.pos += index as usize * tracked;
            return (0..tracked).map(|_| self.bit()).collect();
        }
        let width = self.uint(3)?.checked_add(1)?;
        let table = self.pos;
        self.pos += index as usize * width as usize;
        let offset = self.take(width)?;
        self.pos = (table + points as usize * width as usize).next_multiple_of(8) + offset as usize;
        self.vector(tracked)
    }

    fn chunk(&mut self, position: u32, total: u32, tracked: usize) -> Option<Vec<bool>> {
        let chunks = total.div_ceil(64);
        let target = position / 64;
        let width = self.uint(3)?;
        if chunks > MAX_ENTRIES || width > 32 {
            return None;
        }
        let table = self.pos;
        let mut chunk = target;
        let pointer = loop {
            self.pos = table + chunk as usize * width as usize;
            let pointer = self.take(width)?;
            if pointer != 0 {
                break pointer;
            }
            if chunk == 0 || width == 0 {
                return Some(vec![false; tracked]);
            }
            chunk -= 1;
        };
        self.pos =
            (table + chunks as usize * width as usize).next_multiple_of(8) + pointer as usize - 1;
        let mut live = self.vector(tracked)?;
        let count = live.iter().filter(|&&bit| bit).count();
        if count == 0 {
            return None;
        }
        // Candidate slots have one final-state bit each, then per-slot changes.
        // Undo changes after the requested PC. Empty chunks inherit the previous end state.
        let mut final_pos = self.pos;
        self.pos += count;
        for slot in live.iter_mut().filter(|v| **v) {
            *slot = self.bit_at(final_pos)?;
            final_pos += 1;
            if chunk == target {
                let mut previous = 0;
                while self.bit()? {
                    let change = self.take(6)?;
                    if change <= previous {
                        return None;
                    }
                    previous = change;
                    *slot ^= change > position % 64;
                }
            }
        }
        Some(live)
    }

    fn vector(&mut self, tracked: usize) -> Option<Vec<bool>> {
        if !self.bit()? {
            return (0..tracked).map(|_| self.bit()).collect();
        }
        // RLE starts with a possibly empty skip. The second bit swaps the
        // group widths used for skips and runs.
        let mut base = if self.bit()? { 2 } else { 4 };
        let mut live = vec![false; tracked];
        let mut start = self.uint(base)? as usize;
        let mut value = true;
        while start < tracked {
            base = 6 - base;
            let end = start + self.uint(base)? as usize + 1;
            live.get_mut(start..end)?.fill(value);
            value = !value;
            start = end;
        }
        (start == tracked).then_some(live)
    }
}

fn valid_register(reg: u32, arm64: bool) -> bool {
    if arm64 {
        reg <= 30 && reg != 18 // x18 is reserved.
    } else {
        reg <= 15 && reg != 4 // RSP has its own slot base.
    }
}

enum State {
    Untracked,
    Call { index: u32, points: u32 },
    Range { position: u32, total: u32 },
}

#[cfg(test)]
mod tests {
    use super::*;
    use Location::{Register, Stack};

    fn read(bytes: &[u8], arm64: bool, version: u32, offset: u32, active: bool) -> Option<Live> {
        Bits {
            byte: |i| bytes.get(i).copied(),
            pos: 0,
        }
        .decode(arm64, version, offset, active)
    }

    fn locations(bytes: &[u8], offset: u32) -> Vec<Location> {
        read(bytes, false, 5, offset, false)
            .unwrap()
            .slots
            .into_iter()
            .map(|s| s.location)
            .collect()
    }

    #[test]
    fn arm64_call_and_native_transition_slots_match_dac() {
        // ARM64 GCInfo captured from the demo. Offsets below are byte offsets.
        let call = [0x52, 0x10, 0x35, 0x87, 0x95, 0x04];
        let live = read(&call, true, 5, 40, false).unwrap();
        assert_eq!(
            live.slots,
            [Slot {
                location: Register(19),
                interior: true
            }]
        );
        assert!(read(&call, true, 5, 41, false).is_none());

        let frame = |offset| Slot {
            location: Stack(Base::Register(29), offset),
            interior: false,
        };
        let no_points = [0x3a, 0x00, 0x61, 0x0e, 0x50, 0x00];
        assert_eq!(
            read(&no_points, true, 4, 48, false).unwrap().slots,
            [frame(24), frame(40)]
        );
        // One tracked call at 44. At the native transition only FP+24 remains.
        let transition = [0x4e, 0x88, 0x35, 0x22, 0xc0, 0x01, 0x02];
        assert_eq!(
            read(&transition, true, 5, 68, false).unwrap().slots,
            [frame(24)]
        );
        assert!(read(&transition, true, 5, 68, true).is_none());
    }

    #[test]
    fn x64_direct_calls_skip_scratch_registers_after_selecting_the_bitmap() {
        // Fat header with cookie, generic context, EnC and reverse P/Invoke slots.
        let data = [
            0xa9, 0x06, 0x73, 0x0c, 0xf5, 0xc7, 0x83, 0xb1, 0x23, 0x01, 0x01, 0xd6, 0x65, 0x34,
            0xf0, 0xb2, 0x47, 0x47, 0x9f, 0x0e, 0x06,
        ];
        let live = read(&data, false, 4, 16, true).unwrap();
        assert_eq!(live.scratch_size, 32);
        assert_eq!(live.slots[0].location, Register(6));
        assert!(live.slots[2].interior);
        let pinned = Stack(Base::Register(5), -16);
        assert_eq!(
            locations(&data, 16),
            [Register(12), Stack(Base::CallerSp, -32), pinned]
        );
        assert_eq!(
            locations(&data, 64),
            [Stack(Base::Register(5), -24), Stack(Base::Sp, 32), pinned]
        );
    }

    #[test]
    fn indirect_calls_share_a_byte_aligned_pool_of_bitmaps_and_runs() {
        // Six SP-relative slots. The second vector begins seven bits into the pool.
        let data = [
            0x80, 0x10, 0xc2, 0x3a, 0x14, 0xa0, 0x50, 0x28, 0x14, 0x0a, 0x05, 0x07, 0x92, 0x25,
            0x00,
        ];
        let sp = |offset| Stack(Base::Sp, offset);
        assert_eq!(locations(&data, 8), [sp(8), sp(32)]);
        assert_eq!(locations(&data, 24), [sp(24), sp(32), sp(40)]);
        for len in 0..data.len() {
            assert!(read(&data[..len], false, 4, 24, false).is_none());
        }
    }

    #[test]
    fn interruptible_ranges_concatenate_across_gaps_and_inherit_state_in_empty_chunks() {
        // Ranges [8,32) and [48,152). RBX starts at 18. SP+8 lives from 23 through 48.
        let data = [
            0x01, 0x00, 0x05, 0x30, 0xc4, 0x05, 0x72, 0x0e, 0xcc, 0x30, 0x14, 0x20, 0x02, 0x81,
            0x54, 0xf1, 0x99, 0x01,
        ];
        assert!(locations(&data, 17).is_empty());
        assert_eq!(locations(&data, 18), [Register(3)]);
        assert_eq!(locations(&data, 23), [Register(3), Stack(Base::Sp, 8)]);
        assert!(read(&data, false, 5, 32, false).is_none());
        assert_eq!(locations(&data, 48), [Register(3), Stack(Base::Sp, 8)]);
        assert_eq!(locations(&data, 49), [Register(3)]);
        assert_eq!(locations(&data, 151), [Register(3)]);
        assert!(read(&data, false, 5, 152, false).is_none());
    }

    #[test]
    fn reject_unsupported_versions_and_corrupt_data() {
        let data = [0x3a, 0x00, 0x61, 0x0e, 0x50, 0x00];
        for version in [3, 6] {
            assert!(read(&data, true, version, 48, false).is_none());
        }
        assert!(read(&[0xfe; 20], true, 5, 0, false).is_none());
        assert!(read(&[0; 10], false, 4, 0, false).is_none());
        // RLE skip of 7 slots in a 6-slot vector.
        assert!(
            Bits {
                byte: |_| Some(0x1d),
                pos: 0
            }
            .vector(6)
            .is_none()
        );
    }
}
