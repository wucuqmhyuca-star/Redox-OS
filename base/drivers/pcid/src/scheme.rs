use std::collections::{BTreeMap, VecDeque};

use common::MemoryType;
use pci_types::{ConfigRegionAccess, PciAddress};
use pcid_interface::PciBar;
use redox_scheme::scheme::SchemeSync;
use redox_scheme::{CallerCtx, OpenResult};
use scheme_utils::HandleMap;
use syscall::dirent::{DirEntry, DirentBuf, DirentKind};
use syscall::error::{Error, Result, EACCES, EBADF, EINVAL, EIO, EISDIR, ENOENT, ENOTDIR};
use syscall::flag::{MODE_CHR, MODE_DIR, O_DIRECTORY, O_STAT};
use syscall::schemev2::NewFdFlags;
use syscall::{MapFlags, ENOLCK};

use crate::cfg_access::Pcie;

pub struct PciScheme {
    handles: HandleMap<HandleWrapper>,
    pub pcie: Pcie,
    pub tree: BTreeMap<PciAddress, crate::Func>,
}
enum Handle {
    TopLevel { entries: Vec<String> },
    Access,
    Device,
    Channel { addr: PciAddress, st: ChannelState },
    SchemeRoot,
}
struct HandleWrapper {
    inner: Handle,
    stat: bool,
}
impl Handle {
    fn is_file(&self) -> bool {
        matches!(self, Self::Access | Self::Channel { .. })
    }
    fn is_dir(&self) -> bool {
        !self.is_file()
    }
    // TODO: capability rather than root
    fn requires_root(&self) -> bool {
        matches!(self, Self::Access | Self::Channel { .. })
    }
    fn is_scheme_root(&self) -> bool {
        matches!(self, Self::SchemeRoot)
    }
}

enum ChannelState {
    AwaitingData,
    AwaitingResponseRead(VecDeque<u8>),
}

const DEVICE_CONTENTS: &[&str] = &["channel"];

impl PciScheme {
    pub fn access(&mut self) -> usize {
        self.handles.insert(HandleWrapper {
            inner: Handle::Access,
            stat: false,
        })
    }
}

