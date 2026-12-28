use crate::{
    Result,
    analysis::HeapSnapshot,
    bytes::ReadBytes,
    core_dump::{CoreDump, Platform},
    runtime::ContractDescriptor,
    symbols::{LibrarySymbols, demangle, function_name},
    type_names::{TypeNames, short},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LocationKind {
    Managed,
    Native,
    Stub,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Location {
    pub kind: LocationKind,
    pub name: String,
}
impl Location {
    pub fn display_name(&self) -> String {
        if self.kind == LocationKind::Managed {
            short(&self.name)
        } else {
            self.name.clone()
        }
    }
}
pub struct CodeMap {
    dump: Arc<CoreDump>,
    names: Arc<TypeNames>,
    symbols: Arc<LibrarySymbols>,
    descriptor: Option<ContractDescriptor>,
    executable: Vec<(u64, u64)>,
    cache: Mutex<HashMap<u64, Option<Location>>>,
}
impl HeapSnapshot {
    pub fn code_map(&self) -> Result<Arc<CodeMap>> {
        self.memo("code map", || {
            Ok(CodeMap::new(
                self.dump.clone(),
                self.names.clone(),
                self.symbols()?,
                self.runtime.as_ref().and_then(|r| r.descriptor.clone()),
            ))
        })
    }
}
impl CodeMap {
    pub fn new(
        dump: Arc<CoreDump>,
        names: Arc<TypeNames>,
        symbols: Arc<LibrarySymbols>,
        descriptor: Option<ContractDescriptor>,
    ) -> Self {
        let executable = dump
            .segments
            .iter()
            .filter(|s| s.executable)
            .map(|s| (s.address, s.end()))
            .collect();
        Self {
            dump,
            names,
            symbols,
            descriptor,
            executable,
            cache: Mutex::new(HashMap::new()),
        }
    }
    pub fn strip(&self, a: u64) -> u64 {
        if self.dump.platform == Platform::MacOSArm64 {
            a & 0x0000_7fff_ffff_ffff
        } else {
            a
        }
    }
    fn is_executable(&self, a: u64) -> bool {
        self.executable
            .partition_point(|&(start, _)| start <= a)
            .checked_sub(1)
            .is_some_and(|i| a < self.executable[i].1)
    }
    pub fn is_return_address(&self, raw: u64) -> bool {
        let a = self.strip(raw);
        if a <= 0x10000 || !self.is_executable(a) || !self.is_executable(a - 8) {
            return false;
        }
        let Some(b) = self.dump.bytes(a - 8, 8) else {
            return false;
        };
        if self.dump.platform.is_arm64() {
            let ins = b.u32(4).unwrap();
            return ins & 0xfc00_0000 == 0x9400_0000
                || ins & 0xffff_fc1f == 0xd63f_0000
                || ins & 0xfeff_f800 == 0xd63f_0800;
        }
        b[3] == 0xe8 || (2..=7).any(|k| b[8 - k] == 0xff && (b[9 - k] >> 3) & 7 == 2)
    }
    pub fn locate(&self, raw: u64) -> Option<Location> {
        let a = self.strip(raw);
        if let Some(value) = self.cache.lock().unwrap().get(&a) {
            return value.clone();
        }
        let value = self.managed(a).or_else(|| self.native(a));
        self.cache.lock().unwrap().insert(a, value.clone());
        value
    }
    fn native(&self, a: u64) -> Option<Location> {
        let name = if let Some(f) = self.symbols.function(a) {
            format!(
                "{}!{}",
                f.library,
                demangle(&f.name)
                    .map(|n| function_name(&n))
                    .unwrap_or_else(|| f.name.clone())
            )
        } else if self.dump.in_shared_cache(a) {
            format!("system library (dyld shared cache) 0x{a:x}")
        } else {
            let lib = self.symbols.library(a).map(str::to_owned).or_else(|| {
                self.dump
                    .file_mapping(a)
                    .map(|f| f.path.rsplit('/').next().unwrap_or(&f.path).into())
            })?;
            let base = self
                .dump
                .files
                .iter()
                .filter(|f| f.path.rsplit('/').next() == Some(&lib))
                .map(|f| f.start)
                .min()
                .unwrap_or(a);
            format!("{lib}+0x{:x}", a.saturating_sub(base))
        };
        Some(Location {
            kind: LocationKind::Native,
            name,
        })
    }
    fn execution_manager(&self) -> Option<ExecutionManager<'_>> {
        Some(ExecutionManager::new(&self.dump, self.descriptor.as_ref()?))
    }
    fn managed(&self, a: u64) -> Option<Location> {
        let manager = self.execution_manager()?;
        let section = manager.range_section(a)?;
        let flags = manager.word(section, "RangeSection", "Flags")?;
        let md = manager.method_at(a, section, flags);
        Some(if let Some(md) = md {
            Location {
                kind: LocationKind::Managed,
                name: self
                    .method_name(md)
                    .unwrap_or_else(|| format!("managed method 0x{md:x}")),
            }
        } else {
            Location {
                kind: LocationKind::Stub,
                name: "runtime stub".into(),
            }
        })
    }
    pub fn source(&self, raw: u64) -> Option<String> {
        let a = self.strip(raw);
        let manager = self.execution_manager()?;
        let section = manager.range_section(a)?;
        let md = manager.method_at(a, section, manager.word(section, "RangeSection", "Flags")?)?;
        let (mt, rid) = manager.token(md)?;
        self.names.method_location(mt, rid)
    }
    pub fn method_name(&self, md: u64) -> Option<String> {
        let manager = self.execution_manager()?;
        let chunk = manager.chunk(md)?;
        let mt = self
            .dump
            .u64(chunk.checked_add(manager.off("MethodDescChunk", "MethodTable").unwrap_or(0))?)?;
        if mt == 0 {
            return None;
        }
        let name = self.names.name(mt);
        let flags = self
            .dump
            .u16(md.checked_add(manager.off("MethodDesc", "Flags").unwrap_or(6))?)
            .unwrap_or(0);
        if flags & 7 == 7
            && let Some(p) = manager.pointer(md, "DynamicMethodDesc", "MethodName")
            && let Some(n) = self.dump.c_string(p, 4096)
        {
            return Some(format!("dynamic method {n}"));
        }
        let Some((_, rid)) = manager.token(md) else {
            return Some(format!("{name}.?"));
        };
        Some(format!(
            "{name}.{}",
            self.names
                .method_name(mt, rid)
                .unwrap_or_else(|| format!("method #{rid}"))
        ))
    }
}

pub(crate) struct CodeBlock {
    // For split R2R code, ip - start includes the size of the hot part.
    pub start: u64,
    pub unwind: u64,
    pub unwind_base: u64,
    pub gc_info: u64,
    pub gc_version: u32,
}

pub(crate) struct Arm64Unwind {
    pub length: u32,
    pub scopes: u64,
    pub count: u32,
    pub single: bool,
    pub words: u32,
    pub codes: u64,
}

impl Arm64Unwind {
    pub fn read(dump: &CoreDump, data: u64) -> Option<Self> {
        let header = dump.u32(data)?;
        if header & (3 << 18) != 0 {
            return None;
        }
        let length = header & 0x3ffff;
        let mut scopes = data.checked_add(4)?;
        let mut count = (header >> 22) & 31;
        let mut words = header >> 27;
        if count == 0 && words == 0 {
            let ext = dump.u32(scopes)?;
            scopes = scopes.checked_add(4)?;
            count = ext & 0xffff;
            words = (ext >> 16) & 0xff;
        }
        let single = header & (1 << 21) != 0;
        let codes = if single {
            scopes
        } else {
            scopes.checked_add(u64::from(count) * 4)?
        };
        Some(Self {
            length,
            scopes,
            count,
            single,
            words,
            codes,
        })
    }
}

pub(crate) struct ExecutionManager<'a> {
    dump: &'a CoreDump,
    descriptor: &'a ContractDescriptor,
    top_map: u64,
}

