use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write as _;
use core::mem::{align_of, size_of};

use hashbrown::HashMap;
use libredox::protocol::{CrashDumpContext, LinkMap, RDebug};
use object::NativeEndian;
use object::elf::{self, DT_GNU_HASH, DT_HASH, DT_NULL, DT_STRTAB, DT_SYMTAB, SHN_UNDEF};
use object::read::elf::{Dyn as _, GnuHashTable, ProgramHeader as _, Sym as _};
use redox_rt::proc::FdGuard;
use syscall::{EINVAL, Error, MapFlags, PAGE_SIZE, Result};

use crate::procmgr::*;

#[cfg(target_pointer_width = "64")]
type ElfFileHeader = elf::FileHeader64<NativeEndian>;

#[cfg(target_pointer_width = "32")]
type ElfFileHeader = elf::FileHeader32<NativeEndian>;

#[cfg(target_pointer_width = "64")]
type ElfDyn = elf::Dyn64<NativeEndian>;
#[cfg(target_pointer_width = "64")]
type ElfSym = elf::Sym64<NativeEndian>;

#[cfg(target_pointer_width = "32")]
type ElfDyn = elf::Dyn32<NativeEndian>;
#[cfg(target_pointer_width = "32")]
type ElfSym = elf::Sym32<NativeEndian>;

const MAX_DSOS: usize = 256;
const MAX_NAME: usize = 256;
const MAX_CACHE: usize = 256;
const MAX_FRAMES: usize = 32;
const MAX_SYMS: usize = 65536;
const SYM_CHUNK_BYTES: usize = 4096;

struct DsoInfo {
    base: usize,
    ld: usize,
    name: String,
    symtab: usize,
    symtab_count: usize,
    strtab: usize,
}

fn collect_dsos(reader: &mut AddrSpaceReader, rdebug_addr: usize) -> Vec<DsoInfo> {
    let mut dsos = Vec::new();
    let Ok(rdebug) = reader.read_val::<RDebug>(rdebug_addr) else {
        return dsos;
    };

    let mut cur = rdebug.r_map as usize;
    for _ in 0..MAX_DSOS {
        if cur == 0 {
            break;
        }
        let Ok(lm) = reader.read_val::<LinkMap>(cur) else {
            break;
        };
        let name = reader.read_cstr(lm.l_name);
        dsos.push(DsoInfo {
            base: lm.l_addr,
            ld: lm.l_ld,
            name,
            symtab: lm.l_symtab,
            symtab_count: lm.l_symtab_count,
            strtab: lm.l_strtab,
        });
        cur = lm.l_next as usize;
    }

    dsos.sort_unstable_by(|a, b| b.base.cmp(&a.base));
    dsos
}

fn resolve_symbol(mem: &mut AddrSpaceReader, dso: &DsoInfo, pc: usize) -> Option<(String, usize)> {
    let (symtab, sym_count, strtab) = resolve_symbol_table(mem, dso)?;

    let syms_per_chunk = SYM_CHUNK_BYTES / size_of::<ElfSym>();
    let mut chunk_buf = vec![0u8; syms_per_chunk * size_of::<ElfSym>()];
    let mut best: Option<(u32, usize)> = None; // (st_name, sym_addr)

    let mut idx = 0;
    while idx < sym_count {
        let count = (sym_count - idx).min(syms_per_chunk);
        let byte_len = count * size_of::<ElfSym>();
        if mem
            .read_exact(
                symtab + idx * size_of::<ElfSym>(),
                &mut chunk_buf[..byte_len],
            )
            .is_err()
        {
            break;
        }

        let syms =
            unsafe { core::slice::from_raw_parts(chunk_buf.as_ptr().cast::<ElfSym>(), count) };
        for sym in syms {
            if sym.st_shndx(NativeEndian) == SHN_UNDEF {
                continue;
            }
            let sym_type = sym.st_type();
            if sym_type != elf::STT_FUNC && sym_type != elf::STT_NOTYPE {
                continue;
            }
            let st_val = sym.st_value(NativeEndian) as usize;
            if st_val == 0 {
                continue;
            }
            let sym_addr = dso.base.wrapping_add(st_val);
            if sym_addr > pc {
                continue;
            }
            let st_size = sym.st_size(NativeEndian) as usize;
            if st_size != 0 {
                if pc >= sym_addr.saturating_add(st_size) {
                    continue;
                }
            // TODO: arbitrary symbol length
            } else if pc - sym_addr > 0x4000 {
                continue;
            }
            if best.is_none_or(|(_, best_addr)| sym_addr > best_addr) {
                best = Some((sym.st_name(NativeEndian), sym_addr));
            }
        }
        idx += count;
    }

    let (st_name, sym_addr) = best?;
    let name = mem.read_cstr(strtab + st_name as usize);
    if name.is_empty() {
        return None;
    }
    Some((name, pc - sym_addr))
}