impl SchemeSync for PciScheme {
    fn scheme_root(&mut self) -> Result<usize> {
        Ok(self.handles.insert(HandleWrapper {
            inner: Handle::SchemeRoot,
            stat: false,
        }))
    }
    fn openat(
        &mut self,
        dirfd: usize,
        path: &str,
        flags: usize,
        _fcntl_flags: u32,
        ctx: &CallerCtx,
    ) -> Result<OpenResult> {
        let handle = self.handles.get(dirfd)?;
        if !handle.inner.is_scheme_root() {
            return Err(Error::new(EACCES));
        }

        log::trace!("OPEN `{}` flags {}", path, flags);

        // TODO: Check flags are correct
        let expects_dir = path.ends_with('/') || flags & O_DIRECTORY != 0;

        let path = path.trim_matches('/');

        let handle = if path.is_empty() {
            Handle::TopLevel {
                entries: self
                    .tree
                    .keys()
                    // FIXME remove replacement of : once the old scheme format is no longer supported.
                    .map(|addr| format!("{}", addr).replace(':', "--"))
                    .collect::<Vec<_>>(),
            }
        } else if path == "access" {
            Handle::Access
        } else {
            let idx = path.find('/').unwrap_or(path.len());
            let (addr_str, after) = path.split_at(idx);
            let addr = parse_pci_addr(addr_str).ok_or(Error::new(ENOENT))?;

            self.parse_after_pci_addr(addr, after)?
        };

        let stat = flags & O_STAT != 0;
        if expects_dir && handle.is_file() && !stat {
            return Err(Error::new(ENOTDIR));
        }
        if !expects_dir && handle.is_dir() && !stat {
            return Err(Error::new(EISDIR));
        }
        if ctx.uid != 0 && handle.requires_root() && !stat {
            return Err(Error::new(EACCES));
        }

        let id = self.handles.insert(HandleWrapper {
            inner: handle,
            stat,
        });
        Ok(OpenResult::ThisScheme {
            number: id,
            flags: NewFdFlags::POSITIONED,
        })
    }
    fn fstat(&mut self, id: usize, stat: &mut syscall::Stat, _ctx: &CallerCtx) -> Result<()> {
        let handle = self.handles.get_mut(id)?;

        let (len, mode) = match handle.inner {
            Handle::TopLevel { ref entries } => (entries.len(), MODE_DIR | 0o755),
            Handle::Device => (DEVICE_CONTENTS.len(), MODE_DIR | 0o755),
            Handle::Access | Handle::Channel { .. } => (0, MODE_CHR | 0o600),
            Handle::SchemeRoot => return Err(Error::new(EBADF)),
        };
        stat.st_size = len as u64;
        stat.st_mode = mode;
        Ok(())
    }
    fn read(
        &mut self,
        id: usize,
        buf: &mut [u8],
        _offset: u64,
        _fcntl_flags: u32,
        _ctx: &CallerCtx,
    ) -> Result<usize> {
        let handle = self.handles.get_mut(id)?;

        if handle.stat {
            return Err(Error::new(EBADF));
        }

        match handle.inner {
            Handle::TopLevel { .. } => Err(Error::new(EISDIR)),
            Handle::Device => Err(Error::new(EISDIR)),
            Handle::Channel {
                addr: _,
                ref mut st,
            } => Self::read_channel(st, buf),
            Handle::SchemeRoot => Err(Error::new(EBADF)),
            _ => Err(Error::new(EBADF)),
        }
    }
    fn getdents<'buf>(
        &mut self,
        id: usize,
        mut buf: DirentBuf<&'buf mut [u8]>,
        opaque_offset: u64,
    ) -> Result<DirentBuf<&'buf mut [u8]>> {
        let Ok(offset) = usize::try_from(opaque_offset) else {
            return Ok(buf);
        };

        let handle = self.handles.get_mut(id)?;

        if handle.stat {
            return Err(Error::new(EBADF));
        }

        let entries = match handle.inner {
            Handle::TopLevel { ref entries } => {
                for (i, dent_name) in entries.iter().enumerate().skip(offset) {
                    buf.entry(DirEntry {
                        inode: 0,
                        name: dent_name,
                        kind: DirentKind::Unspecified,
                        next_opaque_id: i as u64 + 1,
                    })?;
                }
                return Ok(buf);
            }
            Handle::Device => DEVICE_CONTENTS,
            Handle::Access | Handle::Channel { .. } => return Err(Error::new(ENOTDIR)),
            Handle::SchemeRoot => return Err(Error::new(EBADF)),
        };

        for (i, dent_name) in entries.iter().enumerate().skip(offset) {
            buf.entry(DirEntry {
                inode: 0,
                name: dent_name,
                kind: DirentKind::Unspecified,
                next_opaque_id: i as u64 + 1,
            })?;
        }
        Ok(buf)
    }

    fn write(
        &mut self,
        id: usize,
        buf: &[u8],
        _offset: u64,
        _fcntl_flags: u32,
        _ctx: &CallerCtx,
    ) -> Result<usize> {
        let handle = self.handles.get_mut(id)?;

        if handle.stat {
            return Err(Error::new(EBADF));
        }

        match handle.inner {
            Handle::Channel { addr, ref mut st } => {
                Self::write_channel(&self.pcie, &mut self.tree, addr, st, buf)
            }

            _ => Err(Error::new(EBADF)),
        }
    }

    fn call(
        &mut self,
        id: usize,
        payload: &mut [u8],
        metadata: &[u64],
        _ctx: &CallerCtx,
    ) -> Result<usize> {
        let handle = self.handles.get_mut(id)?;

        if handle.stat {
            return Err(Error::new(EBADF));
        }

        match handle.inner {
            Handle::Access => {
                let payload_len = u16::try_from(payload.len()).map_err(|_| Error::new(EINVAL))?;
                let write = match metadata.first() {
                    Some(1) => false,
                    Some(2) => true,
                    _ => return Err(Error::new(EINVAL)),
                };
                let (addr, offset) = match metadata.get(1) {
                    Some(value) => {
                        // Segment: u16, at 28 bits
                        // Bus: u8, 8 bits, 256 total, at 20 bits
                        // Device: u8, 5 bits, 32 total, at 15 bits
                        // Function: u8, 3 bits, 8 total, at 12 bits
                        // Offset: u16, 12 bits, 4096 total, at 0 bits
                        (
                            PciAddress::new(
                                ((value >> 28) & 0xFFFF) as u16,
                                ((value >> 20) & 0xFF) as u8,
                                ((value >> 15) & 0x1F) as u8,
                                ((value >> 12) & 0x7) as u8,
                            ),
                            (value & 0xFFF) as u16,
                        )
                    }
                    None => return Err(Error::new(EINVAL)),
                };
                // This handle must allow less than 4 byte access, but the
                // lower level only works with 4 byte reads and writes
                let unaligned = offset % 4;
                let start = offset - unaligned;
                let end = offset + payload_len;
                let mut i = 0;
                while start + i < end {
                    let mut bytes = unsafe { self.pcie.read(addr, start + i) }.to_le_bytes();
                    for j in &mut bytes {
                        if let Some(payload_i) = i.checked_sub(unaligned) {
                            if let Some(payload_b) = payload.get_mut(usize::from(payload_i)) {
                                if write {
                                    *j = *payload_b;
                                } else {
                                    *payload_b = *j;
                                }
                            }
                        }
                        i += 1;
                    }
                    if write {
                        let value = u32::from_le_bytes(bytes);
                        unsafe {
                            self.pcie.write(addr, start + i, value);
                        }
                    }
                }
                Ok(payload.len())
            }

            _ => Err(Error::new(EBADF)),
        }
    }

    fn mmap_prep(
        &mut self,
        id: usize,
        offset: u64,
        _size: usize,
        _flags: MapFlags,
        _ctx: &CallerCtx,
    ) -> syscall::Result<usize> {
        let handle = self.handles.get(id)?;

        if handle.stat {
            return Err(Error::new(EBADF));
        }

        let Handle::Channel { addr, st: _ } = handle.inner else {
            return Err(Error::new(EBADF));
        };

        let bir = (offset >> (64 - 3)) as u8;
        // FIXME check consistent mapping type between mmap calls
        let memory_type = match (offset >> (64 - 3 - 2)) & 0b11 {
            // Make sure this stays in sync with the discriminants of MemoryType
            0b00 => MemoryType::Writeback,
            0b01 => MemoryType::Uncacheable,
            0b10 => MemoryType::WriteCombining,
            0b11 => MemoryType::Writeback,
            _ => unreachable!(),
        };

        let (bar, bar_size) = {
            match self.tree[&addr].inner.bars[bir as usize] {
                PciBar::Memory32 { addr, size } => (addr as usize, size as usize),
                PciBar::Memory64 { addr, size } => (
                    addr.try_into()
                        .expect("conversion from 64bit BAR to usize failed"),
                    size.try_into()
                        .expect("conversion from 64bit BAR size to usize failed"),
                ),
                PciBar::Port(_) | PciBar::None => return Err(Error::new(EINVAL)),
            }
        };

        let ptr = unsafe { common::physmap(bar, bar_size, common::Prot::RW, memory_type) }?;

        Ok(unsafe { ptr.byte_add((offset << 5 >> 5) as usize) }.expose_provenance())
    }

    fn on_close(&mut self, id: usize) {
        match self.handles.remove(id) {
            Some(HandleWrapper {
                inner: Handle::Channel { addr, .. },
                ..
            }) => {
                log::trace!("TODO: Support disabling device (called on {})", addr);
                if let Some(func) = self.tree.get_mut(&addr) {
                    func.enabled = false;
                }
            }
            _ => {}
        }
    }
}

