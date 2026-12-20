//! USB Type-C connector, port partner and cable data
//!
//! A [`TypecPort`] is a physical connector on the host. It is not a USB device so sits alongside the USB device tree in [`crate::profiler::SystemProfile::typec_ports`] rather than within it. The link back to USB [`crate::profiler::Device`]s is [`TypecPort::usb_ports`]: the root hub ports wired to the connector. Any device whose [`PortPath`] starts with one of these is downstream of the connector and therefore limited by its cable.
//!
//! The model is platform neutral and based on USB Type-C/PD concepts. Platform backends fill what they can so all fields are optional:
//!
//! * macOS: IOKit `AppleHPMInterfaceType*`/`AppleTCControllerType*` port services, `IOPortTransportComponentCCUSBPDSOP*` identity services and `UsbIOPort` on XHCI root ports for the link.
//! * Linux: `/sys/class/typec` identity and alt mode attributes with `usbN-portM` port-mapper links.
use serde::{Deserialize, Serialize};
use serde_with::{serde_as, skip_serializing_none, DisplayFromStr};
use std::fmt;

use super::pd::{CableProductType, PdIdentity, SopAddress, SopIdentity};
use super::PortPath;

/// USB data role of a Type-C port
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataRole {
    /// Port is acting as USB host (DFP)
    Host,
    /// Port is acting as USB device (UFP)
    Device,
}

impl fmt::Display for DataRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Host => write!(f, "host"),
            Self::Device => write!(f, "device"),
        }
    }
}

/// Power role of a Type-C port
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerRole {
    /// Port is supplying VBUS
    Source,
    /// Port is consuming VBUS
    Sink,
}

impl fmt::Display for PowerRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Source => write!(f, "source"),
            Self::Sink => write!(f, "sink"),
        }
    }
}

/// Plug orientation in the Type-C receptacle
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Orientation {
    /// CC1
    Normal,
    /// CC2 (flipped)
    Reverse,
}

impl fmt::Display for Orientation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Normal => write!(f, "normal"),
            Self::Reverse => write!(f, "reverse"),
        }
    }
}

/// Data transport or alternate mode a Type-C port can carry
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TypecMode {
    /// USB 2.0
    Usb2,
    /// USB 3.x SuperSpeed
    Usb3,
    /// USB4 and/or Thunderbolt (macOS 'CIO': Converged I/O)
    Thunderbolt,
    /// DisplayPort alternate mode
    DisplayPort,
    /// Anything else, with the platform name or SVID
    Other(String),
}

impl fmt::Display for TypecMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usb2 => write!(f, "USB2"),
            Self::Usb3 => write!(f, "USB3"),
            Self::Thunderbolt => write!(f, "TB/USB4"),
            Self::DisplayPort => write!(f, "DP"),
            Self::Other(s) => write!(f, "{s}"),
        }
    }
}

/// Cable type as reported by the port controller, available even when the cable identity is not
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CableType {
    /// Passive cable; may or may not be electronically marked
    Passive,
    /// Active (re-driven/re-timed) copper cable
    Active,
    /// Active optical cable
    Optical,
}

impl fmt::Display for CableType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Passive => write!(f, "passive"),
            Self::Active => write!(f, "active"),
            Self::Optical => write!(f, "optical"),
        }
    }
}

/// Device connected to the far end of a Type-C port
#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypecPartner {
    /// PD Discover Identity (SOP) response
    pub identity: Option<PdIdentity>,
}

/// Cable connected to a Type-C port
#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypecCable {
    /// Cable type as reported by the port controller
    #[serde(rename = "type")]
    pub cable_type: Option<CableType>,
    /// PD Discover Identity (SOP') response from the e-marker; `None` if not electronically marked or not read
    pub identity: Option<PdIdentity>,
}

impl TypecCable {
    /// Electronically marked: has responded to SOP' Discover Identity
    pub fn is_emarked(&self) -> bool {
        self.identity.is_some()
    }

    /// Cable type from the port controller else the e-marker identity
    pub fn cable_type(&self) -> Option<CableType> {
        if self.cable_type.is_some() {
            return self.cable_type;
        }
        let cable = self.identity.as_ref()?.cable()?;
        match (cable.kind, cable.optical()) {
            (CableProductType::Active, Some(true)) => Some(CableType::Optical),
            (CableProductType::Active, _) => Some(CableType::Active),
            (CableProductType::Passive, _) => Some(CableType::Passive),
            _ => None,
        }
    }

    /// Short one line summary: type, then e-marker capabilities if marked
    ///
    /// ```
    /// use cyme::usb::{pd::PdIdentity, typec::{TypecCable, CableType}};
    /// let cable = TypecCable {
    ///     cable_type: Some(CableType::Active),
    ///     identity: PdIdentity::from_vdos(&[0x240020c2, 0, 0x00040010, 0x21085858], Some(2)),
    /// };
    /// assert_eq!(cable.summary(), "active USB 2.0 5A 20V");
    /// ```
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if let Some(t) = self.cable_type() {
            parts.push(t.to_string());
        }
        match self.identity.as_ref().and_then(|i| i.cable()) {
            Some(c) => {
                parts.push(c.usb_signalling().to_string());
                if let Some(ma) = c.max_current_ma() {
                    parts.push(format!("{}A", ma / 1000));
                }
                parts.push(format!("{}V", c.max_voltage_v()));
            }
            None if self.identity.is_none() => parts.push(String::from("no e-marker")),
            None => {}
        }
        parts.join(" ")
    }
}

