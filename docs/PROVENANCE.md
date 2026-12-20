# Provenance of the vendored `base/` tree

## Summary

The `base/` directory at the repository root is a **vendored copy** of Redox's
`base` component (upstream: `https://gitlab.redox-os.org/redox-os/base`), kept
in-tree so `recipes/core/base/recipe.toml` can use `[source] path = "base"`
instead of fetching from the network at build time.

**Their origin is UNVERIFIED.** The revision named in the recipe comment
(`a58622db`) could not be fetched from any reachable location: the official
GitLab (`gitlab.redox-os.org`) is unreachable from the build environment,
`github.com/redox-os/base` does not exist, and the revision is absent from the
build system's designated GitHub mirror
(`github.com/redox-unofficial-mirrors/base`, main @ `75edb05c`, 2026-12-11,
3 762 commits), from `github.com/abacus-rs/redox-base`, and from GitHub's
commit search. Consequently the47 files listed below cannot be shown to be
byte-identical to any official upstream commit. They may be upstream commits
made after the mirror's last sync (upstream was mid lint-sweep at that time),
edits made by earlier sessions of this project, or a mix of both — this
document cannot distinguish those cases.

## Method

1. Clone `https://github.com/redox-unofficial-mirrors/base` (the mirror that
   `mk/config.mk` itself rewrites `gitlab.redox-os.org/redox-os/` URLs to)
   and take every blob reachable from `main` (`75edb05c`, 2026-12-11):
   29 434 blobs.
2. Hash all 507 files of the vendored `base/` with `git hash-object`.
3. 460 files match a blob that exists somewhere in official history.
   **47 files match nothing in official history** — they are listed below.
4. For each file, the "what changed" note describes the byte difference
   against the mirror's `main` tip (`git diff HEAD -- <file>`), vendored side
   relative to mirror side.

The same check confirms there are **no other** content differences against the
mirror tip: every file that differs from `main` is either one of the 47 below,
a file whose only difference is its executable bit, or a binary fixture that
was not vendored (see Appendix A).

## The47 files

