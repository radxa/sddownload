# sddownload

Native Rust implementation of the SemiDrive PyDownload CLI. Easyboot, USB
fastboot, checksums, image handling, and ADB authentication run in process.
The program does not launch the bundled Python, easyboot, fastboot, or adb
executables.

J-Link support is intentionally omitted. PACs can be extracted and inspected,
but downloads whose selected FDA loader is ELF are rejected. Use
`--verify-first` to detect unsupported loaders before USB
discovery or ADB reboot. No SEGGER SDK is needed.

## Build with Nix

From this directory:

```sh
nix build "path:$PWD"
./result/bin/sddownload --help
```

The explicit `path:` form also works before the files in this new repository
have been added to Git. Once tracked, ordinary `nix build` works as well.
`flake.lock` pins nixpkgs and `Cargo.lock` pins Rust dependencies.

For a standalone Linux binary, run `nix build .#sddownload-static` on x86-64
or ARM64. Copy `result/bin/sddownload` to a Linux machine of the same
architecture. It links musl and libusb statically, so the destination needs
neither Nix nor a separate libusb installation. GitHub Actions uses this build
for both Linux artifacts. After extracting an artifact, run `chmod +x sddownload`
to restore the executable bit.

Development commands:

```sh
nix develop "path:$PWD"
cargo fmt --all --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

The development shell keeps Cargo's target cache outside the source tree,
under `$XDG_CACHE_HOME/sddownload/target` or `~/.cache/sddownload/target`, unless
`CARGO_TARGET_DIR` is already set. This avoids copying build outputs when
evaluating a path flake. Package builds also filter out `target/` explicitly.

Without Nix, install Rust 1.87 or newer, pkg-config, and libusb development
files, then run `cargo build --release`. The Nix package runs the workspace
tests as part of its build on Linux and Apple Silicon macOS. On Apple Silicon,
`nix build .#sddownload` links libusb and libiconv statically. CI checks that the
`sddownload-macos-arm64` binary uses only macOS system libraries.

## CLI compatibility

Long options use hyphens between words:

```text
--ospi1 FILE     --ospi2 FILE     --emmc1 FILE
--sd FILE        --ssd FILE       --pac FILE       --nvm FILE
--sn SERIAL      --b-part         --skip-verify    --verify-first
--auto           --reboot         --debug
--daemon                          (flash connected boards in parallel)
--unpac-path DIRECTORY
--flash PARTITION PATH           (repeatable; image path or matching PAC input)
--erase 'PARTITION'               (repeatable)
--erase-all STORAGE               (repeatable, destructive)
--read PARTITION PATH            (repeatable; - writes stdout)
-h / --help
```

Storage-specific PAC options use version 0. `--pac` uses version 1, the
all-in-one format. The PAC library itself understands both versions and
nested containers. `--read` reads the whole named partition. Nonzero erase size
suffixes are rejected for device operations because they belonged to the removed J-Link backend. Extraction
does not invoke a device backend.

Additional options:

```text
--fda PATH              Raw ROM FDA image; - reads stdin; overrides PAC FDA
--config APP_JSON       Explicit application configuration file
--adb-key PRIVATE_KEY   Explicit ADB RSA private-key file
--list-partitions       Inspect PAC resources or query fastboot; do not flash
--version
```

No application configuration file is implicitly loaded from the working
directory, executable directory, or Python distribution. Without `--config`,
the built-in values match `bin/configure/app.json`: 60-second device
detection, 20-second stage/DA USB inactivity limits, a 400-second default USB
inactivity limit, and automatic erasure of empty `exception_log`/`misc` partitions.
Explicit JSON values override these defaults. A timeout of zero disables
that timeout. Legacy `settings`/`log` fields are accepted; `--debug` controls
Rust's diagnostics and retention of temporary cached images.

USB timeouts measure inactivity, not total flashing duration. Every successful
nonempty USB read or write renews the configured timeout window, including
partial writes and device INFO replies. A transfer that keeps making progress
can run longer than 400 seconds. A stalled bulk operation or silent device
response still times out, and failed/zero-byte transfers do not renew the
window. Device-discovery timeouts remain limits on waiting for a device to
appear. A timeout of zero continues to disable that limit.

Example configuration:

```json
{
  "timeout": {
    "detect_dev": 60,
    "get_stage": 20,
    "default": 400
  },
  "auto_erase": {
    "emmc": ["exception_log", "misc"]
  }
}
```

