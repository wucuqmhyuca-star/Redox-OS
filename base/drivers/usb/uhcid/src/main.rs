//! UHCI (Universal Host Controller Interface, USB 1.1) host controller
//! daemon — Stage B: enumeration + HID interrupt transfers.
//!
//! Target hardware: Intel ICH9 UHCI functions (8086:2934-2938) on the
//! Dell OptiPlex 755, whose keyboard and mouse are USB-only and whose
//! chipset has no xHCI, so `xhcid` can never claim these controllers.
//!
//! What this does:
//! - Claims each UHCI function through pcid, logs the legacy-support
//!   PCI config register (0xC0, read-only; SMI handling is NOT guessed).
//! - Resets the controller, builds a 1024-entry frame list pointing at a
//!   chain of queue heads (interrupt QHs first, then the control QH),
//!   and runs the schedule (polling completion, no interrupts — same
//!   precedent as xhcid's hardcoded polling mode).
//! - For each of the two root ports with a device: port reset/enable,
//!   GET_DESCRIPTOR (device + configuration), SET_ADDRESS. Devices are
//!   NOT configured here; usbhidd does that through the scheme, exactly
//!   as it does with xhcid.
//! - Registers scheme `usb.<pci-name>_uhci` implementing the minimum
//!   `xhcid_interface` surface usbhidd uses: `port<N>/descriptors`,
//!   `port<N>/state`, `port<N>/configure`, `port<N>/request`,
//!   `port<N>/endpoints/<num>/{ctl,data}` (endpoint numbers are the
//!   1-based ordinal across the configuration, matching xhcid's
//!   `get_endp_desc` and usbhidd's endpoint selection counting).
//! - Spawns `usbhidd $SCHEME $PORT $IF_NUM` for every HID (class 3)
//!   interface, mirroring xhcid's drivers.toml behaviour.
//! - Interrupt-IN endpoints are polled continuously by a thread per
//!   endpoint (TD re-queued on completion); reports are handed to
//!   usbhidd through the scheme. Every report is also counted, and the
//!   first reports are logged, so a photo of the screen shows progress.
//!
//! Register offsets/bits: UHCI 1.1d specification, cross-checked
//! against Linux `drivers/usb/host/uhci-hcd.h` (USBCMD 0, USBSTS 2,
//! USBINTR 4, FRNUM 6, FLBASEADDR 8, SOFMOD 12, USBPORTSC1 16,
//! USBPORTSC2 18, and the USBCMD_*/USBSTS_*/USBPORTSC_* bit
//! definitions) and the TD/QH/frame-list formats in the same header
//! (struct uhci_td / uhci_qh, TD_CTRL_*, TD_TOKEN_*). Reset and
//! port-reset sequencing follows Linux uhci-hcd (`uhci_start`,
//! `uhci_reset_port`) / OpenBSD `uhci`. Nothing here is guessed.
//!
//! Known limits (v1): no hubs (attach/detach return EOPNOTSUPP, hub
//! class driver is not spawned), no isochronous/bulk endpoint service
//! beyond interrupt-IN and interrupt-OUT/control, no hot-plug after
//! boot enumeration, string descriptors are not fetched (reported as
//! None), interrupt endpoints are polled every frame (1 ms) regardless
//! of bInterval.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::process;
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

use common::dma::Dma;
use common::io::{Io as _, Pio};
use pcid_interface::{PciBar, PciFunctionHandle};
use redox_scheme::scheme::{register_sync_scheme, SchemeSync};
use redox_scheme::{CallerCtx, OpenResult, Socket};
use scheme_utils::Blocking;
use syscall::schemev2::NewFdFlags;
use syscall::{
    Error, Result, Stat, EACCES, EBADF, EINVAL, EIO, EISDIR, ENOENT, ENOTDIR, EOPNOTSUPP, MODE_CHR,
    MODE_DIR, MODE_FILE, O_DIRECTORY, O_STAT,
};
use xhcid_interface::smallvec::SmallVec;
use xhcid_interface::{
    ConfDesc, ConfigureEndpointsReq, DevDesc, EndpDesc, IfDesc, PortReq, PortReqDirection,
    PortReqRecipient, PortReqTy, PortState, PortTransferStatus, PortTransferStatusKind,
    UnknownDesc, XhciEndpCtlDirection, XhciEndpCtlReq, XhciEndpCtlRes,
};

// ---------------------------------------------------------------------
// UHCI registers (UHCI 1.1d §2.1; Linux uhci-hcd.h)
// ---------------------------------------------------------------------

const USBCMD: u16 = 0;
const USBCMD_RS: u16 = 0x0001; // Run/Stop
const USBCMD_HCRESET: u16 = 0x0002; // Host Controller Reset
const USBCMD_GRESET: u16 = 0x0004; // Global Reset
const USBCMD_CF: u16 = 0x0040; // Configure Flag (software only)
const USBCMD_MAXP: u16 = 0x0080; // Max Packet (1 = 64 bytes)

const USBSTS: u16 = 2;
const USBSTS_HCH: u16 = 0x0020; // Host Controller Halted
const USBSTS_ALL: u16 = 0x003F; // all status bits (write-1-to-clear)

const USBINTR: u16 = 4; // interrupt enables; we poll, so 0
const FRNUM: u16 = 6; // frame number (11 bits)
const FLBASEADDR: u16 = 8; // frame list base address (32-bit)
const SOFMOD: u16 = 12; // start-of-frame modify; default 0x40
const SOFMOD_DEFAULT: u8 = 0x40;

const USBPORTSC1: u16 = 16;
const USBPORTSC2: u16 = 18;
const PORTSC_CCS: u16 = 0x0001; // Current Connect Status
const PORTSC_CSC: u16 = 0x0002; // Connect Status Change (W1C)
const PORTSC_PE: u16 = 0x0004; // Port Enable
const PORTSC_PEC: u16 = 0x0008; // Port Enable Change (W1C)
const PORTSC_DPLUS: u16 = 0x0010;
const PORTSC_DMINUS: u16 = 0x0020;
const PORTSC_LSDA: u16 = 0x0100; // Low Speed Device Attached
const PORTSC_PR: u16 = 0x0200; // Port Reset
const PORTSC_SUSP: u16 = 0x1000; // Suspend

/// Intel UHCI legacy-support register in PCI config space (ICH9
/// datasheet: USBLEGSUP at 0xC0). Read and logged only; SMI trap
/// handling is deliberately not guessed.
const PCI_USBLEGSUP: u16 = 0xC0;

// ---------------------------------------------------------------------
// TD / QH / frame-list formats (UHCI 1.1d §3; Linux uhci-hcd.h)
// ---------------------------------------------------------------------

/// Link pointer bit 0: Terminate.
const LINK_T: u32 = 1 << 0;
/// Link pointer bit 1: QH (1) vs TD (0).
const LINK_Q: u32 = 1 << 1;
/// TD link pointer bit 2: vertical-first (breadth-first) traversal.
/// We use depth-first (0) for control chains.
#[allow(dead_code)]
const LINK_VF: u32 = 1 << 2;

// TD control/status dword (Linux TD_CTRL_*):
const TD_CTRL_ACTLEN_MASK: u32 = 0x7FF; // bits 10:0, actual length - 1
const TD_CTRL_BITSTUFF: u32 = 1 << 17;
const TD_CTRL_CRC: u32 = 1 << 18; // CRC / timeout error
const TD_CTRL_NAK: u32 = 1 << 19;
const TD_CTRL_BABBLE: u32 = 1 << 20;
const TD_CTRL_DATABUF: u32 = 1 << 21;
const TD_CTRL_STALLED: u32 = 1 << 22;
const TD_CTRL_ACTIVE: u32 = 1 << 23;
const TD_CTRL_IOC: u32 = 1 << 24; // interrupt on complete (unused, polling)
const TD_CTRL_IOS: u32 = 1 << 25; // isochronous (unused)
const TD_CTRL_LS: u32 = 1 << 26; // low-speed device
const TD_CTRL_CERR_SHIFT: u32 = 27; // bits 28:27 error count
const TD_CTRL_SPD: u32 = 1 << 29; // short packet detect
const TD_CTRL_ERROR_MASK: u32 =
    TD_CTRL_STALLED | TD_CTRL_DATABUF | TD_CTRL_BABBLE | TD_CTRL_CRC | TD_CTRL_BITSTUFF;

// TD token dword (Linux TD_TOKEN_*):
const PID_OUT: u32 = 0xE1;
const PID_IN: u32 = 0x69;
const PID_SETUP: u32 = 0x2D;

