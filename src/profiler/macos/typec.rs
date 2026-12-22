//! USB Type-C port profiling using IOKit
//!
//! Registry layout on Apple silicon (`ioreg -p IOService -t`):
//!
//! ```text
//! AppleHPMDevice@38
//!   Port-USB-C@1             <AppleTCControllerType10 (M1/M2) | AppleHPMInterfaceType10 (M3+)> : IOPort
//!     CC                     <IOPortTransportStateCC>
//!       SOP                  <IOPortTransportComponentCCUSBPDSOP>  - partner identity
//!       SOP'                 <IOPortTransportComponentCCUSBPDSOPp> - cable e-marker identity
//!
//! AppleT8112USBXHCI@00000000
//!   usb-drd0-port-hs@00100000  <AppleUSB20XHCIARMPort : AppleUSBHostPort>
//!     "locationID" = 0x00100000                    - bus 0 port 1
//!     "UsbIOPort"  = "IOService:/.../Port-USB-C@1" - registry path of the connector
//! ```
//!
//! The `UsbIOPort` property on root ports is what links the connector to the USB tree.
//!
//! A dock or display can also have its own xHCI controller tunnelled to the host over PCIe via Thunderbolt/USB4. That bus has no `UsbIOPort` so is linked via the Thunderbolt tree instead:
//!
//! ```text
//! Port-USB-C@3
//!   CIO                      <IOPortTransportStateCIO> "UID" = first device switch UID
//! acio2
//!   ...IOThunderboltControllerType5          <- controller for the port
//!     IOThunderboltPort@7/IOThunderboltSwitchType5 (host root switch)
//!       IOThunderboltPort@1/.../IOThunderboltSwitchUSB4 "UID" = CIO UID
//! apciec2/.../pcic2-bridge@0 "Thunderbolt Path" = "...acio2/.../IOThunderboltControllerType5/..."
//!   .../AppleUSBXHCIPCI@20000000 "locationID" = 0x20000000 - bus 32 tunnelled via Port-USB-C@3
//! ```
//!
//! Native USB3 tunnelling of a USB4 connection uses the root ports so is covered by `UsbIOPort`.
//!
//! Property semantics are taken from observation and [whatcable](https://github.com/darrylmorley/whatcable).
use super::*;
use crate::usb::pd::PdIdentity;
use crate::usb::typec::*;
use crate::usb::PortPath;

use core_foundation::{
    array::CFArray, base::CFTypeRef, boolean::CFBoolean, dictionary::CFDictionary, number::CFNumber,
};
use core_foundation_sys::base::kCFAllocatorDefault;
use io_kit_sys::{
    IOObjectConformsTo, IORegistryEntryCreateCFProperty, IORegistryEntryGetChildIterator,
    IORegistryEntryGetParentEntry, IORegistryEntryGetPath, IOServiceMatching,
};
use std::ffi::{c_char, CStr};

/// Superclass of the connector services on all Apple silicon generations
const PORT_CLASS: &CStr = c"IOPort";
/// Root and hub ports of XHCI controllers
const HOST_PORT_CLASS: &CStr = c"AppleUSBHostPort";
/// Partner identity
const SOP_CLASS: &CStr = c"IOPortTransportComponentCCUSBPDSOP";
/// Cable e-marker identity
const SOP_PRIME_CLASS: &CStr = c"IOPortTransportComponentCCUSBPDSOPp";
/// CC transport state, parent of SOP nodes
const CC_CLASS: &CStr = c"IOPortTransportStateCC";
/// Converged I/O (Thunderbolt/USB4) transport state
const CIO_CLASS: &CStr = c"IOPortTransportStateCIO";
/// Thunderbolt switch: host root switches and those in connected devices
const TB_SWITCH_CLASS: &CStr = c"IOThunderboltSwitch";
/// Thunderbolt host controller, one per Type-C port
const TB_CONTROLLER_CLASS: &CStr = c"IOThunderboltController";
/// USB host controllers
const USB_CONTROLLER_CLASS: &CStr = c"AppleUSBHostController";

/// Read a property of the entry itself; unlike [`super::get_property`] this does not search parents or children
fn entry_property(entry: u32, key: &'static str) -> Option<CFType> {
    let cf_key = CFString::from_static_string(key);
    unsafe {
        let raw = IORegistryEntryCreateCFProperty(
            entry,
            cf_key.as_concrete_TypeRef(),
            kCFAllocatorDefault,
            0,
        );
        if raw.is_null() {
            None
        } else {
            Some(CFType::wrap_under_create_rule(raw))
        }
    }
}

