//! USB Power Delivery (PD) Discover Identity decoding
//!
//! A Type-C port partner (SOP) and an electronically marked cable (SOP') answer the PD 'Discover Identity' command with a list of Vendor Defined Objects (VDOs). Both macOS (IOKit `IOPortTransportComponentCCUSBPDSOP*` `Metadata.VDOs`) and Linux (`/sys/class/typec/*/identity/`) expose these raw VDOs so they are stored as-is in [`PdIdentity`] and decoded on demand.
//!
//! Bit layouts are from the USB Power Delivery Specification Revision 3.2 §6.4.4.3.1. Where a PD 2.0 field differs in meaning it is noted; the fields decoded here (speed, current, voltage, latency, plug) share positions across revisions.
use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;
use std::fmt;

/// Extract `width` bits starting at bit `lsb`
const fn bits(vdo: u32, lsb: u32, width: u32) -> u32 {
    (vdo >> lsb) & ((1 << width) - 1)
}

/// Raw Discover Identity response from a port partner (SOP) or cable plug (SOP')
#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PdIdentity {
    /// ID Header VDO
    pub id_header: u32,
    /// Cert Stat VDO; USB-IF assigned XID, 0 if none
    pub cert_stat: u32,
    /// Product VDO
    pub product: u32,
    /// Product type specific VDOs (UFP/DFP VDO for partners, cable VDOs for cables)
    #[serde(default)]
    pub product_type_vdos: Vec<u32>,
    /// Major USB PD revision the identity was reported with, if known
    pub pd_revision: Option<u8>,
}

impl PdIdentity {
    /// Create from the VDO list in Discover Identity response order: ID Header, Cert Stat, Product then product type VDOs. Returns `None` if fewer than 3 VDOs
    ///
    /// ```
    /// use cyme::usb::pd::PdIdentity;
    /// let id = PdIdentity::from_vdos(&[0x240020c2, 0, 0x00040010, 0x21085858], Some(2)).unwrap();
    /// assert_eq!(id.vendor_id(), 0x20c2);
    /// assert_eq!(id.product_id(), 0x0004);
    /// assert_eq!(id.product_type_vdos, vec![0x21085858]);
    /// ```
    pub fn from_vdos(vdos: &[u32], pd_revision: Option<u8>) -> Option<Self> {
        match vdos {
            [id_header, cert_stat, product, rest @ ..] => Some(PdIdentity {
                id_header: *id_header,
                cert_stat: *cert_stat,
                product: *product,
                product_type_vdos: rest.to_vec(),
                pd_revision,
            }),
            _ => None,
        }
    }

    /// USB-IF Vendor ID from ID Header
    pub fn vendor_id(&self) -> u16 {
        bits(self.id_header, 0, 16) as u16
    }

    /// Product ID from Product VDO
    pub fn product_id(&self) -> u16 {
        bits(self.product, 16, 16) as u16
    }

    /// bcdDevice from Product VDO
    pub fn bcd_device(&self) -> u16 {
        bits(self.product, 0, 16) as u16
    }

    /// USB-IF XID from Cert Stat, `None` if 0 (not certified)
    pub fn xid(&self) -> Option<u32> {
        (self.cert_stat != 0).then_some(self.cert_stat)
    }

    /// Capable of USB communication as a host
    pub fn usb_host_capable(&self) -> bool {
        bits(self.id_header, 31, 1) == 1
    }

    /// Capable of USB communication as a device
    pub fn usb_device_capable(&self) -> bool {
        bits(self.id_header, 30, 1) == 1
    }

    /// Supports alternate modes
    pub fn modal_operation(&self) -> bool {
        bits(self.id_header, 26, 1) == 1
    }

    /// Product type as UFP (partner) or cable plug (SOP'); the raw value is interpreted by the caller since SOP and SOP' share the field
    pub fn ufp_product_type_raw(&self) -> u8 {
        bits(self.id_header, 27, 3) as u8
    }

    /// Partner UFP product type
    pub fn ufp_product_type(&self) -> UfpProductType {
        UfpProductType::from(self.ufp_product_type_raw())
    }

    /// Partner DFP product type (PD 3.0+)
    pub fn dfp_product_type(&self) -> DfpProductType {
        DfpProductType::from(bits(self.id_header, 23, 3) as u8)
    }