Extract without accessing USB:

```sh
sddownload --ospi1 firmware.pac --unpac-path ./images
```

Download through ROM/FDA and fastboot:

```sh
sddownload --config /path/to/app.json --ospi1 ospi.pac --emmc1 emmc.pac
sddownload --auto --flash 'emmc1$$spl' spl.img --reboot
sddownload --ospi1 ospi.pac --read 'emmc1$$ssystem' ssystem.bin
```

Use single quotes to preserve literal dollar signs. The old backslash-dollar
partition spelling is also normalized. No shell interprets partition names.
Flash, erase, reboot, and read operations interact with the connected device.

### Production flashing

Run `sddownload` once in the foreground and plug boards into separate USB ports.

```sh
sddownload --daemon --emmc1 firmware.pac
```

`--daemon` uses libusb hotplug events. It starts one worker per USB port, either
in ROM or directly in Fastboot. If the worker loads an FDA, the Fastboot arrival
on that port continues the same job. Both daemon and one-shot downloads use the
selected USB connection for flashing and erase operations. Download interfaces
must use SemiDrive IDs `3273:0001` through `3273:0005` and expose the expected
bulk interface and configuration index. USB product strings are not used.

Wait for the result for a port before swapping its board. A failed job leaves
other workers running. When the last active job finishes, the daemon reports
how many jobs succeeded or failed. Completed devices can stay plugged in while
the daemon processes another set of devices.
Stop the foreground daemon with Ctrl+C or `kill`.
Daemon mode requires libusb hotplug support and file inputs, and rejects
`--read`, `--list-partitions`, and `--unpac-path`.

### Erase entire storage devices

`--erase-all STORAGE` uses SemiDrive Fastboot's whole-storage erase command
(`erase:STORAGE$$all`). It erases the selected storage, including its partition
tables, and can leave the board unbootable. Supply the firmware's storage names
and repeat the option for each device you want to wipe.

```sh
sddownload --sn SERIAL --erase-all emmc1
sddownload --sn SERIAL --pac firmware.pac --erase-all emmc1 --erase-all ospi1
sddownload --emmc1 global.pac --erase-all emmc1
```

The download agent must support whole-storage erase. If the board is in ROM
mode, supply `--fda` or a PAC with the appropriate loaders. PAC inputs provide
bootstrap loaders only. With regular PAC files, erase-only runs seek past unused
images and skip PAC CRC verification by default. Use `--verify-first` to check
the complete PAC before loading the bootstrap images and erasing. PACs supplied
through stdin are still consumed in full. The first failed erase stops the
operation, and any earlier erases are permanent. An optional `--reboot` runs after all erases
succeed. The exact coverage depends on the firmware and storage hardware.

Supply a raw FDA to enter download mode without a PAC:

```sh
sddownload --fda fda.bin
cat fda.bin | sddownload --fda -
```

With no PAC or other operations, the command transfers the FDA if the device is
in ROM mode, waits for fastboot download mode, and exits successfully. A device
already in download mode does not need another FDA transfer. To continue with
PAC images or explicit flash operations, supply them in the same invocation:

```sh
sddownload --fda fda.bin --emmc1 firmware.pac
sddownload --fda fda.bin --flash 'emmc1$$kernel' kernel.img
```

`--fda` overrides every primary ROM FDA in the supplied PACs, including nested
and later copies; other download agents retain their usual bootstrap order.
Only one independent FDA, PAC, or raw flash input may use stdin. References from
`--flash` to a PAC stdin input share that stream. The raw FDA is staged in a temporary
file to determine its size, so stdin must reach EOF before transfer starts.
Empty and ELF FDA images are rejected before device access. `--verify-first`
still validates all PAC CRCs before sending the FDA. `--fda` conflicts with the
extraction-only `--unpac-path` option.

`--flash` and `--read` each require two separate arguments, `PARTITION PATH`,
and may be repeated for different partitions. Quote partition names containing
dollar signs and paths containing spaces. The former `PARTITION|PATH` syntax
is no longer accepted.

Use `-` as the flash source for stdin, or as the readback destination for stdout:

```sh
zstd -dc kernel.img.zst | sddownload --fda fda.bin --flash 'emmc1$$kernel' -
sddownload --fda fda.bin --read 'emmc1$$kernel' - > kernel.img
sddownload --auto --flash 'emmc1$$boot' boot.img --flash 'emmc1$$system' system.img
```