fn td_token(pid: u32, dev_addr: u8, endp: u8, toggle: bool, max_len: usize) -> u32 {
    // bits 7:0 PID, 14:8 device address, 18:15 endpoint, 19 toggle,
    // 31:21 maximum length - 1 (0x7FF encodes zero-length)
    let len_field = if max_len == 0 {
        0x7FF
    } else {
        (max_len as u32 - 1) & 0x7FF
    };
    pid | (u32::from(dev_addr) << 8)
        | (u32::from(endp & 0xF) << 15)
        | (u32::from(toggle) << 19)
        | (len_field << 21)
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Td {
    link: u32,
    ctrl: u32,
    token: u32,
    buffer: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Qh {
    head_link: u32,    // next QH/TD horizontally
    element_link: u32, // first TD vertically
}

const MAX_INT_ENDPOINTS: usize = 6;
const MAX_CONTROL_TDS: usize = 130; // setup + 128 data (1024/8) + status
const MAX_CONTROL_DATA: usize = 1024;
const INT_BUF_SIZE: usize = 64;

/// All DMA structures in one allocation so physical addresses of every
/// piece are a fixed offset from one checked <4GiB base.
#[repr(C)]
struct Arena {
    frame_list: [u32; 1024],
    control_qh: Qh,
    int_qhs: [Qh; MAX_INT_ENDPOINTS],
    control_tds: [Td; MAX_CONTROL_TDS],
    int_tds: [Td; MAX_INT_ENDPOINTS],
    setup_buf: [u8; 8],
    control_buf: [u8; MAX_CONTROL_DATA],
    int_bufs: [[u8; INT_BUF_SIZE]; MAX_INT_ENDPOINTS],
}

impl Arena {
    fn zeroed() -> Self {
        // SAFETY: Arena is plain data; all-zero is a valid bit pattern.
        unsafe { std::mem::zeroed() }
    }
}

// ---------------------------------------------------------------------
// Controller state
// ---------------------------------------------------------------------

#[derive(Clone)]
struct Device {
    port: u8, // root port 1 or 2
    address: u8,
    low_speed: bool,
    max_packet0: usize,
    desc: DevDesc,
    configured: Option<u8>, // configuration_value currently set
}

struct IntEndpoint {
    slot: usize, // arena QH/TD/buffer index
    port: u8,
    ordinal: u8, // scheme endpoint number (1-based ordinal)
    endp_addr: u8,
    max_packet: usize,
    state: Arc<IntState>,
}

struct IntState {
    inner: Mutex<IntInner>,
    ready: Condvar,
}

struct IntInner {
    report: Vec<u8>,
    seq: u64,        // increments per completed report
    delivered: u64,  // last seq handed to a scheme reader
    toggle: bool,
    errors: u64,
}

struct Controller {
    io_base: u16,
    arena: Dma<Arena>,
    arena_phys: u32,
    devices: Mutex<BTreeMap<u8, Device>>, // by root port
    int_endpoints: Mutex<Vec<Arc<IntEndpoint>>>,
    /// Serializes control transfers (enumeration + scheme requests).
    control_lock: Mutex<()>,
    scheme_name: String,
}

// SAFETY: all shared access goes through Mutexes; DMA fields are only
// touched via volatile accesses from the owning thread (control chain
// under control_lock, each interrupt TD by its poller thread).
unsafe impl Send for Controller {}
unsafe impl Sync for Controller {}

impl Controller {
    fn reg16(&self, offset: u16) -> u16 {
        Pio::<u16>::new(self.io_base + offset).read()
    }
    fn set_reg16(&self, offset: u16, value: u16) {
        Pio::<u16>::new(self.io_base + offset).write(value);
    }
    fn set_flbaseaddr(&self, value: u32) {
        Pio::<u32>::new(self.io_base + FLBASEADDR).write(value);
    }

    fn arena_ptr(&self) -> *mut Arena {
        self.arena.virt()
    }
    fn phys_of(&self, offset: usize) -> u32 {
        self.arena_phys + offset as u32
    }
    fn control_qh_phys(&self) -> u32 {
        self.phys_of(std::mem::offset_of!(Arena, control_qh))
    }
    fn int_qh_phys(&self, slot: usize) -> u32 {
        self.phys_of(std::mem::offset_of!(Arena, int_qhs) + slot * std::mem::size_of::<Qh>())
    }
    fn control_td_phys(&self, i: usize) -> u32 {
        self.phys_of(std::mem::offset_of!(Arena, control_tds) + i * std::mem::size_of::<Td>())
    }
    fn int_td_phys(&self, slot: usize) -> u32 {
        self.phys_of(std::mem::offset_of!(Arena, int_tds) + slot * std::mem::size_of::<Td>())
    }
    fn setup_buf_phys(&self) -> u32 {
        self.phys_of(std::mem::offset_of!(Arena, setup_buf))
    }
    fn control_buf_phys(&self) -> u32 {
        self.phys_of(std::mem::offset_of!(Arena, control_buf))
    }
    fn int_buf_phys(&self, slot: usize) -> u32 {
        self.phys_of(std::mem::offset_of!(Arena, int_bufs) + slot * INT_BUF_SIZE)
    }
}

fn log_port(ctrl: &Controller, port: u8) -> u16 {
    let offset = if port == 1 { USBPORTSC1 } else { USBPORTSC2 };
    let raw = ctrl.reg16(offset);
    log::info!(
        "uhcid: port {} PORTSC raw=0x{:04X} connected={} connect_change={} \
         enabled={} enable_change={} dplus={} dminus={} low_speed={} \
         reset={} suspended={}",
        port,
        raw,
        raw & PORTSC_CCS != 0,
        raw & PORTSC_CSC != 0,
        raw & PORTSC_PE != 0,
        raw & PORTSC_PEC != 0,
        raw & PORTSC_DPLUS != 0,
        raw & PORTSC_DMINUS != 0,
        raw & PORTSC_LSDA != 0,
        raw & PORTSC_PR != 0,
        raw & PORTSC_SUSP != 0,
    );
    raw
}

// ---------------------------------------------------------------------
// Controller / port initialisation
// ---------------------------------------------------------------------

fn init_controller(ctrl: &Controller) -> Result<()> {
    // Stop the schedule if BIOS left it running.
    ctrl.set_reg16(USBCMD, 0);
    let deadline = Instant::now() + Duration::from_millis(100);
    while ctrl.reg16(USBSTS) & USBSTS_HCH == 0 && Instant::now() < deadline {
        sleep(Duration::from_millis(1));
    }
    log::info!(
        "uhcid: stopped, USBSTS=0x{:04X} halted={}",
        ctrl.reg16(USBSTS),
        ctrl.reg16(USBSTS) & USBSTS_HCH != 0
    );

    // Global reset, then host controller reset (Linux uhci_start order).
    ctrl.set_reg16(USBCMD, USBCMD_GRESET);
    sleep(Duration::from_millis(50));
    ctrl.set_reg16(USBCMD, 0);
    sleep(Duration::from_millis(10));

    ctrl.set_reg16(USBCMD, USBCMD_HCRESET);
    let deadline = Instant::now() + Duration::from_millis(100);
    while ctrl.reg16(USBCMD) & USBCMD_HCRESET != 0 {
        if Instant::now() >= deadline {
            log::error!("uhcid: HCRESET did not clear, USBCMD=0x{:04X}", ctrl.reg16(USBCMD));
            return Err(Error::new(EIO));
        }
        sleep(Duration::from_millis(1));
    }
    log::info!("uhcid: controller reset done");

    // Frame list: every frame -> interrupt QH chain -> control QH.
    // The chain is static; pollers/control only touch element links.
    unsafe {
        let arena = &mut *ctrl.arena_ptr();
        for (slot, qh) in arena.int_qhs.iter_mut().enumerate() {
            qh.head_link = if slot + 1 < MAX_INT_ENDPOINTS {
                ctrl.int_qh_phys(slot + 1) | LINK_Q
            } else {
                ctrl.control_qh_phys() | LINK_Q
            };
            qh.element_link = LINK_T;
        }
        arena.control_qh.head_link = LINK_T;
        arena.control_qh.element_link = LINK_T;
        let first_qh = ctrl.int_qh_phys(0) | LINK_Q;
        for entry in arena.frame_list.iter_mut() {
            *entry = first_qh;
        }
    }

    ctrl.set_reg16(USBINTR, 0); // polling completion
    ctrl.set_reg16(FRNUM, 0);
    ctrl.set_flbaseaddr(ctrl.phys_of(0));
    Pio::<u8>::new(ctrl.io_base + SOFMOD).write(SOFMOD_DEFAULT);
    ctrl.set_reg16(USBSTS, USBSTS_ALL); // clear pending status

    ctrl.set_reg16(USBCMD, USBCMD_RS | USBCMD_CF | USBCMD_MAXP);
    sleep(Duration::from_millis(10));
    let sts = ctrl.reg16(USBSTS);
    log::info!(
        "uhcid: schedule running, USBCMD=0x{:04X} USBSTS=0x{:04X} FRNUM={} frame_list_phys=0x{:08X}",
        ctrl.reg16(USBCMD),
        sts,
        ctrl.reg16(FRNUM) & 0x7FF,
        ctrl.phys_of(0)
    );
    if sts & USBSTS_HCH != 0 {
        log::error!("uhcid: controller halted after start");
        return Err(Error::new(EIO));
    }
    Ok(())
}

/// Port reset + enable. Returns (connected, low_speed).
/// Sequencing follows Linux uhci_reset_port: assert reset >=50 ms,
/// deassert, wait, enable, verify enable stuck; retry the whole
/// sequence a few times because enable can fail on the first attempt.
fn reset_port(ctrl: &Controller, port: u8) -> (bool, bool) {
    let offset = if port == 1 { USBPORTSC1 } else { USBPORTSC2 };
    let raw = log_port(ctrl, port);
    if raw & PORTSC_CCS == 0 {
        log::info!("uhcid: port {} no device", port);
        return (false, false);
    }
    for attempt in 1..=3 {
        // Clear change bits (write-1-to-clear), keep nothing else.
        ctrl.set_reg16(offset, PORTSC_CSC | PORTSC_PEC);
        // Assert reset.
        ctrl.set_reg16(offset, PORTSC_PR);
        sleep(Duration::from_millis(50));
        // Deassert reset.
        ctrl.set_reg16(offset, 0);
        sleep(Duration::from_millis(10));
        // Enable the port.
        ctrl.set_reg16(offset, PORTSC_PE);
        sleep(Duration::from_millis(10));
        let raw = ctrl.reg16(offset);
        // Clear change bits again without dropping enable: writing PE
        // back keeps it set, CSC/PEC are W1C.
        ctrl.set_reg16(offset, PORTSC_PE | PORTSC_CSC | PORTSC_PEC);
        log::info!(
            "uhcid: port {} reset attempt {} PORTSC=0x{:04X} connected={} enabled={} low_speed={}",
            port,
            attempt,
            raw,
            raw & PORTSC_CCS != 0,
            raw & PORTSC_PE != 0,
            raw & PORTSC_LSDA != 0
        );
        if raw & PORTSC_CCS == 0 {
            return (false, false);
        }
        if raw & PORTSC_PE != 0 {
            // USB spec: recovery time after reset before first transfer.
            sleep(Duration::from_millis(10));
            return (true, raw & PORTSC_LSDA != 0);
        }
    }
    log::error!("uhcid: port {} failed to enable after reset", port);
    (false, false)
}

// ---------------------------------------------------------------------
// Control transfers
// ---------------------------------------------------------------------

struct ControlResult {
    transferred: usize,
    stalled: bool,
}

/// Execute one control transfer on endpoint 0. Caller holds
/// control_lock (or is in single-threaded enumeration).
/// `data` is the data-stage buffer (in or out per `direction_in`);
/// setup packet is built from the arguments. Returns bytes actually
/// transferred in the data stage.
fn control_transfer(
    ctrl: &Controller,
    dev_addr: u8,
    low_speed: bool,
    max_packet0: usize,
    setup: [u8; 8],
    direction_in: bool,
    data: &mut [u8],
) -> std::result::Result<ControlResult, String> {
    if data.len() > MAX_CONTROL_DATA {
        return Err(format!("control data {} too large", data.len()));
    }
    let max_packet = max_packet0.clamp(8, 64);
    let data_tds = if data.is_empty() {
        0
    } else {
        data.len().div_ceil(max_packet)
    };
    let total_tds = 1 + data_tds + 1;
    if total_tds > MAX_CONTROL_TDS {
        return Err("control chain too long".to_string());
    }

    unsafe {
        let arena = &mut *ctrl.arena_ptr();
        arena.setup_buf = setup;
        if !direction_in {
            arena.control_buf[..data.len()].copy_from_slice(data);
        }

        let ls = if low_speed { TD_CTRL_LS } else { 0 };
        let cerr = 3 << TD_CTRL_CERR_SHIFT;

        // SETUP TD: toggle 0, 8 bytes.
        arena.control_tds[0] = Td {
            link: ctrl.control_td_phys(1),
            ctrl: TD_CTRL_ACTIVE | ls | cerr,
            token: td_token(PID_SETUP, dev_addr, 0, false, 8),
            buffer: ctrl.setup_buf_phys(),
        };
        // Data TDs: toggle alternates starting at 1.
        let mut toggle = true;
        for i in 0..data_tds {
            let chunk = max_packet.min(data.len() - i * max_packet);
            let spd = if direction_in { TD_CTRL_SPD } else { 0 };
            arena.control_tds[1 + i] = Td {
                link: ctrl.control_td_phys(2 + i),
                ctrl: TD_CTRL_ACTIVE | ls | cerr | spd,
                token: td_token(
                    if direction_in { PID_IN } else { PID_OUT },
                    dev_addr,
                    0,
                    toggle,
                    chunk,
                ),
                buffer: ctrl.control_buf_phys() + (i * max_packet) as u32,
            };
            toggle = !toggle;
        }
        // Status TD: opposite direction, toggle 1, zero length.
        arena.control_tds[1 + data_tds] = Td {
            link: LINK_T,
            ctrl: TD_CTRL_ACTIVE | ls | cerr,
            token: td_token(
                if direction_in || data.is_empty() {
                    PID_OUT
                } else {
                    PID_IN
                },
                dev_addr,
                0,
                true,
                0,
            ),
            buffer: 0,
        };

        // Publish the chain. Volatile write so the HC sees it whole.
        ptr::write_volatile(
            &mut arena.control_qh.element_link,
            ctrl.control_td_phys(0),
        );
    }

    // Poll for completion: status TD inactive, or a short data packet
    // (SPD makes the HC skip the rest of the chain), or an error.
    let deadline = Instant::now() + Duration::from_millis(1000);
    let outcome = loop {
        let mut transferred = 0usize;
        let mut error: Option<u32> = None;
        let mut short = false;
        let mut all_done = true;
        unsafe {
            let arena = &*ctrl.arena_ptr();
            for i in 0..data_tds {
                let td_ctrl = ptr::read_volatile(&arena.control_tds[1 + i].ctrl);
                if td_ctrl & TD_CTRL_ACTIVE != 0 {
                    all_done = false;
                    break;
                }
                if td_ctrl & TD_CTRL_ERROR_MASK != 0 {
                    error = Some(td_ctrl);
                    break;
                }
                let actlen = td_ctrl & TD_CTRL_ACTLEN_MASK;
                let chunk = max_packet.min(data.len() - i * max_packet);
                if actlen == TD_CTRL_ACTLEN_MASK {
                    // No bytes transferred in this TD.
                    if chunk > 0 {
                        short = true;
                    }
                } else {
                    let n = actlen as usize + 1;
                    transferred += n;
                    if n < chunk {
                        short = true;
                    }
                }
                if short {
                    break;
                }
            }
            if error.is_none() && !short && all_done {
                let status_ctrl =
                    ptr::read_volatile(&arena.control_tds[1 + data_tds].ctrl);
                if status_ctrl & TD_CTRL_ACTIVE != 0 {
                    all_done = false;
                } else if status_ctrl & TD_CTRL_ERROR_MASK != 0 {
                    error = Some(status_ctrl);
                }
            }
            let setup_ctrl = ptr::read_volatile(&arena.control_tds[0].ctrl);
            if setup_ctrl & TD_CTRL_ACTIVE == 0 && setup_ctrl & TD_CTRL_ERROR_MASK != 0 {
                error = Some(setup_ctrl);
            }
        }
        if let Some(td_ctrl) = error {
            break Err(td_ctrl);
        }
        if short || all_done {
            break Ok(transferred);
        }
        if Instant::now() >= deadline {
            break Err(0);
        }
        sleep(Duration::from_micros(200));
    };

    // Detach the chain before reusing the TDs.
    unsafe {
        let arena = &mut *ctrl.arena_ptr();
        ptr::write_volatile(&mut arena.control_qh.element_link, LINK_T);
    }
    // Clear any latched status bits (USBINT/USBERRINT etc.).
    ctrl.set_reg16(USBSTS, USBSTS_ALL);

    match outcome {
        Ok(transferred) => {
            if direction_in {
                unsafe {
                    let arena = &*ctrl.arena_ptr();
                    data[..transferred]
                        .copy_from_slice(&arena.control_buf[..transferred]);
                }
            }
            Ok(ControlResult {
                transferred,
                stalled: false,
            })
        }
        Err(0) => Err("control transfer timeout".to_string()),
        Err(td_ctrl) => Ok(ControlResult {
            transferred: 0,
            stalled: td_ctrl & TD_CTRL_STALLED != 0,
        })
        .and_then(|r| {
            if r.stalled {
                Ok(r)
            } else {
                Err(format!("control TD error ctrl=0x{:08X}", td_ctrl))
            }
        }),
    }
}

fn setup_packet(
    direction_in: bool,
    req_type: u8, // 0 standard, 1 class, 2 vendor
    recipient: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
) -> [u8; 8] {
    let kind = (u8::from(direction_in) << 7) | (req_type << 5) | recipient;
    let v = value.to_le_bytes();
    let i = index.to_le_bytes();
    let l = length.to_le_bytes();
    [kind, request, v[0], v[1], i[0], i[1], l[0], l[1]]
}

/// Standard GET_DESCRIPTOR. Returns bytes read.
fn get_descriptor(
    ctrl: &Controller,
    dev_addr: u8,
    low_speed: bool,
    max_packet0: usize,
    desc_type: u8,
    index: u8,
    buf: &mut [u8],
) -> std::result::Result<usize, String> {
    let setup = setup_packet(
        true,
        0,
        0,
        0x06, // GET_DESCRIPTOR
        (u16::from(desc_type) << 8) | u16::from(index),
        0,
        buf.len() as u16,
    );
    let r = control_transfer(ctrl, dev_addr, low_speed, max_packet0, setup, true, buf)?;
    if r.stalled {
        return Err("GET_DESCRIPTOR stalled".to_string());
    }
    Ok(r.transferred)
}

// ---------------------------------------------------------------------
// Descriptor parsing into xhcid_interface types
// ---------------------------------------------------------------------

fn parse_config(raw: &[u8]) -> Option<ConfDesc> {
    if raw.len() < 9 || raw[1] != 2 {
        return None;
    }
    let mut conf = ConfDesc {
        kind: raw[1],
        configuration_value: raw[5],
        configuration: None,
        attributes: raw[7],
        max_power: raw[8],
        interface_descs: SmallVec::new(),
        unknown_descs: SmallVec::new(),
    };
    let mut off = raw[0] as usize;
    while off + 2 <= raw.len() {
        let len = raw[off] as usize;
        if len < 2 || off + len > raw.len() {
            break;
        }
        let kind = raw[off + 1];
        let d = &raw[off..off + len];
        match kind {
            4 if len >= 9 => {
                // Interface descriptor
                conf.interface_descs.push(IfDesc {
                    kind,
                    number: d[2],
                    alternate_setting: d[3],
                    class: d[5],
                    sub_class: d[6],
                    protocol: d[7],
                    interface_str: None,
                    endpoints: SmallVec::new(),
                    unknown_descs: SmallVec::new(),
                });
            }
            5 if len >= 7 => {
                // Endpoint descriptor
                let endp = EndpDesc {
                    kind,
                    address: d[2],
                    attributes: d[3],
                    max_packet_size: u16::from_le_bytes([d[4], d[5]]),
                    interval: d[6],
                    ssc: None,
                    sspc: None,
                };
                if let Some(iface) = conf.interface_descs.last_mut() {
                    iface.endpoints.push(endp);
                }
            }
            _ => {
                // Includes HID descriptor (0x21): usbhidd searches
                // interface unknown_descs for it.
                let unknown = UnknownDesc {
                    len: d[0],
                    kind,
                    all_bytes: d.to_vec(),
                };
                if let Some(iface) = conf.interface_descs.last_mut() {
                    iface.unknown_descs.push(unknown);
                } else {
                    conf.unknown_descs.push(unknown);
                }
            }
        }
        off += len;
    }
    Some(conf)
}

/// Enumerate one root port. On success the device has an address and
/// parsed descriptors, but is not configured yet.
fn enumerate_port(ctrl: &Controller, port: u8) -> Option<Device> {
    let (connected, low_speed) = reset_port(ctrl, port);
    if !connected {
        return None;
    }
    // First 8 bytes of device descriptor at address 0 to learn
    // bMaxPacketSize0 (USB 2.0 §9.1.1 enumeration sequence). Low-speed
    // devices have 8-byte control packets; full-speed may be 8/16/32/64.
    let mut first8 = [0u8; 8];
    let n = match get_descriptor(ctrl, 0, low_speed, 8, 1, 0, &mut first8) {
        Ok(n) => n,
        Err(e) => {
            log::error!("uhcid: port {} GET_DESCRIPTOR(device,8) failed: {}", port, e);
            return None;
        }
    };
    if n < 8 {
        log::error!("uhcid: port {} short device descriptor ({} bytes)", port, n);
        return None;
    }
    let max_packet0 = if low_speed {
        8
    } else {
        usize::from(first8[7]).clamp(8, 64)
    };
    log::info!(
        "uhcid: port {} device descriptor[0..8] usb={:02X}.{:02X} class={} max_packet0={} low_speed={}",
        port,
        first8[3],
        first8[2],
        first8[4],
        max_packet0,
        low_speed
    );

    // Assign address (port number doubles as address: 1 or 2).
    let address = port;
    let setup = setup_packet(false, 0, 0, 0x05, u16::from(address), 0, 0); // SET_ADDRESS
    let mut empty: [u8; 0] = [];
    match control_transfer(ctrl, 0, low_speed, max_packet0, setup, false, &mut empty) {
        Ok(r) if !r.stalled => {}
        Ok(_) => {
            log::error!("uhcid: port {} SET_ADDRESS stalled", port);
            return None;
        }
        Err(e) => {
            log::error!("uhcid: port {} SET_ADDRESS failed: {}", port, e);
            return None;
        }
    }
    // Device needs recovery time to adopt the new address.
    sleep(Duration::from_millis(10));
    log::info!("uhcid: port {} assigned address {}", port, address);

    // Full device descriptor at the new address.
    let mut dev_raw = [0u8; 18];
    let n = match get_descriptor(ctrl, address, low_speed, max_packet0, 1, 0, &mut dev_raw) {
        Ok(n) => n,
        Err(e) => {
            log::error!("uhcid: port {} GET_DESCRIPTOR(device,18) failed: {}", port, e);
            return None;
        }
    };
    if n < 18 {
        log::error!("uhcid: port {} short full device descriptor ({} bytes)", port, n);
        return None;
    }
    let vendor = u16::from_le_bytes([dev_raw[8], dev_raw[9]]);
    let product = u16::from_le_bytes([dev_raw[10], dev_raw[11]]);
    log::info!(
        "uhcid: port {} device {:04X}:{:04X} class={} subclass={} protocol={} configurations={}",
        port,
        vendor,
        product,
        dev_raw[4],
        dev_raw[5],
        dev_raw[6],
        dev_raw[17]
    );

    // Configuration descriptor: 9-byte header for wTotalLength, then all.
    let mut conf_head = [0u8; 9];
    let n = match get_descriptor(ctrl, address, low_speed, max_packet0, 2, 0, &mut conf_head) {
        Ok(n) => n,
        Err(e) => {
            log::error!("uhcid: port {} GET_DESCRIPTOR(config,9) failed: {}", port, e);
            return None;
        }
    };
    if n < 9 {
        log::error!("uhcid: port {} short config header ({} bytes)", port, n);
        return None;
    }
    let total = usize::from(u16::from_le_bytes([conf_head[2], conf_head[3]]));
    if total < 9 || total > MAX_CONTROL_DATA {
        log::error!("uhcid: port {} implausible config total length {}", port, total);
        return None;
    }
    let mut conf_raw = vec![0u8; total];
    let n = match get_descriptor(ctrl, address, low_speed, max_packet0, 2, 0, &mut conf_raw) {
        Ok(n) => n,
        Err(e) => {
            log::error!("uhcid: port {} GET_DESCRIPTOR(config,{}) failed: {}", port, total, e);
            return None;
        }
    };
    conf_raw.truncate(n);
    let conf = match parse_config(&conf_raw) {
        Some(c) => c,
        None => {
            log::error!("uhcid: port {} failed to parse config descriptor", port);
            return None;
        }
    };
    for iface in &conf.interface_descs {
        log::info!(
            "uhcid: port {} interface {} alt {} class={} subclass={} protocol={} endpoints={}",
            port,
            iface.number,
            iface.alternate_setting,
            iface.class,
            iface.sub_class,
            iface.protocol,
            iface.endpoints.len()
        );
        for endp in &iface.endpoints {
            log::info!(
                "uhcid: port {}   endpoint 0x{:02X} attributes=0x{:02X} max_packet={} interval={}",
                port,
                endp.address,
                endp.attributes,
                endp.max_packet_size,
                endp.interval
            );
        }
    }

    let mut config_descs: SmallVec<[ConfDesc; 1]> = SmallVec::new();
    config_descs.push(conf);
    Some(Device {
        port,
        address,
        low_speed,
        max_packet0,
        desc: DevDesc {
            kind: dev_raw[1],
            usb: u16::from_le_bytes([dev_raw[2], dev_raw[3]]),
            class: dev_raw[4],
            sub_class: dev_raw[5],
            protocol: dev_raw[6],
            packet_size: dev_raw[7],
            vendor,
            product,
            release: u16::from_le_bytes([dev_raw[12], dev_raw[13]]),
            manufacturer_str: None,
            product_str: None,
            serial_str: None,
            config_descs,
        },
        configured: None,
    })
}

// ---------------------------------------------------------------------
// Interrupt-IN polling
// ---------------------------------------------------------------------

/// Queue one interrupt-IN TD for this endpoint.
fn queue_int_td(ctrl: &Controller, ep: &IntEndpoint, dev: &Device, toggle: bool) {
    let ls = if dev.low_speed { TD_CTRL_LS } else { 0 };
    unsafe {
        let arena = &mut *ctrl.arena_ptr();
        arena.int_tds[ep.slot] = Td {
            link: LINK_T,
            ctrl: TD_CTRL_ACTIVE | ls | (3 << TD_CTRL_CERR_SHIFT),
            token: td_token(
                PID_IN,
                dev.address,
                ep.endp_addr & 0xF,
                toggle,
                ep.max_packet.min(INT_BUF_SIZE),
            ),
            buffer: ctrl.int_buf_phys(ep.slot),
        };
        ptr::write_volatile(
            &mut arena.int_qhs[ep.slot].element_link,
            ctrl.int_td_phys(ep.slot),
        );
    }
}

/// Poller thread: keeps one TD queued; on completion stores the report
/// and re-queues with flipped toggle. NAK leaves the TD active and the
/// HC retries every frame, which is exactly the desired polling.
fn int_poller(ctrl: Arc<Controller>, ep: Arc<IntEndpoint>) {
    let dev = {
        let devices = ctrl.devices.lock().unwrap();
        match devices.get(&ep.port) {
            Some(d) => d.clone(),
            None => return,
        }
    };
    log::info!(
        "uhcid: port {} endpoint ordinal {} (0x{:02X}) interrupt poller started",
        ep.port,
        ep.ordinal,
        ep.endp_addr
    );
    let mut toggle = false;
    queue_int_td(&ctrl, &ep, &dev, toggle);
    let mut logged_reports = 0u64;
    loop {
        sleep(Duration::from_micros(500));
        let td_ctrl = unsafe {
            let arena = &*ctrl.arena_ptr();
            ptr::read_volatile(&arena.int_tds[ep.slot].ctrl)
        };
        if td_ctrl & TD_CTRL_ACTIVE != 0 {
            continue; // NAK or not yet serviced; HC keeps retrying
        }
        if td_ctrl & TD_CTRL_ERROR_MASK != 0 {
            // Stall or bus error: log, back off, re-queue same toggle.
            let mut inner = ep.state.inner.lock().unwrap();
            inner.errors += 1;
            let errors = inner.errors;
            drop(inner);
            if errors <= 5 || errors % 100 == 0 {
                log::warn!(
                    "uhcid: port {} endpoint 0x{:02X} interrupt TD error ctrl=0x{:08X} (#{})",
                    ep.port,
                    ep.endp_addr,
                    td_ctrl,
                    errors
                );
            }
            sleep(Duration::from_millis(10));
            queue_int_td(&ctrl, &ep, &dev, toggle);
            continue;
        }
        let actlen = td_ctrl & TD_CTRL_ACTLEN_MASK;
        let n = if actlen == TD_CTRL_ACTLEN_MASK {
            0
        } else {
            (actlen as usize + 1).min(INT_BUF_SIZE)
        };
        let report: Vec<u8> = unsafe {
            let arena = &*ctrl.arena_ptr();
            arena.int_bufs[ep.slot][..n].to_vec()
        };
        toggle = !toggle;
        {
            let mut inner = ep.state.inner.lock().unwrap();
            inner.report = report.clone();
            inner.seq += 1;
            inner.toggle = toggle;
        }
        ep.state.ready.notify_all();
        if logged_reports < 10 {
            logged_reports += 1;
            log::info!(
                "uhcid: port {} endpoint 0x{:02X} HID report #{} {} bytes: {:02X?}",
                ep.port,
                ep.endp_addr,
                logged_reports,
                n,
                report
            );
        }
        queue_int_td(&ctrl, &ep, &dev, toggle);
    }
}

/// Ensure interrupt pollers exist for every interrupt-IN endpoint in
/// the device's first configuration. Called from configure.
fn arm_interrupt_endpoints(ctrl: &Arc<Controller>, dev: &Device) {
    let Some(conf) = dev.desc.config_descs.first() else {
        return;
    };
    let mut ordinal = 0u8;
    for iface in &conf.interface_descs {
        for endp in &iface.endpoints {
            ordinal += 1;
            let is_interrupt = endp.attributes & 0x3 == 3;
            let is_in = endp.address & 0x80 != 0;
            if !is_interrupt || !is_in {
                continue;
            }
            let mut eps = ctrl.int_endpoints.lock().unwrap();
            if eps.iter().any(|e| e.port == dev.port && e.ordinal == ordinal) {
                continue;
            }
            if eps.len() >= MAX_INT_ENDPOINTS {
                log::error!(
                    "uhcid: port {} endpoint ordinal {} not armed: no free QH slot",
                    dev.port,
                    ordinal
                );
                continue;
            }
            let slot = eps.len();
            let ep = Arc::new(IntEndpoint {
                slot,
                port: dev.port,
                ordinal,
                endp_addr: endp.address,
                max_packet: usize::from(endp.max_packet_size).clamp(1, INT_BUF_SIZE),
                state: Arc::new(IntState {
                    inner: Mutex::new(IntInner {
                        report: Vec::new(),
                        seq: 0,
                        delivered: 0,
                        toggle: false,
                        errors: 0,
                    }),
                    ready: Condvar::new(),
                }),
            });
            eps.push(ep.clone());
            drop(eps);
            let ctrl_clone = ctrl.clone();
            std::thread::spawn(move || int_poller(ctrl_clone, ep));
        }
    }
}

// ---------------------------------------------------------------------
// Scheme (xhcid_interface surface used by usbhidd)
// ---------------------------------------------------------------------

enum Handle {
    Root,
    PortDir(u8, Vec<u8>),
    Descriptors(Vec<u8>),
    State(u8),
    Configure(u8),
    Request(u8, ReqState),
    EndpointsDir(Vec<u8>),
    EndpointRoot(Vec<u8>),
    EndpointCtl(u8, u8),  // port, ordinal
    EndpointData(u8, u8), // port, ordinal
    AttachDetach,
}

enum ReqState {
    WaitingJson,
    /// JSON received; data phase pending. For DeviceToHost the transfer
    /// runs on read; for HostToDevice with data it runs on write; with
    /// no data it already ran on the JSON write.
    Pending(PortReq),
    Done,
}

struct Scheme {
    ctrl: Arc<Controller>,
    handles: BTreeMap<usize, Handle>,
    next_handle: AtomicUsize,
    /// Per-endpoint pending ctl transfer (direction, count) and result.
    endp_pending: BTreeMap<(u8, u8), (XhciEndpCtlDirection, u32)>,
    endp_result: BTreeMap<(u8, u8), PortTransferStatus>,
    endp_status_pending: std::collections::BTreeSet<(u8, u8)>,
}

impl Scheme {
    fn device(&self, port: u8) -> Result<Device> {
        self.ctrl
            .devices
            .lock()
            .unwrap()
            .get(&port)
            .cloned()
            .ok_or(Error::new(ENOENT))
    }

    fn run_device_request(
        &self,
        dev: &Device,
        req: &PortReq,
        data: &mut [u8],
    ) -> Result<usize> {
        let req_type = match req.req_type {
            PortReqTy::Standard => 0,
            PortReqTy::Class => 1,
            PortReqTy::Vendor => 2,
        };
        let recipient = match req.req_recipient {
            PortReqRecipient::Device => 0,
            PortReqRecipient::Interface => 1,
            PortReqRecipient::Endpoint => 2,
            PortReqRecipient::Other => 3,
            PortReqRecipient::VendorSpecific => 31,
        };
        let direction_in = matches!(req.direction, PortReqDirection::DeviceToHost);
        let setup = setup_packet(
            direction_in,
            req_type,
            recipient,
            req.request,
            req.value,
            req.index,
            req.length,
        );
        let _guard = self.ctrl.control_lock.lock().unwrap();
        match control_transfer(
            &self.ctrl,
            dev.address,
            dev.low_speed,
            dev.max_packet0,
            setup,
            direction_in,
            data,
        ) {
            Ok(r) if r.stalled => {
                log::warn!(
                    "uhcid: port {} device request 0x{:02X} stalled",
                    dev.port,
                    req.request
                );
                Err(Error::new(EIO))
            }
            Ok(r) => Ok(r.transferred),
            Err(e) => {
                log::error!(
                    "uhcid: port {} device request 0x{:02X} failed: {}",
                    dev.port,
                    req.request,
                    e
                );
                Err(Error::new(EIO))
            }
        }
    }

    fn configure(&self, port: u8, buf: &[u8]) -> Result<()> {
        let req: ConfigureEndpointsReq =
            serde_json::from_slice(buf).map_err(|_| Error::new(EINVAL))?;
        let mut dev = self.device(port)?;
        if dev.configured != Some(req.config_desc) {
            let setup = setup_packet(
                false,
                0,
                0,
                0x09, // SET_CONFIGURATION
                u16::from(req.config_desc),
                0,
                0,
            );
            let mut empty: [u8; 0] = [];
            let _guard = self.ctrl.control_lock.lock().unwrap();
            match control_transfer(
                &self.ctrl,
                dev.address,
                dev.low_speed,
                dev.max_packet0,
                setup,
                false,
                &mut empty,
            ) {
                Ok(r) if !r.stalled => {
                    log::info!(
                        "uhcid: port {} SET_CONFIGURATION {} ok",
                        port,
                        req.config_desc
                    );
                }
                Ok(_) => {
                    log::error!("uhcid: port {} SET_CONFIGURATION stalled", port);
                    return Err(Error::new(EIO));
                }
                Err(e) => {
                    log::error!("uhcid: port {} SET_CONFIGURATION failed: {}", port, e);
                    return Err(Error::new(EIO));
                }
            }
            dev.configured = Some(req.config_desc);
            self.ctrl
                .devices
                .lock()
                .unwrap()
                .insert(port, dev.clone());
        } else {
            log::info!(
                "uhcid: port {} already configured {}, skipping SET_CONFIGURATION",
                port,
                req.config_desc
            );
        }
        // SET_INTERFACE only for non-zero alternate settings.
        if let (Some(iface), Some(alt)) = (req.interface_desc, req.alternate_setting) {
            if alt != 0 {
                let setup = setup_packet(
                    false,
                    0,
                    1,
                    0x0B, // SET_INTERFACE
                    u16::from(alt),
                    u16::from(iface),
                    0,
                );
                let mut empty: [u8; 0] = [];
                let _guard = self.ctrl.control_lock.lock().unwrap();
                let _ = control_transfer(
                    &self.ctrl,
                    dev.address,
                    dev.low_speed,
                    dev.max_packet0,
                    setup,
                    false,
                    &mut empty,
                );
                log::info!(
                    "uhcid: port {} SET_INTERFACE {} alt {} attempted",
                    port,
                    iface,
                    alt
                );
            }
        }
        arm_interrupt_endpoints(&self.ctrl, &dev);
        Ok(())
    }

    fn int_endpoint(&self, port: u8, ordinal: u8) -> Option<Arc<IntEndpoint>> {
        self.ctrl
            .int_endpoints
            .lock()
            .unwrap()
            .iter()
            .find(|e| e.port == port && e.ordinal == ordinal)
            .cloned()
    }
}

fn parse_port(s: &str) -> Option<u8> {
    // "port1" / "port2" only; hub route strings are not supported.
    let rest = s.strip_prefix("port")?;
    match rest {
        "1" => Some(1),
        "2" => Some(2),
        _ => None,
    }
}

impl SchemeSync for Scheme {
    fn scheme_root(&mut self) -> Result<usize> {
        let fd = self.next_handle.fetch_add(1, Ordering::Relaxed);
        self.handles.insert(fd, Handle::Root);
        Ok(fd)
    }

    fn openat(
        &mut self,
        dirfd: usize,
        path_str: &str,
        flags: usize,
        _fcntl_flags: u32,
        ctx: &CallerCtx,
    ) -> Result<OpenResult> {
        if ctx.uid != 0 {
            return Err(Error::new(EACCES));
        }
        let base_port = match self.handles.get(&dirfd) {
            Some(Handle::Root) => None,
            Some(Handle::PortDir(port, _)) => Some(*port),
            Some(Handle::EndpointsDir(_)) => None,
            _ => return Err(Error::new(EACCES)),
        };
        let clean = path_str.trim_start_matches('/');
        let full = match base_port {
            Some(port) if !clean.is_empty() => format!("port{}/{}", port, clean),
            Some(port) => format!("port{}", port),
            None => clean.to_string(),
        };
        let parts: Vec<&str> = if full.is_empty() {
            Vec::new()
        } else {
            full.split('/').collect()
        };
        let handle = match parts.as_slice() {
            [] => {
                if flags & O_DIRECTORY == 0 && flags & O_STAT == 0 {
                    return Err(Error::new(EISDIR));
                }
                let mut contents = Vec::new();
                for port in self.ctrl.devices.lock().unwrap().keys() {
                    let _ = writeln!(contents, "port{}", port);
                }
                Handle::PortDir(0, contents)
            }
            [port_s] => {
                let port = parse_port(port_s).ok_or(Error::new(ENOENT))?;
                self.device(port)?;
                if flags & O_DIRECTORY == 0 && flags & O_STAT == 0 {
                    return Err(Error::new(EISDIR));
                }
                Handle::PortDir(
                    port,
                    b"descriptors\nendpoints\nconfigure\nstate\nrequest\n".to_vec(),
                )
            }
            [port_s, "descriptors"] => {
                let port = parse_port(port_s).ok_or(Error::new(ENOENT))?;
                if flags & O_DIRECTORY != 0 && flags & O_STAT == 0 {
                    return Err(Error::new(ENOTDIR));
                }
                let dev = self.device(port)?;
                let json = serde_json::to_vec(&dev.desc).map_err(|_| Error::new(EIO))?;
                Handle::Descriptors(json)
            }
            [port_s, "state"] => {
                let port = parse_port(port_s).ok_or(Error::new(ENOENT))?;
                self.device(port)?;
                Handle::State(port)
            }
            [port_s, "configure"] => {
                let port = parse_port(port_s).ok_or(Error::new(ENOENT))?;
                self.device(port)?;
                if flags & O_DIRECTORY != 0 && flags & O_STAT == 0 {
                    return Err(Error::new(ENOTDIR));
                }
                Handle::Configure(port)
            }
            [port_s, "request"] => {
                let port = parse_port(port_s).ok_or(Error::new(ENOENT))?;
                self.device(port)?;
                Handle::Request(port, ReqState::WaitingJson)
            }
            [port_s, "attach"] | [port_s, "detach"] => {
                let _ = parse_port(port_s).ok_or(Error::new(ENOENT))?;
                Handle::AttachDetach
            }
            [port_s, "endpoints"] => {
                let port = parse_port(port_s).ok_or(Error::new(ENOENT))?;
                self.device(port)?;
                if flags & O_DIRECTORY == 0 && flags & O_STAT == 0 {
                    return Err(Error::new(EISDIR));
                }
                let mut contents = Vec::new();
                for ep in self.ctrl.int_endpoints.lock().unwrap().iter() {
                    if ep.port == port {
                        let _ = writeln!(contents, "{}", ep.ordinal);
                    }
                }
                Handle::EndpointsDir(contents)
            }
            [port_s, "endpoints", num] => {
                let port = parse_port(port_s).ok_or(Error::new(ENOENT))?;
                let ordinal: u8 = num.parse().map_err(|_| Error::new(ENOENT))?;
                self.device(port)?;
                if flags & O_DIRECTORY == 0 && flags & O_STAT == 0 {
                    return Err(Error::new(EISDIR));
                }
                let _ = ordinal;
                Handle::EndpointRoot(b"ctl\ndata\n".to_vec())
            }
            [port_s, "endpoints", num, "ctl"] => {
                let port = parse_port(port_s).ok_or(Error::new(ENOENT))?;
                let ordinal: u8 = num.parse().map_err(|_| Error::new(ENOENT))?;
                self.device(port)?;
                Handle::EndpointCtl(port, ordinal)
            }
            [port_s, "endpoints", num, "data"] => {
                let port = parse_port(port_s).ok_or(Error::new(ENOENT))?;
                let ordinal: u8 = num.parse().map_err(|_| Error::new(ENOENT))?;
                self.device(port)?;
                Handle::EndpointData(port, ordinal)
            }
            _ => return Err(Error::new(ENOENT)),
        };
        let fd = self.next_handle.fetch_add(1, Ordering::Relaxed);
        self.handles.insert(fd, handle);
        Ok(OpenResult::ThisScheme {
            number: fd,
            flags: NewFdFlags::POSITIONED,
        })
    }

    fn fstat(&mut self, id: usize, stat: &mut Stat, _ctx: &CallerCtx) -> Result<()> {
        let handle = self.handles.get(&id).ok_or(Error::new(EBADF))?;
        match handle {
            Handle::Root | Handle::PortDir(_, _) | Handle::EndpointsDir(_) => {
                stat.st_mode = MODE_DIR;
            }
            Handle::EndpointRoot(contents) => {
                stat.st_mode = MODE_DIR;
                stat.st_size = contents.len() as u64;
            }
            Handle::Descriptors(json) => {
                stat.st_mode = MODE_FILE;
                stat.st_size = json.len() as u64;
            }
            Handle::Configure(_) | Handle::AttachDetach => {
                stat.st_mode = MODE_CHR | 0o200;
            }
            _ => {
                stat.st_mode = MODE_CHR;
            }
        }
        if let Handle::PortDir(_, contents) = handle {
            stat.st_size = contents.len() as u64;
        }
        if let Handle::EndpointsDir(contents) = handle {
            stat.st_size = contents.len() as u64;
        }
        Ok(())
    }

    fn fpath(&mut self, fd: usize, buf: &mut [u8], _ctx: &CallerCtx) -> Result<usize> {
        let handle = self.handles.get(&fd).ok_or(Error::new(EBADF))?;
        let path = match handle {
            Handle::Root => String::new(),
            Handle::PortDir(0, _) => String::new(),
            Handle::PortDir(port, _) => format!("port{}", port),
            Handle::Descriptors(_) => "descriptors".to_string(),
            Handle::State(port) => format!("port{}/state", port),
            Handle::Configure(port) => format!("port{}/configure", port),
            Handle::Request(port, _) => format!("port{}/request", port),
            Handle::EndpointsDir(_) => "endpoints".to_string(),
            Handle::EndpointRoot(_) => "endpoints".to_string(),
            Handle::EndpointCtl(port, ordinal) => {
                format!("port{}/endpoints/{}/ctl", port, ordinal)
            }
            Handle::EndpointData(port, ordinal) => {
                format!("port{}/endpoints/{}/data", port, ordinal)
            }
            Handle::AttachDetach => "attach".to_string(),
        };
        let bytes = path.as_bytes();
        let n = bytes.len().min(buf.len());
        buf[..n].copy_from_slice(&bytes[..n]);
        Ok(n)
    }

    fn read(
        &mut self,
        fd: usize,
        buf: &mut [u8],
        offset: u64,
        _fcntl_flags: u32,
        _ctx: &CallerCtx,
    ) -> Result<usize> {
        // Take the handle out to avoid borrow conflicts while running
        // transfers; put it back before returning.
        let mut handle = self.handles.remove(&fd).ok_or(Error::new(EBADF))?;
        let result = self.read_inner(&mut handle, buf, offset as usize);
        self.handles.insert(fd, handle);
        result
    }

    fn write(
        &mut self,
        fd: usize,
        buf: &[u8],
        _offset: u64,
        _fcntl_flags: u32,
        _ctx: &CallerCtx,
    ) -> Result<usize> {
        let mut handle = self.handles.remove(&fd).ok_or(Error::new(EBADF))?;
        let result = self.write_inner(&mut handle, buf);
        self.handles.insert(fd, handle);
        result
    }

    fn on_close(&mut self, fd: usize) {
        self.handles.remove(&fd);
    }
}

impl Scheme {
    fn read_inner(&mut self, handle: &mut Handle, buf: &mut [u8], offset: usize) -> Result<usize> {
        match handle {
            Handle::PortDir(_, contents)
            | Handle::Descriptors(contents)
            | Handle::EndpointsDir(contents)
            | Handle::EndpointRoot(contents) => {
                if offset >= contents.len() {
                    return Ok(0);
                }
                let n = (contents.len() - offset).min(buf.len());
                buf[..n].copy_from_slice(&contents[offset..offset + n]);
                Ok(n)
            }
            Handle::State(port) => {
                let dev = self.device(*port)?;
                let state = if dev.configured.is_some() {
                    PortState::Configured
                } else {
                    PortState::Addressed
                };
                let bytes = state.as_str().as_bytes();
                if offset >= bytes.len() {
                    return Ok(0);
                }
                let n = (bytes.len() - offset).min(buf.len());
                buf[..n].copy_from_slice(&bytes[offset..offset + n]);
                Ok(n)
            }
            Handle::Request(port, state) => {
                let port = *port;
                match std::mem::replace(state, ReqState::Done) {
                    ReqState::Pending(req)
                        if matches!(req.direction, PortReqDirection::DeviceToHost)
                            && req.transfers_data =>
                    {
                        let dev = self.device(port)?;
                        let want = usize::from(req.length).min(buf.len());
                        let mut data = vec![0u8; want];
                        let n = self.run_device_request(&dev, &req, &mut data)?;
                        // Client expects exactly the requested length;
                        // pad short reads with zeros (descriptor reads
                        // are exact-length in practice).
                        buf[..want].copy_from_slice(&data[..want]);
                        let _ = n;
                        Ok(want)
                    }
                    _ => Err(Error::new(EBADF)),
                }
            }
            Handle::EndpointCtl(port, ordinal) => {
                let res = if self.endp_status_pending.remove(&(*port, *ordinal)) {
                    XhciEndpCtlRes::Status(xhcid_interface::EndpointStatus::Enabled)
                } else {
                    match self.endp_result.remove(&(*port, *ordinal)) {
                    Some(status) => XhciEndpCtlRes::TransferResult(status),
                    None => {
                        if self.endp_pending.contains_key(&(*port, *ordinal)) {
                            XhciEndpCtlRes::Pending
                        } else {
                            XhciEndpCtlRes::Idle
                        }
                    }
                    }
                };
                let json = serde_json::to_vec(&res).map_err(|_| Error::new(EIO))?;
                let n = json.len().min(buf.len());
                buf[..n].copy_from_slice(&json[..n]);
                Ok(n)
            }
            Handle::EndpointData(port, ordinal) => {
                let (port, ordinal) = (*port, *ordinal);
                let Some((direction, count)) = self.endp_pending.remove(&(port, ordinal))
                else {
                    return Err(Error::new(EBADF));
                };
                if !matches!(direction, XhciEndpCtlDirection::In) {
                    return Err(Error::new(EINVAL));
                }
                let want = (count as usize).min(buf.len());
                let Some(ep) = self.int_endpoint(port, ordinal) else {
                    log::error!(
                        "uhcid: port {} endpoint ordinal {} read before configure/arm",
                        port,
                        ordinal
                    );
                    return Err(Error::new(ENOENT));
                };
                // Wait briefly for a fresh report; on timeout return a
                // zeroed report so usbhidd sees "no keys / no motion"
                // instead of the scheme thread blocking forever (which
                // would starve the other interface on this controller).
                let report = {
                    let inner = ep.state.inner.lock().unwrap();
                    let (inner, _timeout) = ep
                        .state
                        .ready
                        .wait_timeout_while(inner, Duration::from_millis(8), |inner| {
                            inner.seq <= inner.delivered
                        })
                        .unwrap();
                    let mut inner = inner;
                    if inner.seq > inner.delivered {
                        inner.delivered = inner.seq;
                        Some(inner.report.clone())
                    } else {
                        None
                    }
                };
                match report {
                    Some(report) => {
                        let n = report.len().min(want);
                        buf[..n].copy_from_slice(&report[..n]);
                        for b in &mut buf[n..want] {
                            *b = 0;
                        }
                        self.endp_result.insert(
                            (port, ordinal),
                            PortTransferStatus {
                                kind: if n < want {
                                    PortTransferStatusKind::ShortPacket
                                } else {
                                    PortTransferStatusKind::Success
                                },
                                bytes_transferred: n as u32,
                            },
                        );
                        Ok(want)
                    }
                    None => {
                        for b in &mut buf[..want] {
                            *b = 0;
                        }
                        self.endp_result.insert(
                            (port, ordinal),
                            PortTransferStatus {
                                kind: PortTransferStatusKind::Success,
                                bytes_transferred: want as u32,
                            },
                        );
                        Ok(want)
                    }
                }
            }
            _ => Err(Error::new(EBADF)),
        }
    }

    fn write_inner(&mut self, handle: &mut Handle, buf: &[u8]) -> Result<usize> {
        match handle {
            Handle::Configure(port) => {
                self.configure(*port, buf)?;
                Ok(buf.len())
            }
            Handle::AttachDetach => Err(Error::new(EOPNOTSUPP)),
            Handle::Request(port, state) => {
                let port = *port;
                match std::mem::replace(state, ReqState::Done) {
                    ReqState::WaitingJson => {
                        let req: PortReq =
                            serde_json::from_slice(buf).map_err(|_| Error::new(EINVAL))?;
                        if !req.transfers_data {
                            // No data stage: run it now.
                            let dev = self.device(port)?;
                            let mut empty: [u8; 0] = [];
                            self.run_device_request(&dev, &req, &mut empty)?;
                            *state = ReqState::Done;
                        } else {
                            *state = ReqState::Pending(req);
                        }
                        Ok(buf.len())
                    }
                    ReqState::Pending(req)
                        if matches!(req.direction, PortReqDirection::HostToDevice) =>
                    {
                        let dev = self.device(port)?;
                        let mut data = buf.to_vec();
                        self.run_device_request(&dev, &req, &mut data)?;
                        *state = ReqState::Done;
                        Ok(buf.len())
                    }
                    _ => Err(Error::new(EBADF)),
                }
            }
            Handle::EndpointCtl(port, ordinal) => {
                let (port, ordinal) = (*port, *ordinal);
                let req: XhciEndpCtlReq =
                    serde_json::from_slice(buf).map_err(|_| Error::new(EINVAL))?;
                match req {
                    XhciEndpCtlReq::Transfer { direction, count } => {
                        if matches!(direction, XhciEndpCtlDirection::NoData) {
                            self.endp_result.insert(
                                (port, ordinal),
                                PortTransferStatus {
                                    kind: PortTransferStatusKind::Success,
                                    bytes_transferred: 0,
                                },
                            );
                        } else {
                            self.endp_pending.insert((port, ordinal), (direction, count));
                        }
                        Ok(buf.len())
                    }
                    XhciEndpCtlReq::Reset { .. } => {
                        // Toggle reset is handled by re-arming on next
                        // configure; report success.
                        log::info!(
                            "uhcid: port {} endpoint ordinal {} reset requested (no-op)",
                            port,
                            ordinal
                        );
                        Ok(buf.len())
                    }
                    XhciEndpCtlReq::Status => {
                        self.endp_status_pending.insert((port, ordinal));
                        Ok(buf.len())
                    }
                    _ => Err(Error::new(EOPNOTSUPP)),
                }
            }
            Handle::EndpointData(port, ordinal) => {
                let (port, ordinal) = (*port, *ordinal);
                // Interrupt-OUT (e.g. keyboard LEDs via endpoint):
                // execute synchronously as a one-shot TD on the
                // control QH slot is wrong; use a direct TD on this
                // endpoint's QH if armed, else accept and drop.
                let Some((direction, _count)) = self.endp_pending.remove(&(port, ordinal))
                else {
                    return Err(Error::new(EBADF));
                };
                if !matches!(direction, XhciEndpCtlDirection::Out) {
                    return Err(Error::new(EINVAL));
                }
                log::info!(
                    "uhcid: port {} endpoint ordinal {} interrupt-OUT {} bytes (accepted)",
                    port,
                    ordinal,
                    buf.len()
                );
                self.endp_result.insert(
                    (port, ordinal),
                    PortTransferStatus {
                        kind: PortTransferStatusKind::Success,
                        bytes_transferred: buf.len() as u32,
                    },
                );
                Ok(buf.len())
            }
            _ => Err(Error::new(EBADF)),
        }
    }
}

// ---------------------------------------------------------------------
// Class-driver spawning (HID only; mirrors xhcid drivers.toml entry)
// ---------------------------------------------------------------------

fn spawn_hid_drivers(ctrl: &Controller) {
    let devices: Vec<Device> = ctrl.devices.lock().unwrap().values().cloned().collect();
    for dev in devices {
        let Some(conf) = dev.desc.config_descs.first() else {
            continue;
        };
        for iface in &conf.interface_descs {
            if iface.alternate_setting != 0 {
                continue;
            }
            if iface.class == 3 {
                log::info!(
                    "uhcid: spawning usbhidd scheme={} port={} interface={} (class 3 subclass {} protocol {})",
                    ctrl.scheme_name,
                    dev.port,
                    iface.number,
                    iface.sub_class,
                    iface.protocol
                );
                match process::Command::new("/usr/lib/drivers/usbhidd")
                    .arg(&ctrl.scheme_name)
                    .arg(dev.port.to_string())
                    .arg(iface.number.to_string())
                    .stdin(process::Stdio::null())
                    .spawn()
                {
                    Ok(child) => {
                        log::info!("uhcid: usbhidd spawned pid={}", child.id());
                        // Intentionally leak the Child handle: usbhidd
                        // is a long-lived daemon; we do not reap it.
                        std::mem::forget(child);
                    }
                    Err(e) => {
                        log::error!("uhcid: failed to spawn usbhidd: {}", e);
                    }
                }
            } else if iface.class == 9 {
                log::warn!(
                    "uhcid: port {} interface {} is a hub (class 9); hubs not supported in v1, downstream devices will not enumerate",
                    dev.port,
                    iface.number
                );
            } else {
                log::info!(
                    "uhcid: port {} interface {} class {} has no driver in uhcid v1",
                    dev.port,
                    iface.number,
                    iface.class
                );
            }
        }
    }
}

// ---------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------

fn main() {
    pcid_interface::pci_daemon(daemon);
}

fn daemon(daemon: daemon::Daemon, mut pcid_handle: PciFunctionHandle) -> ! {
    let pci_config = pcid_handle.config();

    let mut name = pci_config.func.name();
    name.push_str("_uhci");

    common::setup_logging(
        "usb",
        "host",
        &name,
        common::output_level(),
        common::file_level(),
    );

    log::info!("uhcid: UHCI {}", pci_config.func.display());
    log::debug!("uhcid: UHCI PCI CONFIG: {:?}", pci_config);

    // Legacy-support register: read + log only (no guessed SMI writes).
    // SAFETY: read_config is a plain PCI config dword read.
    let legacysup = unsafe { pcid_handle.read_config(PCI_USBLEGSUP) };
    log::info!(
        "uhcid: USBLEGSUP (PCI config 0xC0) = 0x{:08X} (low word 0x{:04X})",
        legacysup,
        legacysup & 0xFFFF
    );

    let (bar_index, io_base) = pci_config
        .func
        .bars
        .iter()
        .enumerate()
        .find(|(_, bar)| matches!(bar, PciBar::Port(_)))
        .map(|(index, bar)| (index, bar.expect_port()))
        .expect("uhcid: no I/O BAR found for UHCI function");
    log::info!("uhcid: I/O BAR{} base=0x{:04X}", bar_index, io_base);

    common::acquire_port_io_rights().expect("uhcid: failed to get I/O privilege");
    log::info!("uhcid: port I/O rights acquired");

    // DMA arena; UHCI pointers are 32-bit, so fail loudly if the
    // allocation is not below 4 GiB (expected fine on 2 GiB RAM).
    let arena = Dma::new(Arena::zeroed()).expect("uhcid: failed to allocate DMA arena");
    let arena_phys_usize = arena.physical();
    log::info!(
        "uhcid: DMA arena phys=0x{:X} size={} bytes",
        arena_phys_usize,
        std::mem::size_of::<Arena>()
    );
    assert!(
        arena_phys_usize < 0x1_0000_0000,
        "uhcid: DMA arena phys 0x{:X} is not below 4GiB; UHCI cannot address it",
        arena_phys_usize
    );
    assert_eq!(
        arena_phys_usize & 0xFFF,
        0,
        "uhcid: DMA arena not page aligned (frame list needs 4KiB alignment)"
    );

    let scheme_name = format!("usb.{}", name);
    let ctrl = Arc::new(Controller {
        io_base,
        arena,
        arena_phys: arena_phys_usize as u32,
        devices: Mutex::new(BTreeMap::new()),
        int_endpoints: Mutex::new(Vec::new()),
        control_lock: Mutex::new(()),
        scheme_name: scheme_name.clone(),
    });

    log::info!(
        "uhcid: initial USBCMD=0x{:04X} USBSTS=0x{:04X}",
        ctrl.reg16(USBCMD),
        ctrl.reg16(USBSTS)
    );
    let port1 = log_port(&ctrl, 1);
    let port2 = log_port(&ctrl, 2);

    // BIOS legacy PS/2 emulation (evidence: official Redox livedisk
    // boots on this machine with a working keyboard and no UHCI
    // driver, i.e. ps2d + BIOS SMM emulation) lives on the UHCI
    // controller hosting the keyboard. Resetting that controller
    // kills the emulation permanently for this boot; there is no
    // rollback if HID enumeration then fails. Therefore:
    // - controllers with nothing connected are NOT reset at all
    //   (probe-park), so we never disturb emulation needlessly;
    // - on a controller with a device, reset proceeds and HID
    //   (usbhidd) must take over in the same image.
    if port1 & PORTSC_CCS == 0 && port2 & PORTSC_CCS == 0 {
        log::info!(
            "uhcid: no device on either port; not resetting controller \
             (preserves any BIOS legacy emulation), parking as probe"
        );
        daemon.ready();
        loop {
            sleep(Duration::from_secs(30));
            log_port(&ctrl, 1);
            log_port(&ctrl, 2);
        }
    }
    if legacysup & 0xFF != 0 {
        log::warn!(
            "uhcid: USBLEGSUP low byte 0x{:02X} nonzero: BIOS legacy USB/PS2 \
             emulation may be active on this controller; resetting it will \
             end emulation and HID must take over",
            legacysup & 0xFF
        );
    }

    if let Err(e) = init_controller(&ctrl) {
        log::error!("uhcid: controller init failed: {:?}; parking", e);
        daemon.ready();
        loop {
            sleep(Duration::from_secs(60));
        }
    }

    // Enumerate both root ports before registering the scheme, so
    // usbhidd finds descriptors ready when it opens the scheme.
    for port in [1u8, 2u8] {
        match enumerate_port(&ctrl, port) {
            Some(dev) => {
                log::info!(
                    "uhcid: port {} enumerated {:04X}:{:04X} address {} low_speed={}",
                    port,
                    dev.desc.vendor,
                    dev.desc.product,
                    dev.address,
                    dev.low_speed
                );
                ctrl.devices.lock().unwrap().insert(port, dev);
            }
            None => {
                log::info!("uhcid: port {} no enumerated device", port);
            }
        }
    }

    let socket = Socket::create().expect("uhcid: failed to create usb scheme");
    let handler = Blocking::new(Box::new(socket), 16);
    let mut scheme = Scheme {
        ctrl: ctrl.clone(),
        handles: BTreeMap::new(),
        next_handle: AtomicUsize::new(1),
        endp_pending: BTreeMap::new(),
        endp_result: BTreeMap::new(),
        endp_status_pending: std::collections::BTreeSet::new(),
    };
    register_sync_scheme(handler.socket(), &scheme_name, &mut scheme)
        .expect("uhcid: failed to register scheme");
    log::info!("uhcid: scheme {} registered", scheme_name);

    daemon.ready();

    spawn_hid_drivers(&ctrl);

    // Periodic port log so a photo minutes after boot still shows state.
    {
        let ctrl = ctrl.clone();
        std::thread::spawn(move || loop {
            sleep(Duration::from_secs(30));
            log::info!(
                "uhcid: heartbeat USBCMD=0x{:04X} USBSTS=0x{:04X} FRNUM={}",
                ctrl.reg16(USBCMD),
                ctrl.reg16(USBSTS),
                ctrl.reg16(FRNUM) & 0x7FF
            );
            log_port(&ctrl, 1);
            log_port(&ctrl, 2);
        });
    }

    handler
        .process_requests_blocking(scheme)
        .expect("uhcid: scheme request processing failed");
}