impl PciScheme {
    pub fn new(pcie: Pcie) -> Self {
        Self {
            handles: HandleMap::new(),
            pcie,
            tree: BTreeMap::new(),
        }
    }
    fn parse_after_pci_addr(&mut self, addr: PciAddress, after: &str) -> Result<Handle> {
        if after.chars().next().is_some_and(|c| c != '/') {
            return Err(Error::new(ENOENT));
        }
        let func = self.tree.get_mut(&addr).ok_or(Error::new(ENOENT))?;

        Ok(if after.is_empty() {
            Handle::Device
        } else {
            let path = &after[1..];

            match path {
                "channel" => {
                    if func.enabled {
                        return Err(Error::new(ENOLCK));
                    }
                    func.inner.legacy_interrupt_line = crate::enable_function(
                        &self.pcie,
                        &mut func.endpoint_header,
                        &mut func.capabilities,
                    );
                    func.enabled = true;
                    Handle::Channel {
                        addr,
                        st: ChannelState::AwaitingData,
                    }
                }
                _ => return Err(Error::new(ENOENT)),
            }
        })
    }

    fn read_channel(state: &mut ChannelState, buf: &mut [u8]) -> Result<usize> {
        match *state {
            ChannelState::AwaitingResponseRead(ref mut queue) => {
                let byte_count = std::cmp::min(queue.len(), buf.len());
                // XXX: Why can't VecDeque support dequeueing into slices?
                for (idx, byte) in queue.drain(..byte_count).enumerate() {
                    buf[idx] = byte;
                }
                if queue.is_empty() {
                    *state = ChannelState::AwaitingData;
                }
                Ok(byte_count)
            }
            ChannelState::AwaitingData => Err(Error::new(EINVAL)),
        }
    }
    fn write_channel(
        pci_state: &Pcie,
        tree: &mut BTreeMap<PciAddress, crate::Func>,
        addr: PciAddress,
        state: &mut ChannelState,
        buf: &[u8],
    ) -> Result<usize> {
        match *state {
            ChannelState::AwaitingResponseRead(_) => Err(Error::new(EINVAL)),
            ChannelState::AwaitingData => {
                let func = tree.get_mut(&addr).unwrap();

                let request = postcard::from_bytes(buf).map_err(|_| Error::new(EINVAL))?;

                let response = crate::driver_handler::DriverHandler::new(
                    func.inner.clone(),
                    &mut func.endpoint_header,
                    &mut func.capabilities,
                    &*pci_state,
                )
                .respond(request);

                let output_bytes = serialize_response(&response)?;
                *state = ChannelState::AwaitingResponseRead(output_bytes);

                Ok(buf.len())
            }
        }
    }
}

