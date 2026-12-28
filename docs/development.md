# Development

See [Build](../README.md#build) for CLI and Viewer builds. Run the commands below from the repository
root. The script checks need Python 3 and the `zstd` command; the Swift tests run on macOS.

## Tests

Run the Rust suite on each supported platform:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
```

Rebuild the bridge before Swift tests:

```sh
scripts/build-bridge.sh debug
swift test
```

The bridge script also prepares `swift build`. Its default profile is `release`.

Build the CLI before running the file-format and command checks:

```sh
cargo build --release --locked -p dotheap
python3 scripts/check-heap-contract.py target/release/dotheap
python3 scripts/check-core-headers.py target/release/dotheap
python3 scripts/check-compressed-core.py target/release/dotheap
python3 scripts/check-runtime-dump.py target/release/dotheap
```

On Linux, check live capture while mappings, files and threads change:

```sh
cargo build --release --locked -p heap-core --example live_dump_checks
sudo python3 Tests/LiveDump/check.py target/release/examples/live_dump_checks --cancellation
```

Synthetic tests cover Satori layouts, CoreCLR workstation and server heaps on x64 and arm64,
GC reference slots, finalization, dependent handles, dominators, metadata, compressed storage,
cache recovery and CLI output. Capture tests also truncate or remove mapped files, replace or
terminate the target, race output creation, and cancel capture.

## Real dumps and comparisons

`demo/` creates known managed and native allocations for `scripts/check-demo.sh`. A self-contained
publish (`dotnet publish demo -r <rid> --self-contained`) selects Satori through the
`PublishWithSatoriGC` SDK; other builds use stock CoreCLR. CI checks stock workstation GC, stock
server GC and Satori dumps on Linux, plus cross-platform reading. `scripts/check-while-running.py`
checks capture of a process that keeps writing memory.

To compare builds, record a reference and replay its commands with the candidate. Replay uses the
same addresses, type names, thread IDs and limits. Keep the cache directories separate:

```sh
python3 scripts/record-outputs.py ./reference core.dmp before --limit 0 -- --cache ./cache-before
python3 scripts/record-outputs.py ./candidate core.dmp after --cases before/commands.json -- --cache ./cache-after
python3 scripts/compare-outputs.py before after
```

The comparison checks every JSON value and array order. It prints the paths of differences and
returns a nonzero status if any differ. `times.txt` records command durations separately.
Recordings contain data from the dump and must be kept private.

To measure cache construction and reopening, use an isolated cache directory:

```sh
cargo run --release --locked -p heap-core --example cache_benchmark -- core.dmp ./benchmark-cache
```

The output separates heap and graph loading, native analysis and ownership analysis, and includes
cache disk use. Repeat the command to measure reopening. OS file caching affects the timings.

## .NET version compatibility

The 10.0.0–10.0.13 releases were checked against the corresponding release tags in
[dotnet/runtime](https://github.com/dotnet/runtime/compare/v10.0.0...v10.0.13) and
[dotnet/aspnetcore](https://github.com/dotnet/aspnetcore/compare/v10.0.0...v10.0.13).
The comparison covered 60 source files at every tag:

- Kestrel's request-state and HTTP-method enums are unchanged. The fields used for request and
  connection analysis remain compatible. The HTTP/3 abort field added in 10.0.13 does not affect
  request analysis, which reads fields by name.
- GC diagnostic variable and offset tables, GC descriptors, handle-table layouts, and the object,
  MethodTable, EEClass and FieldDesc fields used by Dotheap remain compatible. Changes to GC and
  thread internals are covered by the dump's GC offset tables and cDAC descriptor.
- Changes to managed socket and thread-pool scheduling internals preserve the fields Dotheap
  reads. Managed field offsets come from the dump, so adding or moving a field does not require
  a fixed-offset update in Dotheap.

.NET 10.0.0 uses a `10.0.0-rtm.…` informational version for CoreLib. This is a release build;
Dotheap normalizes the RTM suffix, as it does servicing-build suffixes. Preview and RC suffixes
remain unsupported.

The public 10.0.14 source tags still pointed to 10.0.13 when support was added. Checks used the
released macOS arm64 binaries: `SocketAsyncEventArgs` fields match 10.0.0, and captured heaps
preserve retained objects, strong GC handles, active Kestrel requests, HttpClient requests and
pending socket receives. The same dump checks pass on 10.0.0, including cached version reporting.

Dotheap accepts stable 10.0.x and 11.0.x releases. The patch number alone does not select
a layout. The following checks cover the [runtime](https://github.com/dotnet/runtime/compare/v10.0.14...v10.0.16)
and [ASP.NET Core](https://github.com/dotnet/aspnetcore/compare/v10.0.14...v10.0.16)
servicing changes since 10.0.14.

- 10.0.15 corrected GC lock wait accounting and thread-static slot selection. The Kestrel
  memory pool factory changed how it obtains its time provider.
- 10.0.16 changed GC card-table bookkeeping and collectible thread-static slot reuse.
  Kestrel changed request-target validation, abort handling and HTTP/2 flow control. The
  request stage and method values used by the analyzer stayed the same.
- 11.0.1 changed [socket address buffer reuse](https://github.com/dotnet/runtime/compare/v11.0.0...v11.0.1)
  and [Kestrel abort handling](https://github.com/dotnet/aspnetcore/compare/v11.0.0...v11.0.1).
  The fields used to recognize active requests and pending socket operations stayed compatible.

Real-dump tests cover .NET 10.0.0, 10.0.1, 10.0.9, 10.0.12–10.0.16 and 11.0.0–11.0.1,
and ASP.NET Core on those releases except 10.0.9. The macOS arm64 checks on 10.0.15, 10.0.16,
11.0.0 and 11.0.1 include a live Kestrel request, an HttpClient waiting for its response,
and suspended task and channel reads. To repeat the .NET 11 check, install the .NET 11 SDK
and run the following command.

```sh
python3 Tests/RuntimeAsync/check.py target/release/dotheap
```

When checking a new runtime, compare the GC and cDAC contracts, managed fields and enum
values as well as the reports. The .NET 11 changes include direct thread links, managed
monitor locks, multicast delegate wrappers, socket event trees and runtime async frames.
[Satori layouts](analysis.md#satori-layouts-and-region-contents) are detected separately.
Satori packages can report a CoreLib version ending in `-ci`. Dotheap accepts this suffix
only for structurally identified Satori heaps.

The Satori source comparison covers [10.0-based at 3927d2604037](https://github.com/VSadov/Satori/tree/3927d26040372a6d5554c34adaab0b3eebc7a0f8)
and [main at a0c89010835a](https://github.com/VSadov/Satori/tree/a0c89010835a). Check the
package symbols too. In `10.0.17-satori.52135470794.1`, the region layout matches the swept
occupancy layout on `main` even though the checked `10.0-based` source still uses the previous layout.

### Checking stack roots

For a suspected stale stack word, compare the slot address with `ISOSDacInterface::GetStackReferences`
from the matching DAC. Check the thread context, frame bounds and `ISOSStackRefEnum::EnumerateErrors`
before interpreting an absent slot. The heap verifier checks object layouts and references.
It cannot establish which stack slots are live.

The [ExecutionManager](https://github.com/dotnet/runtime/blob/v11.0.1/docs/design/datacontracts/ExecutionManager.md),
[StackWalk](https://github.com/dotnet/runtime/blob/v11.0.1/docs/design/datacontracts/StackWalk.md)
and [GCInfo](https://github.com/dotnet/runtime/blob/v11.0.1/docs/design/datacontracts/GCInfo.md)
contracts describe how to resolve a PC, unwind the managed frame and enumerate its live slots.
For register roots, compare the register number and value at the reporting frame. The physical
save slot may be several frames below it. For stack roots, compare the address, value and
interior flag, including null slots. Compare both ways to catch missing and extra references.

The initial comparison matched 2,463 slot records in 1,259 managed frames across five demo dumps.
Those covered stock .NET 10.0.15 and 11.0.1 on Linux x64, and stock .NET 10.0.16, 11.0.1 and
`11.0.2-satori.52135471084.1` on macOS arm64. In the Satori dump, a word in the optimized
`Main` frame pointed to the response dictionary's internal table. GCInfo excluded that word,
bringing the dictionary's retained size from 40 to 180,640,632 bytes.

The .NET 11 probe above keeps both a live local and an integer copy of a pinned array address
on the stack. It checks that the local remains live and the array still contributes to its
owner's retained size.

## Code and packaging

`crates/heap-core` owns dump parsing, analysis, caches and capture. `crates/dotheap` provides CLI
arguments and output. `crates/heap-bridge` exposes snapshot and query APIs through a generated C
ABI. `Sources/RustHeapCore` projects Rust storage into Swift, and `Sources/HeapCoreBridge` adapts
it for the SwiftUI Viewer. See [Swift and Rust interop](interop.md) for ownership, generated files
and bridge validation.

The workflows in `.github/workflows/` contain platform build and packaging steps. Release archives
and the Viewer include the [project license](../LICENSE) and
[third-party notices](../THIRD-PARTY-NOTICES.txt). After dependency updates, refresh the notices with:

```sh
python3 scripts/generate-notices.py
```

`third-party/` also records the Rust 1.94 standard library, LLVM runtime, musl and Swift
notices used for release builds, and the .NET/Satori source acknowledgments. Update these
when changing release toolchains. Runtime layouts, GC descriptors and metadata formats are
read from the dump using compatibility code in `heap-core`; Dotheap does not bundle .NET or Satori.

## Releases

1. Update the workspace version in `Cargo.toml` and the workspace entries in `Cargo.lock`.
2. Merge the changes and wait for CI to pass on that commit.
3. Tag that commit `v<version>`. The release workflow requires passing CI on the same commit
   and creates a draft release with source, binaries, license notices and `SHA256SUMS`.
4. Check the packaged binaries, the source-built Homebrew install and the release notes.
   Publish the draft using those same artifacts.
5. Update the version and source archive checksum in the Homebrew cask.

The macOS Homebrew cask downloads the versioned source archive, runs `scripts/build-macos.sh`,
installs the Viewer in `/Applications`, and links the CLI into Homebrew's `bin` directory.
Homebrew manages upgrades and removal of both. Rust and Swift build directories are removed
after installation. Xcode 16 or later is required. Locally built apps use an ad-hoc signature;
downloadable macOS binaries are not notarized.

The README screenshot uses `demo/` dumps: stock GC on Linux at the top, Satori on macOS at the
bottom. `scripts/shoot.sh` captures the Viewer; `scripts/make-collage.swift` combines the images.
