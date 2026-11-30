// Copyright 2019 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::sync::Arc;
use std::sync::MutexGuard;

use base::info;
use remain::sorted;
use sync::Mutex;
use thiserror::Error;
use usb_util::DeviceSpeed;

use super::interrupter::Error as InterrupterError;
use super::interrupter::Interrupter;
use super::xhci_backend_device::BackendType;
use super::xhci_backend_device::XhciBackendDevice;
use super::xhci_regs::XhciRegs;
use super::xhci_regs::MAX_PORTS;
use super::xhci_regs::PORTSC_CONNECT_STATUS_CHANGE;
use super::xhci_regs::PORTSC_CURRENT_CONNECT_STATUS;
use super::xhci_regs::PORTSC_PLS_POLLING;
use super::xhci_regs::PORTSC_PLS_RXDETECT;
use super::xhci_regs::PORTSC_PLS_U0;
use super::xhci_regs::PORTSC_PORT_ENABLED;
use super::xhci_regs::PORTSC_PORT_LINK_STATE_MASK;
use super::xhci_regs::PORTSC_PORT_LINK_STATE_SHIFT;
use super::xhci_regs::PORTSC_PORT_SPEED_MASK;
use super::xhci_regs::PORTSC_PORT_SPEED_SHIFT;
use super::xhci_regs::PORTSC_RESET_VALUE;
use super::xhci_regs::USB2_PORTS_END;
use super::xhci_regs::USB2_PORTS_START;
use super::xhci_regs::USB3_PORTS_END;
use super::xhci_regs::USB3_PORTS_START;
use crate::register_space::Register;
use crate::usb::backend::device::BackendDeviceType;

#[sorted]
#[derive(Error, Debug)]
pub enum Error {
    #[error("all suitable ports already attached")]
    AllPortsAttached,
    #[error("device already detached from port {0}")]
    AlreadyDetached(u8),
    #[error("failed to attach device to port {port_id}: {reason}")]
    Attach {
        port_id: u8,
        reason: InterrupterError,
    },
    #[error("failed to detach device from port {port_id}: {reason}")]
    Detach {
        port_id: u8,
        reason: InterrupterError,
    },
    #[error("device {bus}:{addr}:{vid:04x}:{pid:04x} is not attached")]
    NoSuchDevice {
        bus: u8,
        addr: u8,
        vid: u16,
        pid: u16,
    },
    #[error("port {0} does not exist")]
    NoSuchPort(u8),
}

type Result<T> = std::result::Result<T, Error>;

const PORT_CONNECTION_STATUS: u32 = PORTSC_CURRENT_CONNECT_STATUS
    | PORTSC_CONNECT_STATUS_CHANGE
    | PORTSC_PORT_ENABLED
    | PORTSC_PORT_LINK_STATE_MASK
    | PORTSC_PORT_SPEED_MASK;

/// A port on usb hub. It could have a device connected to it.
pub struct UsbPort {
    ty: BackendType,
    port_id: u8,
    portsc: Register<u32>,
    interrupter: Arc<Mutex<Interrupter>>,
    backend_device: Mutex<Option<Arc<Mutex<BackendDeviceType>>>>,
}

impl UsbPort {
    /// Create a new usb port that has nothing connected to it.
    pub fn new(
        ty: BackendType,
        port_id: u8,
        portsc: Register<u32>,
        interrupter: Arc<Mutex<Interrupter>>,
    ) -> UsbPort {
        UsbPort {
            ty,
            port_id,
            portsc,
            interrupter,
            backend_device: Mutex::new(None),
        }
    }

    fn port_id(&self) -> u8 {
        self.port_id
    }

    /// Detach current connected backend. Returns an error when there is no backend connected.
    pub fn detach(&self) -> Result<()> {
        match self.backend_device().take() {
            Some(backend_device) => {
                backend_device.lock().stop();
            }
            None => {
                return Err(Error::AlreadyDetached(self.port_id));
            }
        };
        info!("usb_hub: device detached from port {}", self.port_id);
        self.send_device_disconnected_event()
            .map_err(|reason| Error::Detach {
                port_id: self.port_id,
                reason,
            })
    }

    /// Get current connected backend.
    pub fn backend_device(&self) -> MutexGuard<Option<Arc<Mutex<BackendDeviceType>>>> {
        self.backend_device.lock()
    }

    fn is_attached(&self) -> bool {
        self.backend_device().is_some()
    }

    fn reset(&self) -> std::result::Result<(), InterrupterError> {
        // A host controller reset puts the port back to its reset value -- an empty port has to
        // read PLS = RxDetect again, not whatever link state the driver last wrote -- and then
        // re-announces whatever is still plugged in.
        let device = self.backend_device().clone();
        self.portsc.set_value(PORTSC_RESET_VALUE);
        if let Some(device) = device {
            let speed = device.lock().get_speed();
            self.send_device_connected_event(speed)?;
        }
        Ok(())
    }

    fn attach(
        &self,
        device: Arc<Mutex<BackendDeviceType>>,
    ) -> std::result::Result<(), InterrupterError> {
        info!("usb_hub: backend attached to port {}", self.port_id);
        let speed = device.lock().get_speed();
        let mut locked = self.backend_device();
        assert!(locked.is_none());
        *locked = Some(device);
        self.send_device_connected_event(speed)
    }