| File (relative to `base/`) | What changed vs. official mirror `main` — origin unverified |
|---|---|
| `Cargo.toml` | Adds `drivers/usb/uhcid` workspace member; pins acpi/orbclient/redox-ioctl/redox-log git deps to exact revs; piaf 0.7.0 → 0.9.0; adds `display-types` 0.7.1. |
| `Cargo.lock` | Git dep sources rewritten from `?branch=`/floating to `?rev=<sha>` pins; acpi 0.5.1 → 0.7.1, piaf 0.7.0 → 0.9.0, `display-types` added — consistent with `Cargo.toml`. |
| `Makefile` | Adds `BUILD_FLAGS += --locked` (comment: stop unpinned git deps re-resolving to HEAD); adds `uhcid` to `DRIVERS_BINS` on x86 targets. |
| `bootstrap/Cargo.toml` | Pins `redox-rt` to relibc rev `fa338783…`; converts `object` dep from `branch = "new"` to a rev pin. |
| `bootstrap/Cargo.lock` | Same pin conversion for relibc and andypython/object (`?rev=` instead of `?branch=`/floating). |
| `init/src/main.rs` | Formatting-only: collapses a multi-line `config.envs.insert(...)` call. |
| `drivers/acpid/src/acpi.rs` | Lint refactors: iterate `level.values.keys()`; let-chain for the symbol-cache insert. |
| `drivers/acpid/src/acpi/dmar/mod.rs` | `usize::try_from(len).expect(...)` → `usize::from(len)`. |
| `drivers/acpid/src/aml_physmem.rs` | Page-count math → `div_ceil`; let-chains for `page_cache` reads. |
| `drivers/acpid/src/main.rs` | Closures → fn pointers (`u32::from_le_bytes`); `raw() as usize` → `raw()`; request-loop restructure. |
| `drivers/acpid/src/scheme.rs` | Range-contains / `is_ascii_digit` lints; `u64::max_value()` → `u64::MAX`. |
| `drivers/audio/ac97d/src/device.rs` | Indexed loop → `buf.iter().enumerate().take(SUB_BUFF_SIZE)`. |
| `drivers/audio/ac97d/src/main.rs` | Removes `use std::usize`; `irq_file.write(&mut irq)` → `write(&irq)`. |
| `drivers/audio/ihdad/src/hda/device.rs` | Removes redundant binding; inline format args (`{path:?}`); `parse::<usize>()` instead of `from_str_radix(…, 10)`. |
| `drivers/audio/ihdad/src/main.rs` | `write(&mut irq)` → `write(&irq)`. |
| `drivers/audio/sb16d/src/main.rs` | `write(&mut irq)` → `write(&irq)`. |
| `drivers/graphics/console-draw/src/lib.rs` | `map_or(true, …)` → `is_none_or`; `.get(0)` → `.first()`; `div_ceil`. |
| `drivers/graphics/driver-graphics/Cargo.toml` | Adds `display-types.workspace = true`. |
| `drivers/graphics/driver-graphics/src/ioctl/driver_info.rs` | `map_or(false, …)` → `is_some_and`. |
| `drivers/graphics/driver-graphics/src/ioctl/mod.rs` | `next_buffer_id as u32` → direct field; `return Err(...)` → tail expression. |
| `drivers/graphics/driver-graphics/src/kms/connector.rs` | Largest non-uhcid diff (+194/−…): EDID/mode rework — `display_types::cea861::dmt_to_mode`, new `clear_modes()`/`clear_sink()`, piaf `ScreenSize` API; tracks the piaf 0.7→0.9 / display-types bump. |
| `drivers/graphics/driver-graphics/src/lib.rs` | Request loop → `while let ControlFlow::Continue(…)`. |
| `drivers/graphics/ihdgd/Cargo.toml` | Pins `range-alloc` git dep to rev `23493c40…`. |
| `drivers/graphics/ihdgd/src/device/mod.rs` | `edid` → `caps` field; `parse_edid_owned` → `parse_edid` + `capabilities_from_edid` (piaf 0.9 API). |
| `drivers/graphics/ihdgd/src/device/scheme.rs` | `piaf::ParsedEdid` → `piaf::DisplayCapabilities`; clears sink/caps when connector disconnects. |
| `drivers/graphics/ihdgd/src/main.rs` | `write(&mut irq)` → `write(&irq)`. |
| `drivers/input/ps2d/src/main.rs` | Indexed loop → `data.iter().take(count)`. |
| `drivers/input/usbhidd/Cargo.toml` | Pins `rehid` git dep to rev `c4ad6412…`. |
| `drivers/net/e1000d/src/main.rs` | `irq_file.write(&mut irq)` → `write(&irq)`. |
| `drivers/net/ixgbed/src/device.rs` | `self.size - 4 as usize` → `self.size - 4_usize` (clippy `unnecessary_cast`). |
| `drivers/net/ixgbed/src/main.rs` | `write(&mut irq)` → `write(&irq)`. |
| `drivers/net/rtl8139d/src/main.rs` | `write(&mut irq)` → `write(&irq)`. |
| `drivers/net/rtl8168d/src/main.rs` | `write(&mut irq)` → `write(&irq)`. |
| `drivers/pcid/src/scheme.rs` | Byte-copy loop `for j in 0..bytes.len()` → `for j in &mut bytes` (indexing → iterator). |
| `drivers/redoxerd/src/main.rs` | Packet loop → `iter().take(count).skip(1)`; `&mut timespec` → `&timespec`; `Some/None` match → `if let`. |
| `drivers/rtcd/src/main.rs` | Removes needless `&` on `time_ns.to_ne_bytes()`. |
| `drivers/rtcd/src/x86.rs` | `year % 4 == 0` → `year.is_multiple_of(4)`. |
| `drivers/storage/nvmed/src/main.rs` | Adds `FIXME: RefCell reference should not be held across await point` comment. |
| `drivers/storage/nvmed/src/nvme/mod.rs` | Same FIXME comment; block-count math → `div_ceil`. |
| `drivers/usb/uhcid/Cargo.toml` | **New file**: manifest for the `uhcid` package (workspace member, `edition = "2021"`). |
| `drivers/usb/uhcid/config.toml` | **New file**: pcid config entry — claims PCI class `0x0C`/subclass `0x03`/interface `0x00` (UHCI), runs `uhcid`. Installed to `/usr/lib/pcid.d/uhcid.toml` by `install-base`. |
| `drivers/usb/uhcid/src/main.rs` | **New file**: the UHCI (USB 1.1) host controller driver itself (~2 000 lines) — the "probe uhcid" addition named in the recipe comment. |
| `drivers/virtio-core/src/transport.rs` | Drops needless `'a` lifetimes on `impl`s; removes redundant `as usize`. |
| `logd/src/scheme.rs` | `obtain_fd` error handling → `?` propagation; `or_insert_with(Vec::new)` → `or_default()`. |
| `netstack/src/scheme/mod.rs` | Removes the stored `timer: Instant` field; timestamp now `Instant::now()` (potentially behavioural, not just stylistic). |
| `ramfs/src/filesystem.rs` | Match-binding refactors; `loop { let Some … else break }` → `while let`; needless-borrow fix. |
| `ramfs/src/scheme.rs` | `return Ok(len)` → `Ok(len)`; adds `#[expect(clippy::too_many_arguments)]`; `.get(0)` → `.first()`; `obtain_fd` → `?` propagation. |

## Appendix A — other byte-level differences vs. the mirror (not among the 47)

* **Executable bit lost** (content identical): `check.sh`, `fmt.sh`,
  `ipcd/redoxer.sh`, `selftests/virtio-fsd/scripts/gen-fixtures.sh`,
  `selftests/virtio-fsd/scripts/redoxer-run.sh`.
* **Binary/test fixtures present upstream but not vendored** (intentionally
  excluded — image/binary files): `drivers/storage/partitionlib/resources/disk.img`,
  `drivers/storage/partitionlib/resources/disk_mbr.img`,
  `initfs/tools/data/foo/bootstrap.elf`, `initfs/tools/data/foo/file-link.txt`.

## Appendix B — sources checked while looking for `a58622db`

| URL | Result |
|---|---|
| `https://gitlab.redox-os.org/redox-os/base.git` (official) | Unreachable (TLS failure / HTTP 000 / page fetch HTTP 500) |
| `https://github.com/redox-os/base.git` | HTTP 404 — does not exist |
| `https://github.com/redox-unofficial-mirrors/base.git` (build system's designated mirror) | Reachable; `a58622db` not in any ref (3 762 commits) |
| `https://github.com/abacus-rs/redox-base.git` (untrusted third-party fork) | Reachable; `a58622db` not present; differs from this vendored tree by 315–318 files |
| GitHub commit search for `a58622db` | Only unrelated repositories |