struct ReadyToRunMethod {
    info: u64,
    method_desc: u64,
    main: u64,
    unwind: u64,
    cold: Option<u64>,
}

impl<'a> ExecutionManager<'a> {
    pub fn new(dump: &'a CoreDump, descriptor: &'a ContractDescriptor) -> Self {
        let top = descriptor
            .offset("RangeSectionMap", "TopLevelData")
            .unwrap_or(0);
        let top_map = descriptor
            .globals
            .get("ExecutionManagerCodeRangeMapAddress")
            .and_then(|map| map.checked_add(top))
            .unwrap_or(0);
        Self {
            dump,
            descriptor,
            top_map,
        }
    }
    fn off(&self, kind: &str, field: &str) -> Option<u64> {
        self.descriptor.offset(kind, field)
    }
    fn global(&self, name: &str) -> Option<u64> {
        self.descriptor.globals.get(name).copied()
    }
    fn pointer(&self, base: u64, kind: &str, field: &str) -> Option<u64> {
        self.dump.u64(base.checked_add(self.off(kind, field)?)?)
    }
    fn word(&self, base: u64, kind: &str, field: &str) -> Option<u32> {
        self.dump.u32(base.checked_add(self.off(kind, field)?)?)
    }
    fn method_at(&self, a: u64, section: u64, flags: u32) -> Option<u64> {
        if flags & 4 != 0 {
            return self.precode(a);
        }
        if flags & 2 != 0 {
            let (_, header) = self.jit_header(a, section)?;
            self.pointer(header, "RealCodeHeader", "MethodDesc")
                .filter(|&md| md != 0)
        } else {
            let base = self.pointer(section, "RangeSection", "RangeBegin")?;
            Some(self.ready_to_run_method(a, section, base)?.method_desc)
        }
    }
    pub fn code_block(&self, ip: u64) -> Option<CodeBlock> {
        let section = self.range_section(ip)?;
        let flags = self.word(section, "RangeSection", "Flags")?;
        if flags & (4 | 8) != 0 {
            return None; // Range list or interpreter
        }
        let base = self.pointer(section, "RangeSection", "RangeBegin")?;
        let block = if flags & 2 != 0 {
            let (start, header) = self.jit_header(ip, section)?;
            let functions = header.checked_add(self.off("RealCodeHeader", "UnwindInfos")?)?;
            let count = self.word(header, "RealCodeHeader", "NumUnwindInfos")?;
            let size = self.off("RuntimeFunction", "!")?;
            let index = self.entry_index(
                functions,
                count,
                size,
                u32::try_from(ip.checked_sub(base)?).ok()?,
            )?;
            CodeBlock {
                start,
                unwind: functions.checked_add(u64::from(index).checked_mul(size)?)?,
                unwind_base: base,
                gc_info: self.pointer(header, "RealCodeHeader", "GCInfo")?,
                gc_version: u32::try_from(self.global("GCInfoVersion")?).ok()?,
            }
        } else {
            let method = self.ready_to_run_method(ip, section, base)?;
            let header = self.pointer(method.info, "ReadyToRunInfo", "ReadyToRunHeader")?;
            let version = self
                .dump
                .u16(header.checked_add(self.off("ReadyToRunHeader", "MajorVersion")?)?)?;
            let start = if let Some(cold) = method.cold {
                cold.checked_sub(self.function_length(base, method.main)?)?
            } else {
                base.checked_add(u64::from(self.dump.u32(method.main)?))?
            };
            CodeBlock {
                start,
                unwind: method.unwind,
                unwind_base: base,
                gc_info: self.ready_to_run_gc_info(base, method.main)?,
                gc_version: match version {
                    21.. => 5,
                    11.. => 4,
                    _ => 3,
                },
            }
        };
        // The nibble and runtime function maps also match trailing padding.
        let begin = base.checked_add(u64::from(self.dump.u32(block.unwind)?))?;
        (block.gc_info != 0
            && block.start <= ip
            && ip.checked_sub(begin)? < self.function_length(base, block.unwind)?)
        .then_some(block)
    }
    fn unwind_data(&self, base: u64, function: u64) -> Option<u64> {
        let rva = self.word(function, "RuntimeFunction", "UnwindData")?;
        if rva & 3 != 0 {
            return None;
        }
        base.checked_add(u64::from(rva))
    }
    fn function_length(&self, base: u64, function: u64) -> Option<u64> {
        if self.dump.platform.is_arm64() {
            let data = self.unwind_data(base, function)?;
            Some(u64::from(Arm64Unwind::read(self.dump, data)?.length) * 4)
        } else {
            let end = self.word(function, "RuntimeFunction", "EndAddress")?;
            Some(u64::from(end.checked_sub(self.dump.u32(function)?)?))
        }
    }
    fn ready_to_run_gc_info(&self, base: u64, function: u64) -> Option<u64> {
        // GC info follows the main function's unwind data and personality RVA.
        let data = self.unwind_data(base, function)?;
        if self.dump.platform.is_arm64() {
            let xdata = Arm64Unwind::read(self.dump, data)?;
            xdata.codes.checked_add(4 * u64::from(xdata.words) + 4)
        } else {
            let header = self.dump.u32(data)?;
            if header & 7 != 1 {
                return None;
            }
            let codes = (header >> 16) & 255;
            data.checked_add(8 + 4 * u64::from(codes.div_ceil(2)))
        }
    }
    fn precode(&self, a: u64) -> Option<u64> {
        let g = self
            .global("PlatformMetadata")?
            .checked_add(self.off("PlatformMetadata", "PrecodeMachineDescriptor")?)?;
        let page = self.word(g, "PrecodeMachineDescriptor", "StubCodePageSize")?;
        if page == 0 {
            return None;
        }
        let data = a.checked_add(page as u64)?;
        let stub_type = g
            .checked_add(self.off("PrecodeMachineDescriptor", "StubPrecodeType")?)
            .and_then(|a| self.dump.u8(a));
        let stub = stub_type.is_some()
            && self
                .dump
                .u64(data.checked_add(16)?)
                .map(|v| (v & 255) as u8)
                == stub_type;
        self.dump
            .u64(data.checked_add(if stub { 0 } else { 8 })?)
            .filter(|&md| md != 0)
    }
    fn range_section(&self, a: u64) -> Option<u64> {
        let mut map = self.top_map;
        if map == 0 {
            return None;
        }
        for level in (1..=5).rev() {
            let index = ((a >> 17) >> ((level - 1) * 8)) & 255;
            map = self.dump.u64(map.checked_add(index * 8)?)? & !1;
            if map == 0 {
                return None;
            }
        }
        for _ in 0..1000 {
            if map == 0 {
                return None;
            }
            let begin = self.pointer(map, "RangeSectionFragment", "RangeBegin")?;
            let end = self.pointer(map, "RangeSectionFragment", "RangeEndOpen")?;
            if (begin..end).contains(&a) {
                let section = self.pointer(map, "RangeSectionFragment", "RangeSection")?;
                if self
                    .pointer(section, "RangeSection", "NextForDelete")
                    .unwrap_or(0)
                    != 0
                {
                    return None;
                }
                return Some(section);
            }
            map = self.pointer(map, "RangeSectionFragment", "Next")? & !1;
        }
        None
    }
    fn jit_header(&self, a: u64, section: u64) -> Option<(u64, u64)> {
        let heap = self.pointer(section, "RangeSection", "HeapList")?;
        if heap == 0 {
            return None;
        }
        let start = self.pointer(heap, "CodeHeapListNode", "StartAddress")?;
        let end = self.pointer(heap, "CodeHeapListNode", "EndAddress")?;
        if a < start || a > end {
            return None;
        }
        let code = self.find_method_code(
            self.pointer(heap, "CodeHeapListNode", "MapBase")?,
            self.pointer(heap, "CodeHeapListNode", "HeaderMap")?,
            a,
        )?;
        let header = self.dump.u64(code.checked_sub(8)?)?;
        (header > self.global("StubCodeBlockLast").unwrap_or(15)).then_some((code, header))
    }
    fn find_method_code(&self, map_base: u64, map_start: u64, pc: u64) -> Option<u64> {
        let unit = |index: u64| self.dump.u32(map_start.checked_add(index / 8 * 4)?);
        let absolute = |index: u64, nibble: u32| {
            map_base
                .checked_add(index.checked_mul(32)?)?
                .checked_add(nibble.checked_sub(1)? as u64 * 4)
        };
        let decode = |unit| decode_code_pointer(map_base, unit);
        let relative = pc.checked_sub(map_base)?;
        let mut index = relative / 32;
        let byte_index = ((relative & 31) / 4) as u32 + 1;
        let mut t = unit(index)?;
        if t & 15 > 8 {
            return decode(t);
        }
        t >>= 28 - (index & 7) as u32 * 4;
        if t & 15 != 0 && t & 15 <= byte_index {
            return absolute(index, t & 15);
        }
        t >>= 4;
        if t != 0 {
            index = index.checked_sub(1)?;
            while t & 15 == 0 {
                t >>= 4;
                index = index.checked_sub(1)?;
            }
            return absolute(index, t & 15);
        }
        index = (index & !7).checked_sub(1)?;
        let mut u = unit(index)?;
        if u == 0 {
            return None;
        }
        if u & 15 > 8 {
            return decode(u);
        }
        while index != 0 && u & 15 == 0 {
            u >>= 4;
            index -= 1;
        }
        absolute(index, u & 15)
    }
    // Both RUNTIME_FUNCTIONs and cold/hot pairs are ordered by their first DWORD.
    fn entry_index(&self, table: u64, count: u32, size: u64, key: u32) -> Option<u32> {
        if count == 0 || count > 16_000_000 {
            return None;
        }
        let (mut lo, mut hi) = (0, count);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self
                .dump
                .u32(table.checked_add(u64::from(mid).checked_mul(size)?)?)?
                <= key
            {
                lo = mid + 1
            } else {
                hi = mid
            }
        }
        lo.checked_sub(1)
    }
    fn ready_to_run_method(&self, a: u64, section: u64, base: u64) -> Option<ReadyToRunMethod> {
        let module = self.pointer(section, "RangeSection", "R2RModule")?;
        if module == 0 {
            return None;
        }
        let info = self.pointer(module, "Module", "ReadyToRunInfo")?;
        if info == 0 {
            return None;
        }
        let rva = u32::try_from(a.checked_sub(base)?).ok()?;
        let thunks = self.pointer(info, "ReadyToRunInfo", "DelayLoadMethodCallThunks")?;
        if thunks != 0 {
            let start = self.word(thunks, "ImageDataDirectory", "VirtualAddress")?;
            if rva >= start && rva - start < self.word(thunks, "ImageDataDirectory", "Size")? {
                return None;
            }
        }
        let functions = self.pointer(info, "ReadyToRunInfo", "RuntimeFunctions")?;
        let count = self.word(info, "ReadyToRunInfo", "NumRuntimeFunctions")?;
        let size = self.off("RuntimeFunction", "!")?;
        let function = |index: u32| functions.checked_add(u64::from(index).checked_mul(size)?);
        let mut index = self.entry_index(functions, count, size, rva)?;
        let unwind = function(index)?;
        let mut cold = None;
        let pairs = self.word(info, "ReadyToRunInfo", "NumHotColdMap")? / 2;
        if pairs != 0 {
            let table = self.pointer(info, "ReadyToRunInfo", "HotColdMap")?;
            if index >= self.dump.u32(table)? {
                let pair = self.entry_index(table, pairs, 8, index)?;
                let pair = table.checked_add(u64::from(pair) * 8)?;
                let first = function(self.dump.u32(pair)?)?;
                cold = Some(base.checked_add(u64::from(self.dump.u32(first)?))?);
                index = self.dump.u32(pair.checked_add(4)?)?;
                if index >= count {
                    return None;
                }
            }
        }
        let composite = self.pointer(info, "ReadyToRunInfo", "CompositeInfo")?;
        let map =
            composite.checked_add(self.off("ReadyToRunInfo", "EntryPointToMethodDescMap")?)?;
        // Only the main function has an entry. The following records are funclets.
        for _ in 0..64 {
            let main = function(index)?;
            let begin = base.checked_add(u64::from(self.dump.u32(main)?))?;
            if let Some(method_desc) = self.hash_lookup(map, begin) {
                return Some(ReadyToRunMethod {
                    info,
                    method_desc,
                    main,
                    unwind,
                    cold,
                });
            }
            index = index.checked_sub(1)?;
        }
        None
    }
    fn hash_lookup(&self, map: u64, raw_key: u64) -> Option<u64> {
        let buckets = self.pointer(map, "HashMap", "Buckets")?;
        if buckets == 0 {
            return None;
        }
        let size = self.dump.u32(buckets)?;
        if !(2..=16_000_000).contains(&size) {
            return None;
        }
        let mask = self
            .global("HashMapValueMask")
            .unwrap_or(0x7fff_ffff_ffff_ffff);
        let slots = self.global("HashMapSlotsPerBucket").unwrap_or(4);
        let bucket_size = self.off("Bucket", "!").unwrap_or(64);
        let values = self.off("Bucket", "Values").unwrap_or(32);
        if slots > 1024 || bucket_size < slots * 8 {
            return None;
        }
        let key = if raw_key > 1 { raw_key } else { raw_key + 100 };
        let mut seed = (key >> 2) as u32;
        let increment = 1 + ((key >> 5) as u32).wrapping_add(1) % (size - 1);
        let first = buckets.checked_add(bucket_size)?;
        for _ in 0..size {
            let bucket = first.checked_add(bucket_size.checked_mul((seed % size) as u64)?)?;
            for s in 0..slots {
                if self.dump.u64(bucket.checked_add(s * 8)?) == Some(key) {
                    return Some(
                        (self
                            .dump
                            .u64(bucket.checked_add(values)?.checked_add(s * 8)?)?
                            & mask)
                            << 1,
                    );
                }
            }
            seed = seed.wrapping_add(increment);
            if self.dump.u64(bucket.checked_add(values)?)? & !mask == 0 {
                break;
            }
        }
        None
    }
    fn chunk(&self, md: u64) -> Option<u64> {
        let size = self.off("MethodDescChunk", "!")?;
        let align = self.global("MethodDescAlignment")?;
        let index = self
            .dump
            .u8(md.checked_add(self.off("MethodDesc", "ChunkIndex").unwrap_or(2))?)?;
        md.checked_sub(size)?
            .checked_sub((index as u64).checked_mul(align)?)
    }
    fn token(&self, md: u64) -> Option<(u64, usize)> {
        let chunk = self.chunk(md)?;
        let mt = self
            .dump
            .u64(chunk.checked_add(self.off("MethodDescChunk", "MethodTable").unwrap_or(0))?)?;
        if mt == 0
            || self
                .dump
                .u16(md.checked_add(self.off("MethodDesc", "Flags").unwrap_or(6))?)
                .unwrap_or(0)
                & 7
                == 7
        {
            return None;
        }
        let bits = self
            .global("MethodDescTokenRemainderBitCount")
            .unwrap_or(12);
        if bits > 24 {
            return None;
        }
        let remainder = self.dump.u16(
            md.checked_add(
                self.off("MethodDesc", "Flags3AndTokenRemainder")
                    .unwrap_or(0),
            )?,
        )? as u32;
        let range = self.dump.u16(
            chunk.checked_add(
                self.off("MethodDescChunk", "FlagsAndTokenRange")
                    .unwrap_or(18),
            )?,
        )? as u32;
        Some((
            mt,
            (((range & (0xff_ffff >> bits)) << bits) | (remainder & (0xff_ffff >> (24 - bits))))
                as usize,
        ))
    }
}

fn decode_code_pointer(base: u64, unit: u32) -> Option<u64> {
    let low = unit & 15;
    if !(9..=12).contains(&low) {
        return None;
    }
    base.checked_add(u64::from((unit & !15) + ((low - 9) << 2)))
}

#[cfg(test)]
mod tests;