fn resolve_symbol_table(mem: &mut AddrSpaceReader, dso: &DsoInfo) -> Option<(usize, usize, usize)> {
    if dso.symtab != 0 && dso.strtab != 0 && dso.symtab_count != 0 {
        return Some((dso.symtab, dso.symtab_count.min(MAX_SYMS), dso.strtab));
    }
    if dso.ld == 0 {
        return None;
    }

    let mut symtab = 0usize;
    let mut strtab = 0usize;
    let mut sysv_hash = 0usize;
    let mut gnu_hash = 0usize;

    for i in 0..MAX_DSOS {
        let dyn_entry = mem
            .read_val::<ElfDyn>(dso.ld + i * size_of::<ElfDyn>())
            .ok()?;
        let tag = dyn_entry.d_tag(NativeEndian) as u32;
        if tag == DT_NULL {
            break;
        }
        let val = dyn_entry.d_val(NativeEndian) as usize;
        let ptr = if dso.base != 0 && val < dso.base {
            dso.base + val
        } else {
            val
        };
        match tag {
            DT_SYMTAB => symtab = ptr,
            DT_STRTAB => strtab = ptr,
            DT_HASH => sysv_hash = ptr,
            DT_GNU_HASH => gnu_hash = ptr,
            _ => {}
        }
    }

    if symtab == 0 || strtab == 0 {
        return None;
    }

    let sym_count = if sysv_hash != 0 {
        mem.read_val::<elf::HashHeader<NativeEndian>>(sysv_hash)
            .ok()
            .map(|h| h.chain_count.get(NativeEndian) as usize)
    } else if gnu_hash != 0 {
        const GNU_HASH_CAP: usize = 256 * 1024;
        let max_len = if symtab > gnu_hash {
            (symtab - gnu_hash).min(GNU_HASH_CAP)
        } else {
            GNU_HASH_CAP
        };

        let mut buf = vec![0u8; max_len];
        let n = mem.read(gnu_hash, &mut buf);
        GnuHashTable::<ElfFileHeader>::parse(NativeEndian, &buf[..n])
            .ok()
            .and_then(|t| t.symbol_table_length(NativeEndian))
            .map(|n| n as usize)
    } else if strtab > symtab {
        Some((strtab - symtab) / size_of::<ElfSym>())
    } else {
        None
    }?
    .min(MAX_SYMS);

    Some((symtab, sym_count, strtab))
}

pub fn dump_crash(proc: &Process, thread: &Thread, ctx: &CrashDumpContext) -> Result<()> {
    let mut mem = AddrSpaceReader::new(&thread.fd)?;
    let Some(rdebug) = proc.rdebug_addr.as_ref() else {
        return Ok(());
    };

    let dsos = collect_dsos(&mut mem, rdebug.get());

    let mut out = String::new();
    let _ = writeln!(
        out,
        "\n[ProcMgr] CRASH DUMP: pid={} ({}) sig={} fault={:#x}",
        proc.pid.0, proc.name, ctx.si_signo, ctx.fault_addr
    );

    let mut format_frame = |mem: &mut AddrSpaceReader, idx: usize, pc: usize, lookup_pc: usize| {
        if let Some(dso) = dsos.iter().find(|d| d.base <= lookup_pc) {
            if let Some((sym, off)) = resolve_symbol(mem, dso, lookup_pc) {
                let _ = writeln!(
                    out,
                    "  #{idx:<2} {pc:#018x} [{}] {sym} + {off:#x}",
                    dso.name
                );
            } else {
                let _ = writeln!(
                    out,
                    "  #{idx:<2} {pc:#018x} [{}] + {:#x}",
                    dso.name,
                    pc - dso.base
                );
            }
        } else {
            let _ = writeln!(out, "  #{idx:<2} {pc:#018x} [??]");
        }
    };

    format_frame(&mut mem, 0, ctx.pc, ctx.pc);

    let mut fp = ctx.fp;
    if fp >= ctx.sp {
        for frame in 1..MAX_FRAMES {
            if fp == 0 || fp % align_of::<usize>() != 0 {
                break;
            }
            let frame_addr = fp;

            let Ok([next_fp, ret_addr]) = mem.read_val::<[usize; 2]>(frame_addr) else {
                break;
            };
            if ret_addr == 0 {
                break;
            }
            format_frame(&mut mem, frame, ret_addr, ret_addr.saturating_sub(1));
            if next_fp <= fp {
                break;
            }
            fp = next_fp;
        }
    }

    log::warn!("{out}");
    Ok(())
}