A standalone raw flash image from stdin is staged to disk before device access to determine
its length; stdin must reach EOF before flashing begins. Only one input across
FDA, PAC, and raw `--flash` inputs can use stdin. PAC-backed flash selections
may reference the same PAC stdin repeatedly. Only one `--read` destination can use
stdout. Readback to stdout is staged to disk and published only after its MD5
and final device response are verified. Status and progress messages go to
stderr when reading to stdout, keeping redirected output binary-clean. A failed
verification publishes no readback bytes; an output write failure returns an
error. File readbacks continue to use atomic replacement after verification.

### Flash selected images from a PAC

If a `--flash PARTITION PATH` path matches a PAC input path, its image is taken
from the same-named resource inside that PAC instead of treating the whole PAC
as a raw partition image. Equivalent filesystem paths, including relative path
aliases and symlinks, are recognized. Use the exact storage-qualified resource
name from `--list-partitions`, including slot suffixes such as `_a`:

```sh
sddownload --emmc1 global.pac --flash 'emmc1$ap1$kernel_a' global.pac

ssh ubuntu24 cat /path/to/global.pac | sddownload --emmc1 - \
  --flash 'emmc1$ap1$kernel_a' - --flash 'emmc1$ap1$rootfs' -
```

The shared `-` references consume one PAC stream once; they do not stage it as
a standalone image or reopen stdin. Required FDA/download agents still run,
but unselected image payloads are neither flashed nor cached. PAC-backed images
are processed in forward physical PAC order, regardless of the order of the
selection arguments, preserving normal backpressure. Explicit names select only
that partition: `--b-part` does not expand a selected `_a` resource to an
inferred `_b` target. If a name appears multiple times in the PAC, each matching
image entry is processed in traversal order. Duplicate selection arguments for
the same source and partition are rejected.

A different path retains standalone-image behavior. These standalone flashes
run after the PAC-backed selections, in their command-line order. Explicit
`--erase` actions always precede explicit flashes: when combined with PAC-backed
selections, the selected payloads are staged until all PAC/bootstrap inputs have
been consumed, then erased/flashed in that order. This is a required replay
cache, not prefetch merely because USB is busy.

Missing, empty, and bootstrap-resource selections fail with an error. Normal
streaming can already have bootstrapped or flashed earlier selections before a
later error is discovered. `--verify-first` validates PAC CRCs and all requested
selections before any device access. The PAC is still fully consumed for normal
CRC/traversal handling even when most image entries are unselected.

## Listing partitions

List names usable as `PARTITION` in `--read PARTITION PATH` and
`--flash PARTITION PATH`:

```sh
sddownload --list-partitions
sddownload --list-partitions --fda fda.bin
sddownload --list-partitions --emmc1 firmware.pac
zstd -dc firmware.pac.zst | sddownload --list-partitions --emmc1 -
```

When a PAC input is specified, listing is entirely offline: it does not access
USB, send FDA/download agents, extract images, or flash. This takes precedence
over `--fda` and `--auto`. All storage input flags and version-1 `--pac` inputs
are supported, including nested PACs and stdin. Listing is metadata-only by
default: regular files seek directly between PAC headers and entry tables,
without reading image payloads or calculating their CRCs. This does not extract
or decompress images.

Use `--verify-first` with `--list-partitions` to explicitly validate available
PAC CRCs before printing the table. That scans all payload bytes and can take a
long time for multi-gigabyte or nested archives. `--skip-verify` is accepted but
is unnecessary for the default metadata-only listing. This listing policy does
not change normal flashing's default CRC verification.

Stdin is not seekable, so stdin listings must still read past payloads to reach
later or nested metadata, even without CRC verification. For a fast listing of
a local PAC, pass its path directly rather than piping it through stdin.

PAC output uses aligned, space-padded columns: `RESOURCE`, `IMAGE_BYTES`, `KIND`,
and `NOTES`. The source path and input option appear once above each PAC's table;
multiple PAC inputs get separate tables, so there is no repeated `SOURCE`
column. `IMAGE_BYTES` is the encoded payload length, not device partition
capacity. `KIND` shows the friendly `PAC_FILE_TYPE` name from the SDK's
`src/unpac.py` together with its numeric value, such as `FDA (0)`, `SPL (3)`,
`GPT (5)`, or `IMG (6)`. Unknown values are shown as `UNKNOWN (number)`.
The Rust `sdimage::pac::PacFileType` enum mirrors every Python enum value. PAC
entries and resource metadata carry this enum, and parsing, bootstrap selection,
and listing use its variants rather than raw numeric type checks. Unknown IDs
remain available as `PacFileType::Unknown(id)`; `.raw()` returns the on-disk ID.
Listing does not need Python at runtime.

