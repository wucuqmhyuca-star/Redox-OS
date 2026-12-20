#![feature(drop_guard)]

use std::io::{Read, Write};
use std::os::fd::AsRawFd;

use driver_graphics::GraphicsScheme;
use event::{user_data, EventQueue};
use pcid_interface::irq_helpers::pci_allocate_interrupt_vector;
use pcid_interface::PciFunctionHandle;

mod device;
use self::device::Device;

fn main() {
    pcid_interface::pci_daemon(daemon);
}

fn daemon(daemon: daemon::Daemon, mut pcid_handle: PciFunctionHandle) -> ! {
    let pci_config = pcid_handle.config();

    let mut name = pci_config.func.name();
    name.push_str("_ihdg");

    common::setup_logging(
        "graphics",
        "pci",
        &name,
        common::output_level(),
        common::file_level(),
    );

    log::info!("IHDG {}", pci_config.func.display());

    let device = Device::new(&mut pcid_handle, &pci_config.func)
        .expect("ihdgd: failed to initialize device");

    let irq_file = pci_allocate_interrupt_vector(&mut pcid_handle, "ihdgd");

    // Needs to be before GraphicsScheme::new to avoid a deadlock due to initnsmgr blocking on
    // /scheme/event as it is already blocked on opening /scheme/display.ihdg.*.
    // FIXME change the initnsmgr to not block on openat for the target scheme.
    let event_queue: EventQueue<Source> =
        EventQueue::new().expect("ihdgd: failed to create event queue");

    let mut scheme = GraphicsScheme::new(device, format!("display.ihdg.{}", name), false);

    user_data! {
        enum Source {
            Irq,
            Scheme,
        }
    }

    event_queue
        .subscribe(
            irq_file.irq_handle().as_raw_fd() as usize,
            Source::Irq,
            event::EventFlags::READ,
        )
        .unwrap();
    event_queue
        .subscribe(
            scheme.event_handle().raw(),
            Source::Scheme,
            event::EventFlags::READ,
        )
        .unwrap();

    libredox::call::setrens(0, 0).expect("ihdgd: failed to enter null namespace");

    daemon.ready();

    let all = [Source::Irq, Source::Scheme];
    for event in all
        .into_iter()
        .chain(event_queue.map(|e| e.expect("ihdgd: failed to get next event").user_data))
    {
        match event {
            Source::Irq => {
                let mut irq = [0; 8];
                irq_file.irq_handle().read(&mut irq).unwrap();
                // Intel graphics uses MSI/MSI-X, which are edge triggered and can be unmasked immediately
                irq_file.irq_handle().write(&irq).unwrap();
                if scheme.adapter_mut().handle_irq() {
                    Device::handle_events(&mut scheme);
                    scheme.tick().unwrap();
                }
            }
            Source::Scheme => {
                scheme
                    .tick()
                    .expect("ihdgd: failed to handle scheme events");
            }
        }
    }

    std::process::exit(0);
}
