use super::{ContractDescriptor, ExecutionManager, decode_code_pointer};
use crate::core_dump::{CoreDump, Layout, Platform, Segment};
use serde_json::json;

#[test]
fn code_pointer_keeps_the_high_28_address_bits() {
    for (unit, offset) in [
        (0x0000_5429, 0x5420),
        (0x0000_542a, 0x5424),
        (0x0000_542b, 0x5428),
        (0x0000_542c, 0x542c),
        (0xffff_fffc, 0xffff_fffc),
    ] {
        assert_eq!(
            decode_code_pointer(0x1000_0000, unit),
            Some(0x1000_0000 + offset)
        );
    }
    assert_eq!(decode_code_pointer(u64::MAX - 15, 0x5429), None);
    for low in [0, 8, 13, 14, 15] {
        assert_eq!(decode_code_pointer(0, 0x5420 | low), None);
    }
}

fn code_image(platform: Platform) -> (CoreDump, ContractDescriptor) {
    let arm = platform.is_arm64();
    let size = if arm { 8 } else { 12 };
    let descriptor = serde_json::from_value(json!({
        "address":0, "contracts":{},
        "globals":{"ExecutionManagerCodeRangeMapAddress":0x100, "GCInfoVersion":5},
        "types":{
            "RangeSectionFragment":{"RangeBegin":0,"RangeEndOpen":8,"RangeSection":16,"Next":24},
            "RangeSection":{"RangeBegin":0,"Flags":16,"R2RModule":32,"HeapList":40},
            "CodeHeapListNode":{"StartAddress":0,"EndAddress":8,"MapBase":16,"HeaderMap":24},
            "RealCodeHeader":{"GCInfo":16,"MethodDesc":24,"NumUnwindInfos":32,"UnwindInfos":36},
            "Module":{"ReadyToRunInfo":0},
            "ReadyToRunInfo":{"ReadyToRunHeader":16,"CompositeInfo":40,"RuntimeFunctions":80,
                "NumRuntimeFunctions":88,"HotColdMap":96,"NumHotColdMap":104,
                "DelayLoadMethodCallThunks":112,"EntryPointToMethodDescMap":128},
            "ReadyToRunHeader":{"MajorVersion":4},
            "HashMap":{"Buckets":0},
            "RuntimeFunction":{"!":size,"EndAddress":4,"UnwindData":size-4}
        }
    }))
    .unwrap();
    let mut bytes = vec![0u8; 0x3000];
    for (at, value) in [
        (0x100, 0x200u64),
        (0x200, 0x300),
        (0x300, 0x400),
        (0x400, 0x500),
        (0x500, 0x600),
        (0x600, 0x1000),
        (0x608, 0x2000),
        (0x610, 0x700),
        (0x618, 0x621), // The low bit also tags links between range fragments.
        (0x620, 0x2000),
        (0x628, 0x3000),
        (0x630, 0x740),
        // JIT code heap with a method at 0x1120 and a stub at 0x1180.
        (0x700, 0x1000),
        (0x710, 2),
        (0x728, 0x800),
        (0x800, 0x1100),
        (0x808, 0x1800),
        (0x810, 0x1100),
        (0x818, 0x850),
        (0x850, 0x0100_1000),
        (0x1118, 0x900),
        (0x1178, 15),
        (0x910, 0xd00),
        (0x918, 0xe00),
        (0x920, 2),
        // R2R with the entry point map on a separate composite image.
        (0x740, 0x2000),
        (0x760, 0x880),
        (0x880, 0xa00),
        (0xa10, 0xf00),
        (0xf04, 20),
        (0xa28, 0x980),
        (0x980 + 128, 0xb00),
        (0xa50, 0xc00),
        (0xa58, 4),
        (0xa60, 0x890),
        (0xa68, 2),
        (0x890, 2),
        (0xb00, 2),
        (0xb40, 0x2120),
        (0xb60, 0xe00 / 2),
    ] {
        bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }
    let mut word = |at: usize, value: u32| bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
    for (table, starts) in [
        (0x924, &[0x120, 0x140][..]),
        (0xc00, &[0x120, 0x140, 0x310, 0x340][..]),
    ] {
        for (i, &start) in starts.iter().enumerate() {
            let entry = table + i * size;
            word(entry, start);
            if !arm {
                word(entry + 4, start + 16);
            }
            word(entry + size - 4, 0x600 + i as u32 * 0x40);
        }
    }
    if arm {
        for at in [0x1600, 0x1640, 0x2640, 0x2680, 0x26c0] {
            word(at, 4 | (1 << 21) | (3 << 22) | (2 << 27));
        }
        word(0x2600, 4);
        word(0x2604, 2 | (3 << 16)); // Extended header, two scopes and three words.
    } else {
        word(0x2600, 1 | (5 << 16)); // Five codes, rounded to six.
    }
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), &bytes).unwrap();
    let layout = Layout {
        platform,
        segments: vec![Segment {
            address: 0,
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
    (
        CoreDump::open(file.path(), None, Some(layout)).unwrap(),
        descriptor,
    )
}

#[test]
fn jit_funclet_keeps_main_gc_info_and_rejects_padding_and_stubs() {
    for platform in [Platform::LinuxX64, Platform::LinuxArm64] {
        let (dump, descriptor) = code_image(platform);
        let manager = ExecutionManager::new(&dump, &descriptor);
        let b = manager.code_block(0x1148).unwrap();
        assert_eq!((b.start, b.gc_info, b.gc_version), (0x1120, 0xd00, 5));
        assert_eq!(b.unwind_base, 0x1000);
        assert_eq!(b.unwind, if platform.is_arm64() { 0x92c } else { 0x930 });
        for ip in [0x111f, 0x1130, 0x1150, 0x1180] {
            assert!(manager.code_block(ip).is_none());
        }
    }
}

#[test]
fn ready_to_run_uses_image_version_and_maps_hot_and_cold_funclets() {
    for platform in [Platform::LinuxX64, Platform::LinuxArm64] {
        let (dump, descriptor) = code_image(platform);
        let manager = ExecutionManager::new(&dump, &descriptor);
        let (size, gc) = if platform.is_arm64() {
            (8, 0x2620)
        } else {
            (12, 0x2614)
        };
        for (i, ip, offset) in [
            (0, 0x2120, 0),
            (1, 0x2148, 0x28),
            (2, 0x2310, 16),
            (3, 0x2344, 0x44),
        ] {
            let b = manager.code_block(ip).unwrap();
            assert_eq!((b.unwind_base, b.unwind), (0x2000, 0xc00 + i * size));
            assert_eq!((ip - b.start, b.gc_info, b.gc_version), (offset, gc, 4));
            assert_eq!(manager.method_at(ip, 0x740, 0), Some(0xe00));
        }
        assert!(manager.code_block(0x2350).is_none());
    }
}