fn cf_bool(v: &CFType) -> Option<bool> {
    v.downcast::<CFBoolean>().map(bool::from)
}

fn cf_i64(v: &CFType) -> Option<i64> {
    v.downcast::<CFNumber>().and_then(|n| n.to_i64())
}

fn cf_string(v: &CFType) -> Option<String> {
    v.downcast::<CFString>().map(|s| s.to_string())
}

fn cf_array(v: &CFType) -> Vec<CFType> {
    v.downcast::<CFArray>()
        .map(|a| {
            a.iter()
                .map(|p| unsafe { CFType::wrap_under_get_rule(*p as CFTypeRef) })
                .collect()
        })
        .unwrap_or_default()
}

fn cf_dict_get(v: &CFType, key: &'static str) -> Option<CFType> {
    let dict = v.downcast::<CFDictionary>()?;
    let cf_key = CFString::from_static_string(key);
    dict.find(cf_key.as_CFTypeRef())
        .map(|p| unsafe { CFType::wrap_under_get_rule(*p as CFTypeRef) })
}

/// VDOs are CFData of 4 bytes in little endian
fn cf_vdo(v: &CFType) -> Option<u32> {
    let d = v.downcast::<CFData>()?;
    let b: [u8; 4] = d.bytes().try_into().ok()?;
    Some(u32::from_le_bytes(b))
}

fn bool_property(entry: u32, key: &'static str) -> Option<bool> {
    entry_property(entry, key).as_ref().and_then(cf_bool)
}

fn i64_property(entry: u32, key: &'static str) -> Option<i64> {
    entry_property(entry, key).as_ref().and_then(cf_i64)
}

fn string_property(entry: u32, key: &'static str) -> Option<String> {
    entry_property(entry, key).as_ref().and_then(cf_string)
}

fn string_array_property(entry: u32, key: &'static str) -> Vec<String> {
    entry_property(entry, key)
        .map(|v| cf_array(&v).iter().filter_map(cf_string).collect())
        .unwrap_or_default()
}

fn conforms_to(entry: u32, class: &CStr) -> bool {
    unsafe { IOObjectConformsTo(entry, class.as_ptr()) != 0 }
}

fn registry_path(entry: u32) -> Option<String> {
    // io_string_t
    let mut buf = [0 as c_char; 512];
    unsafe {
        if IORegistryEntryGetPath(entry, kIOServicePlane as *mut c_char, buf.as_mut_ptr())
            == kIOReturnSuccess
        {
            Some(CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned())
        } else {
            None
        }
    }
}

fn matching_services(class: &CStr) -> Result<IoServiceIterator> {
    unsafe {
        let dictionary = IOServiceMatching(class.as_ptr());
        if dictionary.is_null() {
            return Err(Error::new(ErrorKind::IoKit, "IOServiceMatching failed"));
        }
        let mut iterator = 0;
        let r = IOServiceGetMatchingServices(kIOMasterPortDefault, dictionary, &mut iterator);
        if r != kIOReturnSuccess {
            return Err(Error::new(ErrorKind::IoKit, &r.to_string()));
        }
        Ok(IoServiceIterator::new(iterator))
    }
}

fn parent(entry: u32) -> Option<IoService> {
    let mut parent = 0;
    let r = unsafe {
        IORegistryEntryGetParentEntry(entry, kIOServicePlane as *mut c_char, &mut parent)
    };
    (r == kIOReturnSuccess).then(|| unsafe { IoService::new(parent) })
}

/// Ancestors in the service plane, nearest first
fn ancestors(entry: u32) -> impl Iterator<Item = IoService> {
    std::iter::successors(parent(entry), |p| parent(p.get()))
}

fn children(entry: u32) -> impl Iterator<Item = IoService> {
    let mut iterator = 0;
    let r = unsafe {
        IORegistryEntryGetChildIterator(entry, kIOServicePlane as *mut c_char, &mut iterator)
    };
    (r == kIOReturnSuccess)
        .then(|| unsafe { IoServiceIterator::new(iterator) })
        .into_iter()
        .flatten()
}

/// Map a macOS `Transports*` name to [`TypecMode`]; 'CC' (configuration channel) is always present so is not a mode
pub(crate) fn mode_from_transport(s: &str) -> Option<TypecMode> {
    match s {
        "CC" => None,
        "USB2" => Some(TypecMode::Usb2),
        "USB3" => Some(TypecMode::Usb3),
        "CIO" => Some(TypecMode::Thunderbolt),
        "DisplayPort" => Some(TypecMode::DisplayPort),
        s => Some(TypecMode::Other(s.to_string())),
    }
}