    /// Cable plug product type when the identity is from SOP'
    pub fn cable_product_type(&self) -> CableProductType {
        CableProductType::from(self.ufp_product_type_raw())
    }

    /// Decode the cable VDO(s) when the identity is from a cable plug (SOP')
    pub fn cable(&self) -> Option<CableVdo> {
        let kind = self.cable_product_type();
        if !matches!(kind, CableProductType::Passive | CableProductType::Active) {
            return None;
        }
        let vdo1 = *self.product_type_vdos.first()?;
        let vdo2 = self.product_type_vdos.get(1).copied();
        Some(CableVdo::new(kind, vdo1, vdo2, self.pd_revision))
    }

    /// Decode the UFP VDO when the identity is from a PD 3.0+ partner that is a hub or peripheral
    pub fn ufp_vdo(&self) -> Option<UfpVdo> {
        if self.pd_revision.is_some_and(|r| r < 3) {
            return None;
        }
        match self.ufp_product_type() {
            UfpProductType::Hub | UfpProductType::Peripheral => {
                self.product_type_vdos.first().map(|v| UfpVdo(*v))
            }
            _ => None,
        }
    }

    /// Decode the DFP VDO when the identity is from a PD 3.0+ partner with a DFP product type
    ///
    /// When both UFP and DFP product types are present the DFP VDO follows the UFP VDO and a padding VDO
    pub fn dfp_vdo(&self) -> Option<DfpVdo> {
        if self.pd_revision.is_some_and(|r| r < 3) {
            return None;
        }
        match self.dfp_product_type() {
            DfpProductType::Hub | DfpProductType::Host | DfpProductType::PowerBrick => {
                let index = if self.ufp_vdo().is_some() { 2 } else { 0 };
                self.product_type_vdos.get(index).map(|v| DfpVdo(*v))
            }
            _ => None,
        }
    }
}

/// PD message address (Start Of Packet) an identity was received from
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SopAddress {
    /// Port partner
    Sop,
    /// Cable plug nearest the host (e-marker)
    SopPrime,
    /// Cable plug at the far end (active cables)
    SopDoublePrime,
}

impl fmt::Display for SopAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sop => write!(f, "SOP"),
            Self::SopPrime => write!(f, "SOP'"),
            Self::SopDoublePrime => write!(f, "SOP''"),
        }
    }
}

/// A [`PdIdentity`] with the address it was received from, for display
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SopIdentity {
    /// Address the identity was received from
    pub address: SopAddress,
    /// The identity
    pub identity: PdIdentity,
}

/// ID Header SOP product type (UFP)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UfpProductType {
    /// Not a UFP
    Undefined,
    /// PDUSB Hub
    Hub,
    /// PDUSB Peripheral
    Peripheral,
    /// Power Sink Device (PD 3.0+)
    Psd,
    /// Alternate Mode Adapter (PD 2.0/3.0)
    Ama,
    /// Reserved value
    Reserved(u8),
}

impl From<u8> for UfpProductType {
    fn from(v: u8) -> Self {
        match v {
            0 => Self::Undefined,
            1 => Self::Hub,
            2 => Self::Peripheral,
            3 => Self::Psd,
            5 => Self::Ama,
            v => Self::Reserved(v),
        }
    }
}

impl fmt::Display for UfpProductType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Undefined => write!(f, "Not a UFP"),
            Self::Hub => write!(f, "PDUSB Hub"),
            Self::Peripheral => write!(f, "PDUSB Peripheral"),
            Self::Psd => write!(f, "Power Sink Device"),
            Self::Ama => write!(f, "Alternate Mode Adapter"),
            Self::Reserved(v) => write!(f, "Reserved ({v})"),
        }
    }
}

/// ID Header SOP product type (DFP), PD 3.0+
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DfpProductType {
    /// Not a DFP
    Undefined,
    /// PDUSB Hub
    Hub,
    /// PDUSB Host
    Host,
    /// Power Brick
    PowerBrick,
    /// Alternate Mode Controller (PD 3.0)
    Amc,
    /// Reserved value
    Reserved(u8),
}