All resources recorded in the PAC are included: images such as SPL, FDA and
download agents, nested PAC containers, empty entries, and repeated resources.
Resource names retain the PAC's original slot suffixes and parent names, with
the appropriate storage prefix. Only names present in the PAC are listed:
`kernel_a` does not produce a `kernel_b` row unless a B entry is actually present.
Automatic full-PAC flashing still uses its existing slot selection and
`--b-part` behavior; explicit PAC-backed `--flash` names select only that target.

FDA/download agents and container records are labeled separately because they
are not ordinary partitions for `--read` or `--flash`. Empty entries have no
payload and do not establish device capacity or existence. PAC results describe
the archive, not the currently installed partition map. Device listings also
use aligned columns and retain their device-advertised partition names.

Without a PAC, listing detects ROM or fastboot mode. If the device is in ROM /
download-loader mode, provide `--fda` to transfer the raw FDA and wait for
fastboot. No storage images are flashed. Devices already in fastboot can be
queried without an FDA. An explicit `--auto` retains the usual ADB bootloader
reboot behavior when accessing a device.

The device query is read-only `getvar:all`. It recognizes device-advertised
`partition-size:NAME`, `partition-type:NAME`, and `is-logical:NAME` fields,
preserving names exactly. `SIZE_BYTES` is the reported hexadecimal size converted
to decimal bytes; `-` means unavailable. Partial advertisements followed by a
fastboot FAIL are reported with a warning; transport errors remain errors.

Partition enumeration is optional in fastboot and has not been confirmed on
every SemiDrive firmware. If no names are advertised, the command exits with an
explanation instead of guessing partition names. Use PAC inspection as the
offline alternative. Listing cannot be combined with `--flash`, `--read`,
`--erase`, `--erase-all`, `--reboot`, or `--unpac-path`.

## Streaming PAC downloads

Downloads consume PAC input in one forward pass, reading payloads directly
instead of extracting every image first. Every PAC input option accepts `-`
for stdin; only one input may use stdin:

```sh
curl -fL https://example.com/global.pac | sddownload --emmc1 -
zstd -dc global.pac.zst | sddownload --emmc1 -
```

Each flash operation reports a progress bar on stderr with flashed/total image
size. While running, `NOW` shows the recent USB transfer speed and `ETA` shows
estimated remaining time in `mm:ss`. The completed row switches to `AVG` for
the partition's average speed and `TIME` for its elapsed flash time:

```text
  Flash emmc1$rootfs                    [======================================] 100%   512.0 MiB               AVG   28.4 MiB/s  TIME    00:18.028     done
```

Partition labels are indented and padded to a fixed column. The bar fills the
remaining terminal width, and percentage, sizes, speed, ETA, and status have
reserved field widths so their columns do not move as values change. Narrow
terminals place the label or statistics on separate rows to leave room for the
bar. Labels longer than the reserved column are abbreviated in the bar and
printed in full on a separate line.

The bar updates in place on a terminal; redirected stderr receives periodic
lines. Caching messages, device INFO replies, and other diagnostics share the
same output coordinator: they temporarily clear the live bar, print complete
lines, and redraw it. Completed bars remain in the output history.
`TIME` uses `mm:ss.mmm`, retaining milliseconds for fast partitions. It includes
input waits, verification, and the final device response within the flash
operation. `AVG` divides actual transferred payload bytes by that full elapsed
time. Successful rows omit the redundant total size while reserving its column
space, keeping `AVG`/`TIME` aligned with live `NOW`/`ETA` fields. Failed operations
also show elapsed time and average speed, retaining their flashed/total sizes
and `failed` status.
`--:--` means there is not enough progress to estimate the time yet.
Sparse image sizes include skipped holes, while speed counts only transferred
payload bytes. The estimate follows recent image progress and excludes unknown
device-side write/verification delays. At 100%, the status remains `waiting`
for the device until the final response succeeds; failures are marked `failed`. A/B
slots and explicit `--flash` images each get their own progress bar.