fn modes(entry: u32, key: &'static str) -> Vec<TypecMode> {
    string_array_property(entry, key)
        .iter()
        .filter_map(|s| mode_from_transport(s))
        .collect()
}

/// `IOAccessoryUSBConnectString` describes what is connected: a 'Device' connected means this port is the host
pub(crate) fn data_role_from_connect_string(s: &str) -> Option<DataRole> {
    match s {
        "Device" => Some(DataRole::Host),
        "Host" => Some(DataRole::Device),
        _ => None,
    }
}

/// `PlugOrientation` is 0 when disconnected, 1 for CC1 and 2 for CC2
pub(crate) fn orientation_from_plug(v: i64) -> Option<Orientation> {
    match v {
        1 => Some(Orientation::Normal),
        2 => Some(Orientation::Reverse),
        _ => None,
    }
}

/// Root port `locationID` to [`PortPath`]: 0xBBP00000 where BB is bus and P root port. Returns `None` if not a root port
pub(crate) fn port_path_from_location_id(location_id: u32) -> Option<PortPath> {
    let bus = (location_id >> 24) as u8;
    let port = ((location_id >> 20) & 0xf) as u8;
    (port != 0 && location_id & 0x000f_ffff == 0).then(|| PortPath::new(bus, vec![port]))
}

/// Read a SOP/SOP' identity node; `None` if the metadata has no VDOs, which is the case before PD negotiation completes
fn read_identity(entry: u32) -> Option<PdIdentity> {
    let metadata = entry_property(entry, "Metadata")?;
    let vdos: Vec<u32> = cf_dict_get(&metadata, "VDOs")
        .map(|v| cf_array(&v).iter().filter_map(cf_vdo).collect())
        .unwrap_or_default();
    // 2 is PD 2.0, 3 is PD 3.x; other values are placeholders
    let pd_revision = i64_property(entry, "Specification Revision")
        .filter(|r| (2..=3).contains(r))
        .map(|r| r as u8);
    PdIdentity::from_vdos(&vdos, pd_revision)
}

/// Find partner (SOP) and cable (SOP') identity below the port's CC transport
fn read_identities(port: u32) -> (Option<PdIdentity>, Option<PdIdentity>) {
    let mut partner = None;
    let mut cable = None;
    for cc in children(port).filter(|c| conforms_to(c.get(), CC_CLASS)) {
        for component in children(cc.get()) {
            // check SOP' first in case a future SOP' class derives from SOP
            if conforms_to(component.get(), SOP_PRIME_CLASS) {
                cable = cable.or_else(|| read_identity(component.get()));
            } else if conforms_to(component.get(), SOP_CLASS) {
                partner = partner.or_else(|| read_identity(component.get()));
            }
        }
    }
    (partner, cable)
}

/// UID of the Thunderbolt/USB4 device switch connected to the port, if any
fn cio_uid(port: u32) -> Option<i64> {
    children(port)
        .find(|c| conforms_to(c.get(), CIO_CLASS))
        .and_then(|c| i64_property(c.get(), "UID"))
}

/// Thunderbolt switch UID to the registry path of the Thunderbolt controller it is under
fn tb_switch_controllers() -> Result<Vec<(i64, String)>> {
    Ok(matching_services(TB_SWITCH_CLASS)?
        .filter_map(|s| {
            let uid = i64_property(s.get(), "UID")?;
            let controller =
                ancestors(s.get()).find(|a| conforms_to(a.get(), TB_CONTROLLER_CLASS))?;
            Some((uid, registry_path(controller.get())?))
        })
        .collect())
}

/// USB host controllers tunnelled over PCIe: the PCI bridge `Thunderbolt Path` and the bus number
fn tunnelled_buses() -> Result<Vec<(String, u8)>> {
    Ok(matching_services(USB_CONTROLLER_CLASS)?
        .filter_map(|s| {
            let bus = (i64_property(s.get(), "locationID")? >> 24) as u8;
            let tb_path =
                ancestors(s.get()).find_map(|a| string_property(a.get(), "Thunderbolt Path"))?;
            Some((tb_path, bus))
        })
        .collect())
}