impl From<u8> for DfpProductType {
    fn from(v: u8) -> Self {
        match v {
            0 => Self::Undefined,
            1 => Self::Hub,
            2 => Self::Host,
            3 => Self::PowerBrick,
            4 => Self::Amc,
            v => Self::Reserved(v),
        }
    }
}

impl fmt::Display for DfpProductType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Undefined => write!(f, "Not a DFP"),
            Self::Hub => write!(f, "PDUSB Hub"),
            Self::Host => write!(f, "PDUSB Host"),
            Self::PowerBrick => write!(f, "Power Brick"),
            Self::Amc => write!(f, "Alternate Mode Controller"),
            Self::Reserved(v) => write!(f, "Reserved ({v})"),
        }
    }
}

/// ID Header SOP' product type (cable plug)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CableProductType {
    /// Not a cable plug
    Undefined,
    /// Passive cable
    Passive,
    /// Active cable
    Active,
    /// VCONN powered USB device (PD 3.0)
    Vpd,
    /// Reserved value
    Reserved(u8),
}

impl From<u8> for CableProductType {
    fn from(v: u8) -> Self {
        match v {
            0 => Self::Undefined,
            3 => Self::Passive,
            4 => Self::Active,
            6 => Self::Vpd,
            v => Self::Reserved(v),
        }
    }
}

impl fmt::Display for CableProductType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Undefined => write!(f, "Not a cable plug"),
            Self::Passive => write!(f, "Passive"),
            Self::Active => write!(f, "Active"),
            Self::Vpd => write!(f, "VCONN Powered Device"),
            Self::Reserved(v) => write!(f, "Reserved ({v})"),
        }
    }
}

/// Highest USB data signalling supported by a cable or partner
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum UsbSignalling {
    /// USB 2.0 only
    Usb2,
    /// USB 3.2 Gen1 (5 Gbps)
    Gen1,
    /// USB 3.2 / USB4 Gen2 (10 Gbps per lane)
    Gen2,
    /// USB4 Gen3 (20 Gbps per lane)
    Gen3,
    /// USB4 Gen4 (40 Gbps per lane)
    Gen4,
    /// Reserved value
    Reserved(u8),
}

impl From<u8> for UsbSignalling {
    fn from(v: u8) -> Self {
        match v {
            0 => Self::Usb2,
            1 => Self::Gen1,
            2 => Self::Gen2,
            3 => Self::Gen3,
            4 => Self::Gen4,
            v => Self::Reserved(v),
        }
    }
}

impl fmt::Display for UsbSignalling {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usb2 => write!(f, "USB 2.0"),
            Self::Gen1 => write!(f, "USB 3.2 Gen1"),
            Self::Gen2 => write!(f, "USB 3.2/USB4 Gen2"),
            Self::Gen3 => write!(f, "USB4 Gen3"),
            Self::Gen4 => write!(f, "USB4 Gen4"),
            Self::Reserved(v) => write!(f, "Reserved ({v})"),
        }
    }
}

/// Plug at the far end of a cable
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CablePlug {
    /// USB Type-A (PD 2.0 only)
    TypeA,
    /// USB Type-B (PD 2.0 only)
    TypeB,
    /// USB Type-C
    TypeC,
    /// Captive cable
    Captive,
}

impl fmt::Display for CablePlug {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TypeA => write!(f, "Type-A"),
            Self::TypeB => write!(f, "Type-B"),
            Self::TypeC => write!(f, "Type-C"),
            Self::Captive => write!(f, "Captive"),
        }
    }
}

/// Decoded Passive Cable VDO or Active Cable VDO1 (+ optional VDO2)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CableVdo {
    /// Passive or active
    pub kind: CableProductType,
    /// Passive Cable VDO or Active Cable VDO1
    pub vdo1: u32,
    /// Active Cable VDO2 (PD 3.0+ active cables)
    pub vdo2: Option<u32>,
    /// PD revision the VDO was reported with
    pub pd_revision: Option<u8>,
}

impl CableVdo {
    /// Create from raw VDOs
    pub fn new(
        kind: CableProductType,
        vdo1: u32,
        vdo2: Option<u32>,
        pd_revision: Option<u8>,
    ) -> Self {
        CableVdo {
            kind,
            vdo1,
            vdo2,
            pd_revision,
        }
    }