fn parse_pci_addr(addr: &str) -> Option<PciAddress> {
    // FIXME use : instead of -- as separator once the old scheme format is no longer supported.
    let (segment, rest) = addr.split_once("--")?;
    let segment = u16::from_str_radix(segment, 16).ok()?;

    // FIXME use : instead of -- as separator once the old scheme format is no longer supported.
    let (bus, rest) = rest.split_once("--")?;
    let bus = u8::from_str_radix(bus, 16).ok()?;

    let (device, function) = rest.split_once('.')?;
    let device = u8::from_str_radix(device, 16).ok()?;
    let function = u8::from_str_radix(function, 16).ok()?;

    Some(PciAddress::new(segment, bus, device, function))
}

fn serialize_response<T: serde::Serialize>(response: &T) -> Result<VecDeque<u8>> {
    let mut output_bytes =
        postcard::to_extend(&response, VecDeque::new()).map_err(|_| Error::new(EIO))?;
    let response_length = output_bytes.len().try_into().unwrap();

    for b in u64::to_le_bytes(response_length).into_iter().rev() {
        output_bytes.push_front(b);
    }

    Ok(output_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_serialize_response() {
        let response =
            pcid_interface::PcidClientResponse::Config(pcid_interface::SubdriverArguments {
                func: pcid_interface::PciFunction {
                    addr: PciAddress::new(0, 1, 2, 3),
                    bars: [pcid_interface::PciBar::None; 6],
                    rom: None,
                    legacy_interrupt_line: None,
                    full_device_id: pcid_interface::FullDeviceId {
                        vendor_id: 11111,
                        device_id: 22222,
                        class: 5,
                        subclass: 6,
                        interface: 7,
                        revision: 8,
                    },
                },
            });

        let r = VecDeque::from([
            22, 0, 0, 0, 0, 0, 0, 0, // size
            1, 0, 1, 2, 3, 0, 0, 0, 0, 0, 0, 0, 0, 231, 86, 206, 173, 1, 5, 6, 7, 8, // data
        ]);

        assert_eq!(Ok(r), serialize_response(&response));
    }
}