fn read_port(service: &IoService) -> Option<TypecPort> {
    let entry = service.get();
    if string_property(entry, "PortTypeDescription").as_deref() != Some("USB-C") {
        return None;
    }

    let name = string_property(entry, "PortDescription")?;
    let connected = bool_property(entry, "ConnectionActive").unwrap_or(false);

    let (partner, cable) = if connected {
        let (partner_id, cable_id) = read_identities(entry);
        let cable_type = match (
            bool_property(entry, "OpticalCable"),
            bool_property(entry, "ActiveCable"),
        ) {
            (Some(true), _) => Some(CableType::Optical),
            (_, Some(true)) => Some(CableType::Active),
            (_, Some(false)) => Some(CableType::Passive),
            _ => None,
        };
        // only claim a cable when the controller reported something about it
        let cable = (cable_type.is_some() || cable_id.is_some()).then_some(TypecCable {
            cable_type,
            identity: cable_id,
        });
        (
            Some(TypecPartner {
                identity: partner_id,
            }),
            cable,
        )
    } else {
        (None, None)
    };

    Some(TypecPort {
        name,
        number: i64_property(entry, "PortNumber").and_then(|n| u8::try_from(n).ok()),
        connected,
        data_role: string_property(entry, "IOAccessoryUSBConnectString")
            .as_deref()
            .and_then(data_role_from_connect_string),
        // not exposed in an obvious property
        power_role: None,
        orientation: i64_property(entry, "PlugOrientation").and_then(orientation_from_plug),
        supported_modes: modes(entry, "TransportsSupported"),
        active_modes: modes(entry, "TransportsActive"),
        partner,
        cable,
        usb_ports: Vec::new(),
        tunnelled_buses: Vec::new(),
        path: registry_path(entry),
    })
}

/// Map of connector registry path to root hub ports wired to it
fn root_port_links() -> Result<Vec<(String, PortPath)>> {
    Ok(matching_services(HOST_PORT_CLASS)?
        .filter_map(|s| {
            let io_port = string_property(s.get(), "UsbIOPort")?;
            let location_id = i64_property(s.get(), "locationID")?;
            let pp = port_path_from_location_id(location_id as u32)?;
            Some((io_port, pp))
        })
        .collect())
}

/// Profile the USB Type-C connectors on the system with partner and cable identity, linked to root hub ports
pub fn get_typec_ports() -> Result<Vec<TypecPort>> {
    let links = root_port_links()?;
    log::trace!("Type-C root port links: {links:?}");

    let tb_controllers = tb_switch_controllers()?;
    let tunnels = tunnelled_buses()?;
    log::trace!(
        "Thunderbolt switch controllers: {tb_controllers:?}, tunnelled USB buses: {tunnels:?}"
    );

    let mut ports: Vec<TypecPort> = Vec::new();
    for service in matching_services(PORT_CLASS)? {
        let Some(mut port) = read_port(&service) else {
            continue;
        };

        // controller of the switch connected to the port then buses tunnelled from that controller
        let controller = cio_uid(service.get())
            .and_then(|uid| tb_controllers.iter().find(|(u, _)| *u == uid))
            .map(|(_, path)| format!("{path}/"));
        if let Some(controller) = controller {
            port.tunnelled_buses = tunnels
                .iter()
                .filter(|(tb_path, _)| tb_path.starts_with(&controller))
                .map(|(_, bus)| *bus)
                .sorted()
                .dedup()
                .collect();
        }

        ports.push(port);
    }

    for port in ports.iter_mut() {
        if let Some(path) = port.path.as_ref() {
            port.usb_ports = links
                .iter()
                .filter(|(p, _)| p == path)
                .map(|(_, pp)| pp.clone())
                .sorted()
                .dedup()
                .collect();
        }
    }

    ports.sort_by_key(|p| p.number);
    log::debug!("Type-C ports: {ports:#?}");
    Ok(ports)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_port_path_from_location_id() {
        assert_eq!(
            port_path_from_location_id(0x0010_0000),
            Some(PortPath::new(0, vec![1]))
        );
        assert_eq!(
            port_path_from_location_id(0x0220_0000),
            Some(PortPath::new(2, vec![2]))
        );
        // controller itself
        assert_eq!(port_path_from_location_id(0x0100_0000), None);
        // device behind a hub
        assert_eq!(port_path_from_location_id(0x0012_0000), None);
    }

    #[test]
    fn test_mode_from_transport() {
        assert_eq!(mode_from_transport("CC"), None);
        assert_eq!(mode_from_transport("CIO"), Some(TypecMode::Thunderbolt));
        assert_eq!(
            mode_from_transport("PCIe"),
            Some(TypecMode::Other(String::from("PCIe")))
        );
    }

    #[test]
    fn test_roles() {
        assert_eq!(
            data_role_from_connect_string("Device"),
            Some(DataRole::Host)
        );
        assert_eq!(data_role_from_connect_string("None"), None);
        assert_eq!(orientation_from_plug(0), None);
        assert_eq!(orientation_from_plug(2), Some(Orientation::Reverse));
    }
}