    /// Highest USB data signalling supported through the cable
    pub fn usb_signalling(&self) -> UsbSignalling {
        UsbSignalling::from(bits(self.vdo1, 0, 3) as u8)
    }

    /// Maximum VBUS current in mA
    ///
    /// Passive cables encode 0 as 'USB Type-C default' (PD 2.0) or reserved; 3 A is used as that is the Type-C cable minimum
    pub fn max_current_ma(&self) -> Option<u16> {
        match bits(self.vdo1, 5, 2) {
            0 | 1 => Some(3000),
            2 => Some(5000),
            _ => None,
        }
    }

    /// Maximum VBUS voltage in V
    pub fn max_voltage_v(&self) -> u8 {
        match bits(self.vdo1, 9, 2) {
            0 => 20,
            1 => 30,
            2 => 40,
            _ => 50,
        }
    }

    /// Supports Extended Power Range (PD 3.1+)
    pub fn epr_capable(&self) -> bool {
        self.pd_revision.is_none_or(|r| r >= 3) && bits(self.vdo1, 17, 1) == 1
    }

    /// Plug type at the far end of the cable
    pub fn plug(&self) -> CablePlug {
        match bits(self.vdo1, 18, 2) {
            0 => CablePlug::TypeA,
            1 => CablePlug::TypeB,
            2 => CablePlug::TypeC,
            _ => CablePlug::Captive,
        }
    }

    /// Cable latency encoding: roughly the cable length, 1 is <10 ns (~1 m) and each step adds 10 ns; 8 is optical (active cables)
    pub fn latency(&self) -> u8 {
        bits(self.vdo1, 13, 4) as u8
    }

    /// Hardware version
    pub fn hw_version(&self) -> u8 {
        bits(self.vdo1, 28, 4) as u8
    }

    /// Firmware version
    pub fn fw_version(&self) -> u8 {
        bits(self.vdo1, 24, 4) as u8
    }

    /// Active cable: optical physical connection (VDO2)
    pub fn optical(&self) -> Option<bool> {
        self.vdo2.map(|v| bits(v, 10, 1) == 1)
    }

    /// Active cable: active element is a re-timer rather than re-driver (VDO2)
    pub fn retimer(&self) -> Option<bool> {
        self.vdo2.map(|v| bits(v, 9, 1) == 1)
    }

    /// Active cable: supports USB4 (VDO2); note the bit is active low
    pub fn usb4(&self) -> Option<bool> {
        self.vdo2.map(|v| bits(v, 8, 1) == 0)
    }

    /// Active cable: supports USB 3.2 (VDO2); active low
    pub fn usb3(&self) -> Option<bool> {
        self.vdo2.map(|v| bits(v, 4, 1) == 0)
    }

    /// Active cable: number of USB lanes (VDO2)
    pub fn lanes(&self) -> Option<u8> {
        self.vdo2.map(|v| bits(v, 3, 1) as u8 + 1)
    }
}

/// UFP VDO (PD 3.0+) describing the capabilities of a hub or peripheral partner
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UfpVdo(pub u32);

impl UfpVdo {
    /// Supports USB 2.0
    pub fn usb2(&self) -> bool {
        bits(self.0, 24, 1) == 1
    }

    /// USB 2.0 billboard only
    pub fn billboard(&self) -> bool {
        bits(self.0, 25, 1) == 1
    }

    /// Supports USB 3.2
    pub fn usb3(&self) -> bool {
        bits(self.0, 26, 1) == 1
    }

    /// Supports USB4
    pub fn usb4(&self) -> bool {
        bits(self.0, 27, 1) == 1
    }

    /// Supports Thunderbolt 3 alternate mode
    pub fn tbt3(&self) -> bool {
        bits(self.0, 3, 1) == 1
    }

    /// Supports a reconfigurable alternate mode (eg. DisplayPort)
    pub fn reconfigurable_alt_mode(&self) -> bool {
        bits(self.0, 4, 1) == 1
    }

    /// Highest USB signalling supported
    pub fn usb_signalling(&self) -> UsbSignalling {
        UsbSignalling::from(bits(self.0, 0, 3) as u8)
    }
}

/// DFP VDO (PD 3.0+) describing a host or hub downstream facing port
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DfpVdo(pub u32);