/// Physical USB Type-C connector on the host
#[serde_as]
#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypecPort {
    /// Connector name, eg. 'Port-USB-C@1' (macOS) or 'port0' (Linux)
    pub name: String,
    /// Connector number as numbered by the platform
    pub number: Option<u8>,
    /// Something is plugged in
    pub connected: bool,
    /// Current data role
    pub data_role: Option<DataRole>,
    /// Current power role
    pub power_role: Option<PowerRole>,
    /// Plug orientation
    pub orientation: Option<Orientation>,
    /// Modes the host side of the port supports
    #[serde(default)]
    pub supported_modes: Vec<TypecMode>,
    /// Modes currently active
    #[serde(default)]
    pub active_modes: Vec<TypecMode>,
    /// Port partner, if connected and detected
    pub partner: Option<TypecPartner>,
    /// Cable, if connected and detected
    pub cable: Option<TypecCable>,
    /// Root hub ports wired to this connector; the link to [`crate::profiler::Device`]s in the USB tree. Typically one USB 2.0 and one USB 3.x port, which may be on different buses
    #[serde(default)]
    #[serde_as(as = "Vec<DisplayFromStr>")]
    pub usb_ports: Vec<PortPath>,
    /// USB buses tunnelled through this connector: the host controller is in the connected device (dock, display) and reached over a PCIe tunnel via Thunderbolt/USB4. Every device on these buses is downstream of the connector
    #[serde(default)]
    pub tunnelled_buses: Vec<u8>,
    /// Platform path to the port: IOKit registry path on macOS, sysfs path on Linux
    pub path: Option<String>,
}

impl TypecPort {
    /// Whether a device at `port_path` is connected via this port: its path starts at one of [`Self::usb_ports`] or it is on one of [`Self::tunnelled_buses`]
    ///
    /// ```
    /// use cyme::usb::{PortPath, typec::TypecPort};
    /// let port = TypecPort {
    ///     usb_ports: vec![PortPath::new(0, vec![1]), PortPath::new(0, vec![2])],
    ///     ..Default::default()
    /// };
    /// assert!(port.is_upstream_of(&PortPath::new(0, vec![2, 4, 1])));
    /// assert!(port.is_upstream_of(&PortPath::new(0, vec![1])));
    /// assert!(!port.is_upstream_of(&PortPath::new(0, vec![3])));
    /// assert!(!port.is_upstream_of(&PortPath::new(1, vec![1])));
    /// // root hub is not downstream
    /// assert!(!port.is_upstream_of(&PortPath::new(0, vec![])));
    ///
    /// let tunnel = TypecPort {
    ///     tunnelled_buses: vec![32],
    ///     ..Default::default()
    /// };
    /// assert!(tunnel.is_upstream_of(&PortPath::new(32, vec![3, 1])));
    /// assert!(!tunnel.is_upstream_of(&PortPath::new(32, vec![])));
    /// ```
    pub fn is_upstream_of(&self, port_path: &PortPath) -> bool {
        if !port_path.ports().is_empty() && self.tunnelled_buses.contains(&port_path.bus()) {
            return true;
        }
        self.usb_ports.iter().any(|p| {
            p.bus() == port_path.bus()
                && !p.ports().is_empty()
                && port_path.ports().starts_with(p.ports())
        })
    }

    /// PD identities received on the port: partner (SOP) then cable (SOP')
    pub fn pd_identities(&self) -> Vec<SopIdentity> {
        let partner = self
            .partner
            .as_ref()
            .and_then(|p| p.identity.as_ref())
            .map(|i| (SopAddress::Sop, i));
        let cable = self
            .cable
            .as_ref()
            .and_then(|c| c.identity.as_ref())
            .map(|i| (SopAddress::SopPrime, i));
        partner
            .into_iter()
            .chain(cable)
            .map(|(address, identity)| SopIdentity {
                address,
                identity: identity.to_owned(),
            })
            .collect()
    }

    /// Whether a device at `port_path` is directly at the other end of this port's cable: on one of [`Self::usb_ports`] rather than behind a hub or tunnelled. Only then does [`Self::cable`] describe the device's own connection
    ///
    /// ```
    /// use cyme::usb::{PortPath, typec::TypecPort};
    /// let port = TypecPort {
    ///     usb_ports: vec![PortPath::new(0, vec![1])],
    ///     tunnelled_buses: vec![32],
    ///     ..Default::default()
    /// };
    /// assert!(port.is_direct(&PortPath::new(0, vec![1])));
    /// // behind a hub
    /// assert!(!port.is_direct(&PortPath::new(0, vec![1, 2])));
    /// // tunnelled: the partner is a USB4 router, not a USB device
    /// assert!(!port.is_direct(&PortPath::new(32, vec![1])));
    /// ```
    pub fn is_direct(&self, port_path: &PortPath) -> bool {
        self.usb_ports.contains(port_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_usb_ports_serialize_as_strings() {
        let port = TypecPort {
            name: String::from("Port-USB-C@1"),
            usb_ports: vec![PortPath::new(0, vec![1]), PortPath::new(0, vec![2])],
            ..Default::default()
        };
        let json = serde_json::to_value(&port).unwrap();
        assert_eq!(json["usb_ports"], serde_json::json!(["0-1", "0-2"]));
        let back: TypecPort = serde_json::from_value(json).unwrap();
        assert_eq!(back, port);
    }

    #[test]
    fn test_cable_summary_without_emarker() {
        let cable = TypecCable {
            cable_type: Some(CableType::Passive),
            identity: None,
        };
        assert!(!cable.is_emarked());
        assert_eq!(cable.summary(), "passive no e-marker");
    }

    #[test]
    fn test_mode_serialize() {
        let modes = vec![TypecMode::Usb3, TypecMode::Other(String::from("PCIe"))];
        assert_eq!(
            serde_json::to_string(&modes).unwrap(),
            r#"["usb3",{"other":"PCIe"}]"#
        );
    }
}