On Linux, Darwin, and Windows, normal mode uses a background input worker while
the calling thread performs USB operations serially. The input worker parses
headers, calculates CRCs, and feeds the current image through a bounded memory
pipe. Resource hand-off is a rendezvous: the next selected payload is not read
until the USB consumer has finished the preceding resource, including its
verification and final device response. Only the current payload is buffered
ahead (four 64-KiB pipe chunks, plus the producer/USB buffers). Some subsequent
metadata may be read, and OS/SSH pipe buffers have their own bounds, but later
payloads are not prefetched to disk merely because USB is busy.

Ordinary image payloads preserve forward physical PAC traversal order, including
nested PACs. Header table order can differ from physical offsets, and the
alphabetically sorted resource listing is not a flash sequence. Required FDA
and download-agent bootstrap stages run first. Images that precede a required
loader, or must wait for unresolved bootstrap metadata, are cached so the input
can reach that dependency, then replayed in their original traversal order.
Loader caches can still be read while the input worker finishes writing them.

With `--b-part`, an A/B payload is cached while slot A is flashed, then replayed
for slot B before proceeding to the next resource; an already deferred payload
reuses its existing cache. `--verify-first` deliberately stages payloads for
replay after full PAC validation. Selected loaders also remain cached for
byte-for-byte late-copy checks. Raw FDA/`--flash` stdin inputs still need their
separately documented staging to determine the input length.

Normal mode commits to the first eligible FDA/download agent of each kind,
without waiting for hypothetical replacements in unread nested headers. Known
earlier bootstrap stages are still respected. A later byte-identical loader is
ignored. A different replacement for an already selected loader, or a late
loader requiring an earlier bootstrap stage, fails with a recommendation to
use `--verify-first`. Later forward bootstrap stages (for example, an eMMC DA
in a second PAC after an OSPI DA) can still run without replacing the FDA.

There is no configurable cache limit; temporary storage must have enough free
space for deferred, prevalidated, and reused data. Payload caches are removed
after use, including on I/O/protocol failure. Selected loader files are kept
until completion to compare late copies byte for byte. `--debug` retains cache
files and the working directory. The temporary directory follows the platform
default (`TMPDIR` on Unix). Input cancellation also interrupts blocked pipe
reads when USB fails. Windows uses binary input handles and cancels synchronous
I/O on the dedicated input thread, retrying cancellation until that thread
exits so a read starting just after cancellation cannot strand shutdown.
In-flight USB calls retain their configured timeouts. Other platforms retain
sequential scheduling.

By default, CRCs are calculated as the input is consumed and checked when each
PAC container ends. A CRC failure or late-loader conflict can therefore be
reported after device writes have occurred. Failure stops further scheduling,
returns a nonzero exit status, and prevents the final requested reboot.
Fastboot transfer MD5 verification remains enabled.

Use `--verify-first` to finish PAC CRC validation before any ADB/USB device
operations. This stages the required payloads from all inputs in temporary
files and selects the last FDA/download agent of each kind, then downloads
after validation. It retains the original global last-loader policy and does
not use early bootstrap:

```sh
zstd -dc global.pac.zst | sddownload --emmc1 - --verify-first
```

`--verify-first` conflicts with `--skip-verify`, which disables PAC CRC and
flash MD5 checks. Unset PAC CRC fields remain optional in both policies.
`--unpac-path` still explicitly extracts files; stdin is first staged to a
temporary PAC for that mode. Streaming traversal orders entries by physical
offset and rejects overlapping entries.

ADB uses a direct authenticated USB connection through `libadb`. Its default
key is `~/.android/adbkey`; a new private key is created with mode 0600 when
needed. The usual device authorization dialog may appear. A running ADB
server or another downloader can own the interface and prevent direct access.

### Linux USB permissions

Use rules like these in `/etc/udev/rules.d/99-semidrive.rules` or in
`services.udev.extraRules` on NixOS. The `add` event applies the permissions to
each USB device node as it appears, including when the board re-enumerates
with a different product ID after loading the FDA.

```udev
ACTION=="add", SUBSYSTEM=="usb", ENV{DEVTYPE}=="usb_device", ATTR{idVendor}=="3273", ATTR{idProduct}=="000[1-5]", GROUP="semidrive", MODE="0660"
ACTION=="add", SUBSYSTEM=="usb", ENV{DEVTYPE}=="usb_device", ATTR{idVendor}=="18d1", ATTR{idProduct}=="4d00", GROUP="semidrive", MODE="0660"
```