impl DfpVdo {
    /// Host capable of USB 2.0
    pub fn usb2(&self) -> bool {
        bits(self.0, 24, 1) == 1
    }

    /// Host capable of USB 3.2
    pub fn usb3(&self) -> bool {
        bits(self.0, 25, 1) == 1
    }

    /// Host capable of USB4
    pub fn usb4(&self) -> bool {
        bits(self.0, 26, 1) == 1
    }

    /// Port number
    pub fn port_number(&self) -> u8 {
        bits(self.0, 0, 5) as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Captured from Port-USB-C@3 on Mac14,5: Thunderbolt 5 dock partner
    fn tb5_dock() -> PdIdentity {
        PdIdentity::from_vdos(
            &[0x4cc005ac, 0, 0x79013106, 0x6d00007c, 0, 0x40000000],
            Some(3),
        )
        .unwrap()
    }

    /// Captured from Port-USB-C@3 on Mac14,5: active cable e-marker
    fn tb_active_cable() -> PdIdentity {
        PdIdentity::from_vdos(&[0x240020c2, 0, 0x00040010, 0x21085858], Some(2)).unwrap()
    }

    #[test]
    fn test_from_vdos_too_short() {
        assert!(PdIdentity::from_vdos(&[1, 2], None).is_none());
    }

    #[test]
    fn test_partner_identity() {
        let id = tb5_dock();
        assert_eq!(id.vendor_id(), 0x05ac);
        assert_eq!(id.product_id(), 0x7901);
        assert_eq!(id.bcd_device(), 0x3106);
        assert_eq!(id.xid(), None);
        assert!(!id.usb_host_capable());
        assert!(id.usb_device_capable());
        assert!(id.modal_operation());
        assert_eq!(id.ufp_product_type(), UfpProductType::Hub);
        assert_eq!(id.dfp_product_type(), DfpProductType::Hub);
        assert!(id.cable().is_none());

        let ufp = id.ufp_vdo().unwrap();
        assert!(ufp.usb2());
        assert!(!ufp.billboard());
        assert!(ufp.usb3());
        assert!(ufp.usb4());
        assert!(ufp.tbt3());
        assert_eq!(ufp.usb_signalling(), UsbSignalling::Gen4);

        // DFP VDO comes after UFP VDO and pad
        let dfp = id.dfp_vdo().unwrap();
        assert_eq!(dfp.0, 0x40000000);
        assert!(!dfp.usb4());
    }

    #[test]
    fn test_active_cable() {
        let id = tb_active_cable();
        assert_eq!(id.vendor_id(), 0x20c2);
        assert_eq!(id.cable_product_type(), CableProductType::Active);
        // PD 2.0 identity so no UFP/DFP VDO decoding
        assert!(id.ufp_vdo().is_none());

        let cable = id.cable().unwrap();
        assert_eq!(cable.kind, CableProductType::Active);
        // Thunderbolt 3 active cables only carry USB 2.0 data
        assert_eq!(cable.usb_signalling(), UsbSignalling::Usb2);
        assert_eq!(cable.max_current_ma(), Some(5000));
        assert_eq!(cable.max_voltage_v(), 20);
        assert_eq!(cable.plug(), CablePlug::TypeC);
        assert_eq!(cable.latency(), 2);
        assert!(!cable.epr_capable());
        assert_eq!(cable.optical(), None);
    }

    #[test]
    fn test_passive_cable_pd3() {
        // passive, VID 0x1234, 240 W EPR USB4 Gen3 cable: Gen3, 5A, 50V, EPR, Type-C, latency 1
        let vdo1 = (2 << 18) | (1 << 17) | (1 << 13) | (3 << 9) | (2 << 5) | 3;
        let id =
            PdIdentity::from_vdos(&[(3 << 27) | 0x1234, 0, 0x56780100, vdo1], Some(3)).unwrap();
        let cable = id.cable().unwrap();
        assert_eq!(cable.kind, CableProductType::Passive);
        assert_eq!(cable.usb_signalling(), UsbSignalling::Gen3);
        assert_eq!(cable.max_current_ma(), Some(5000));
        assert_eq!(cable.max_voltage_v(), 50);
        assert!(cable.epr_capable());
        assert_eq!(cable.latency(), 1);
    }
}