/// An utility to read other program address memory
pub struct AddrSpaceReader {
    addrspace_fd: FdGuard,
    pages: HashMap<usize, usize>,
}

impl AddrSpaceReader {
    pub fn new(thread_fd: &FdGuard) -> Result<Self> {
        let addrspace_fd = thread_fd.dup(b"addrspace")?;
        Ok(Self {
            addrspace_fd,
            pages: HashMap::new(),
        })
    }

    fn map_page(&mut self, addr: usize) -> Result<&[u8]> {
        let page_addr = addr & !(PAGE_SIZE - 1);
        let page_off = addr - page_addr;

        let local = if let Some(&local) = self.pages.get(&page_addr) {
            local
        } else {
            if self.pages.len() >= MAX_CACHE {
                self.unmap_all();
            }
            let local = unsafe {
                syscall::fmap(
                    self.addrspace_fd.as_raw_fd(),
                    &syscall::Map {
                        offset: page_addr,
                        size: PAGE_SIZE,
                        flags: MapFlags::PROT_READ | MapFlags::MAP_SHARED,
                        address: 0,
                    },
                )?
            };
            self.pages.insert(page_addr, local);
            local
        };

        Ok(unsafe {
            core::slice::from_raw_parts((local as *const u8).add(page_off), PAGE_SIZE - page_off)
        })
    }

    pub fn read(&mut self, mut addr: usize, mut dst: &mut [u8]) -> usize {
        if addr == 0 {
            return 0;
        }
        let mut total = 0;
        while !dst.is_empty() {
            let Ok(src) = self.map_page(addr) else {
                break;
            };
            let n = src.len().min(dst.len());
            dst[..n].copy_from_slice(&src[..n]);
            total += n;
            let Some(next) = addr.checked_add(n) else {
                break;
            };
            addr = next;
            dst = &mut dst[n..];
        }
        total
    }

    pub fn read_exact(&mut self, addr: usize, dst: &mut [u8]) -> Result<()> {
        if self.read(addr, dst) == dst.len() {
            Ok(())
        } else {
            Err(Error::new(EINVAL))
        }
    }

    pub fn read_val<T: Copy>(&mut self, addr: usize) -> Result<T> {
        let mut val = core::mem::MaybeUninit::<T>::uninit();
        let bytes = unsafe {
            core::slice::from_raw_parts_mut(val.as_mut_ptr().cast::<u8>(), size_of::<T>())
        };
        self.read_exact(addr, bytes)?;
        Ok(unsafe { val.assume_init() })
    }

    pub fn read_cstr(&mut self, addr: usize) -> String {
        let mut buf = vec![0u8; MAX_NAME];
        let n = self.read(addr, &mut buf);
        let end = buf[..n].iter().position(|&b| b == 0).unwrap_or(n);
        String::from_utf8_lossy(&buf[..end]).into_owned()
    }

    fn unmap_all(&mut self) {
        for (_, local) in self.pages.drain() {
            unsafe {
                let _ = syscall::funmap(local, PAGE_SIZE);
            }
        }
    }
}

impl Drop for AddrSpaceReader {
    fn drop(&mut self) {
        self.unmap_all();
    }
}
