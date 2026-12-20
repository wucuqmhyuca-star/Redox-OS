//! UHCI (Universal Host Controller Interface, USB 1.1) host controller
//! daemon — probe-only milestone.
//!
//! Target hardware: Intel ICH9 UHCI functions (8086:2934-2938) on the
//! Dell OptiPlex 755, whose keyboard and mouse are USB-only and whose
//! chipset has no xHCI, so `xhcid` can never claim these controllers.
//!
//! This milestone only claims each UHCI function through pcid, reads the
//! command/status/port registers over the I/O BAR, and logs what it
//! finds. It deliberately does NOT reset the controller, enable ports,
//! or start the schedule: enumeration comes in the next milestone, after
//! the probe log from real hardware confirms the register reads.
//!
//! Register offsets and bit meanings are from the UHCI 1.1d
//! specification, cross-checked against Linux `drivers/usb/host/
//! uhci-hcd.h` (USBCMD 0, USBSTS 2, USBPORTSC1 16, USBPORTSC2 18 and the
//! USBPORTSC_* bit definitions). Nothing here is guessed.

use std::thread::sleep;
use std::time::Duration;

use common::io::{Io as _, Pio};
use pcid_interface::{PciBar, PciFunctionHandle};

/// USB Command register (UHCI 1.1d §2.1.1; Linux uhci-hcd.h: USBCMD).
const USBCMD: u16 = 0;
/// USBCMD bit 0: Run/Stop.
const USBCMD_RS: u16 = 0x0001;
/// USBCMD bit 6: Configure Flag (software only).
const USBCMD_CF: u16 = 0x0040;

/// USB Status register (UHCI 1.1d §2.1.2; Linux uhci-hcd.h: USBSTS).
const USBSTS: u16 = 2;
/// USBSTS bit 5: Host Controller Halted.
const USBSTS_HCH: u16 = 0x0020;

/// Port 1 Status and Control register (UHCI 1.1d §2.1.7;
/// Linux uhci-hcd.h: USBPORTSC1). Port 2 is at +2 (USBPORTSC2).
const USBPORTSC1: u16 = 16;
const USBPORTSC2: u16 = 18;
/// PORTSC bit 0: Current Connect Status (device present).
const PORTSC_CCS: u16 = 0x0001;
/// PORTSC bit 1: Connect Status Change.
const PORTSC_CSC: u16 = 0x0002;
/// PORTSC bit 2: Port Enable.
const PORTSC_PE: u16 = 0x0004;
/// PORTSC bit 3: Port Enable Change.
const PORTSC_PEC: u16 = 0x0008;
/// PORTSC bit 4: D+ line status high.
const PORTSC_DPLUS: u16 = 0x0010;
/// PORTSC bit 5: D- line status high.
const PORTSC_DMINUS: u16 = 0x0020;
/// PORTSC bit 8: Low Speed Device Attached.
const PORTSC_LSDA: u16 = 0x0100;
/// PORTSC bit 9: Port Reset.
const PORTSC_PR: u16 = 0x0200;
/// PORTSC bit 12: Suspend.
const PORTSC_SUSP: u16 = 0x1000;

fn log_port(io_base: u16, port: u16, offset: u16) {
    let raw = Pio::<u16>::new(io_base + offset).read();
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
}

fn main() {
    pcid_interface::pci_daemon(daemon);
}

fn daemon(daemon: daemon::Daemon, pcid_handle: PciFunctionHandle) -> ! {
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

    // The UHCI register block lives in an I/O BAR (BAR4 / PCI offset 0x20
    // on Intel parts). Rather than assume the index, take the first port
    // BAR pcid reported and log which one it was; on the ICH9 this is
    // expected to be BAR4.
    let (bar_index, io_base) = pci_config
        .func
        .bars
        .iter()
        .enumerate()
        .find(|(_, bar)| matches!(bar, PciBar::Port(_)))
        .map(|(index, bar)| (index, bar.expect_port()))
        .expect("uhcid: no I/O BAR found for UHCI function");
    log::info!(
        "uhcid: I/O BAR{} base=0x{:04X}",
        bar_index,
        io_base
    );

    common::acquire_port_io_rights().expect("uhcid: failed to get I/O privilege");
    log::info!("uhcid: port I/O rights acquired");

    let usbcmd = Pio::<u16>::new(io_base + USBCMD).read();
    log::info!(
        "uhcid: USBCMD raw=0x{:04X} running={} config_flag={}",
        usbcmd,
        usbcmd & USBCMD_RS != 0,
        usbcmd & USBCMD_CF != 0,
    );

    let usbsts = Pio::<u16>::new(io_base + USBSTS).read();
    log::info!(
        "uhcid: USBSTS raw=0x{:04X} halted={}",
        usbsts,
        usbsts & USBSTS_HCH != 0,
    );

    log_port(io_base, 1, USBPORTSC1);
    log_port(io_base, 2, USBPORTSC2);

    log::info!("uhcid: probe complete, staying alive (no reset, no port enable yet)");

    daemon.ready();

    // Probe-only: park forever so pcid-spawner does not treat the driver
    // as failed. Re-probe periodically so a device plugged in after boot
    // still shows up in the log during hardware bring-up.
    loop {
        sleep(Duration::from_secs(5));
        log_port(io_base, 1, USBPORTSC1);
        log_port(io_base, 2, USBPORTSC2);
    }
}