    fn send_device_connected_event(
        &self,
        speed: Option<DeviceSpeed>,
    ) -> std::result::Result<(), InterrupterError> {
        // Default speed ID mapping in xHCI 7.2.2.1.1.
        let speed_id: u32 = match speed {
            None => 0,
            Some(DeviceSpeed::Full) => 1,
            Some(DeviceSpeed::Low) => 2,
            Some(DeviceSpeed::High) => 3,
            Some(DeviceSpeed::Super) => 4,
            Some(DeviceSpeed::SuperPlus) => 5,
        };
        // A USB 2 port is enabled by the guest's port reset. A USB 3 port
        // reaches U0 and enables as part of link training.
        let (link, enabled) = match self.ty {
            BackendType::Usb2 => (PORTSC_PLS_POLLING, 0),
            BackendType::Usb3 => (PORTSC_PLS_U0, PORTSC_PORT_ENABLED),
        };
        self.portsc.replace_bits(
            PORT_CONNECTION_STATUS,
            PORTSC_CURRENT_CONNECT_STATUS
                | PORTSC_CONNECT_STATUS_CHANGE
                | enabled
                | (link << PORTSC_PORT_LINK_STATE_SHIFT)
                | (speed_id << PORTSC_PORT_SPEED_SHIFT),
        );
        self.interrupter.lock().port_status_changed(self.port_id)
    }

    /// Inform the guest kernel that device has been detached.
    fn send_device_disconnected_event(&self) -> std::result::Result<(), InterrupterError> {
        self.portsc.replace_bits(
            PORT_CONNECTION_STATUS,
            PORTSC_CONNECT_STATUS_CHANGE | (PORTSC_PLS_RXDETECT << PORTSC_PORT_LINK_STATE_SHIFT),
        );
        self.interrupter.lock().port_status_changed(self.port_id)
    }
}

/// UsbHub is a set of usb ports.
pub struct UsbHub {
    ports: Vec<Arc<UsbPort>>,
}

impl UsbHub {
    /// Create usb hub with no device attached.
    pub fn new(regs: &XhciRegs, interrupter: Arc<Mutex<Interrupter>>) -> UsbHub {
        let mut ports = Vec::new();
        // Each port should have a portsc register.
        assert_eq!(MAX_PORTS as usize, regs.portsc.len());

        for i in USB2_PORTS_START..USB2_PORTS_END {
            ports.push(Arc::new(UsbPort::new(
                BackendType::Usb2,
                i + 1,
                regs.portsc[i as usize].clone(),
                interrupter.clone(),
            )));
        }

        for i in USB3_PORTS_START..USB3_PORTS_END {
            ports.push(Arc::new(UsbPort::new(
                BackendType::Usb3,
                i + 1,
                regs.portsc[i as usize].clone(),
                interrupter.clone(),
            )));
        }
        UsbHub { ports }
    }

    /// Reset all ports.
    pub fn reset(&self) -> Result<()> {
        for p in &self.ports {
            p.reset().map_err(|reason| Error::Detach {
                port_id: p.port_id(),
                reason,
            })?;
        }
        Ok(())
    }

    /// Get a specific port of the hub.
    pub fn get_port(&self, port_id: u8) -> Option<Arc<UsbPort>> {
        if port_id == 0 || port_id > MAX_PORTS {
            return None;
        }
        let port_index = (port_id - 1) as usize;
        Some(self.ports.get(port_index)?.clone())
    }

    /// Connect backend to next empty port.
    pub fn connect_backend(&self, backend: Arc<Mutex<BackendDeviceType>>) -> Result<u8> {
        for port in &self.ports {
            if port.is_attached() {
                continue;
            }
            if port.ty != backend.lock().get_backend_type() {
                continue;
            }
            let port_id = port.port_id();
            port.attach(backend)
                .map_err(|reason| Error::Attach { port_id, reason })?;
            return Ok(port_id);
        }
        Err(Error::AllPortsAttached)
    }

    /// Disconnect device from port. Returns false if port id is not valid or could not be
    /// disonnected.
    pub fn disconnect_port(&self, port_id: u8) -> Result<()> {
        match self.get_port(port_id) {
            Some(port) => port.detach(),
            None => Err(Error::NoSuchPort(port_id)),
        }
    }
}

#[cfg(test)]
mod tests {
    use base::pagesize;
    use base::Event;
    use vm_memory::GuestAddress;
    use vm_memory::GuestMemory;

    use super::*;
    use crate::usb::xhci::xhci_regs::init_xhci_mmio_space_and_regs;

    #[test]
    fn port_status_reports_usb2_and_usb3_hotplug() {
        let (_mmio, regs) = init_xhci_mmio_space_and_regs();
        let mem = GuestMemory::new(&[(GuestAddress(0), pagesize() as u64)]).unwrap();
        let interrupter = Arc::new(Mutex::new(
            Interrupter::new(mem, Event::new().unwrap(), &regs).unwrap(),
        ));
        let hub = UsbHub::new(&regs, interrupter);
        let usb2 = hub.get_port(USB2_PORTS_START + 1).unwrap();
        let usb3 = hub.get_port(USB3_PORTS_START + 1).unwrap();

        for (port, speed, connected_status) in [
            (&usb2, DeviceSpeed::High, 0x0002_0ee1),
            (&usb3, DeviceSpeed::Super, 0x0002_1203),
        ] {
            port.send_device_connected_event(Some(speed)).unwrap();
            assert_eq!(port.portsc.get_value(), connected_status);

            port.send_device_disconnected_event().unwrap();
            assert_eq!(port.portsc.get_value(), 0x0002_02a0);
        }
    }
}