Create the `semidrive` group and grant the flashing account membership. On
NixOS, declare the group in `users.groups` and apply the rules with your normal
system rebuild. Elsewhere, reload the rules with `sudo udevadm control
--reload-rules`. Restart the production service or start a new login session
after changing its groups, then reconnect the board to apply the rules.

`sddownload` can start before the board powers on. USB discovery retries access
denials and devices that disappear during enumeration within the configured wait
timeout. If it times out after a device error, the diagnostic includes the USB
vendor and product IDs. To check both ROM and Fastboot, run
`udevadm monitor --kernel --udev --subsystem-match=usb` and verify the group
and mode of each `/dev/bus/usb/BBB/DDD` node after its udev `add` event.

## Libraries and protocol

* `sdimage`: PAC parsing/CRC validation and extraction, forward-only PAC and
  sparse-image readers, a seekable sparse-image reader, ELF32/ELF64 inspection.
  Uses `crc`, `md-5`, and `object`.
* `sdeasyboot`: raw ROM easyboot, extended fastboot, USB discovery, and native
  ADB reboot. Uses `rusb`, `fastboot-protocol`, and `libadb`. `BulkTransport`
  allows testing protocol code against simulated peers.
* `sddownload`: CLI, explicit config handling, PAC download planning, bootstrap
  ordering, A/B expansion, and operation dispatch. Its library can be reused
  by another frontend.

ADB authentication and connection handling use upstream `libadb` from crates.io,
without local patches. ADB is only used by `--auto` to request a bootloader reboot;
ROM and fastboot downloads do not use it. Upstream 0.6.0 rejects some legacy
NUL-terminated CNXN banners. If ADB auto-reboot fails, the CLI reports the error
and waits for download mode, which can be entered manually.

The USB mode comes from the raw configuration descriptor's `iConfiguration`
index: 0 is ROM, 4 is fastboot. Interfaces match class/subclass/protocol
`FF/42/03`; ADB uses protocol 01. A serial number selects among multiple
matching devices.

Easyboot sends raw FDA bytes in transfers no larger than 16 KiB. Fastboot
commands are unpadded ASCII with a 64-byte limit. SemiDrive's `MD5`, `read`,
and `flash-seq` extensions are layered over the existing fastboot codec.
Intermediate `flash-seq` commands do not wait for a response; only the final
segment does. Sparse interior DONT_CARE regions advance the logical offset;
a trailing hole is sent as zero bytes. Large-image transfers stay bounded
by the device's advertised download size.

PAC CRC uses CRC-32/BZIP2, excluding the checksum word at offset 0x3fc.
Stored zero/0xffffffff values mean unset. `--skip-verify` bypasses PAC CRC
and flash MD5 checks; readback MD5 is still required before publishing output.
Nested PAC checksums are checked as well. Bounds, unsafe partition paths,
invalid sparse geometry, and malformed protocol replies produce errors.
Extraction preserves unrelated files and refuses to replace differing files;
identical existing payloads may be reused. This is stricter than the legacy
overwriting behavior, especially when extracting several PACs into one folder.

Inspect PAC metadata through the library:

```sh
cargo run --example inspect_pac -- firmware.pac
```

Inspect and CRC-check a forward-only stream without accessing USB:

```sh
zstd -dc firmware.pac.zst | cargo run --release --example stream_pac -- -
```

## Verification boundary

Tests cover command-line handling, explicit configuration, nested/all-in-one
PACs, CRC mismatch/bypass, A/B and loader ordering, output preservation,
ELF32/ELF64 parsing, sparse expansion, raw ROM transfers, fastboot command
framing, segmented transfers and MD5-verified readback. Native ADB
authentication is exercised against a simulated USB peer with a temporary
RSA key. Tests do not access real USB devices.

Concurrency tests use controlled input and simulated USB targets to verify
early FDA startup, in-order streaming without payload caches, input backpressure
while USB is busy, bootstrap/deferred-image ordering, duplicate/conflicting late
loaders, cancellation with an open input pipe, and cleanup after errors or a
target panic.

Synthetic tests and successful Nix builds do not establish hardware
equivalence with every SemiDrive firmware version. No live flash, erase,
or reboot has been performed while implementing this Rust program.
