//! USB Type-C port profiling using the Linux typec class
//!
//! Layout of `/sys/class/typec` (see kernel `Documentation/ABI/testing/sysfs-class-typec`):
//!
//! ```text
//! port0/
//!   data_role                  "[host] device"
//!   power_role                 "[source] sink"
//!   orientation                "normal" | "reverse" | "unknown"
//!   usb_capability             "usb2 usb3 usb4" (6.13+)
//!   usb1-port1 -> ...          port-mapper links to root hub ports
//!   port0.0/svid               alt modes the port supports
//!   port0-partner/
//!     identity/{id_header,cert_stat,product,product_type_vdo1..3}
//!     usb_power_delivery_revision
//!     usb_mode                 "usb2 [usb3]" (6.13+)
//!     port0-partner.0/{svid,active}
//!   port0-cable/
//!     type                     "active" | "passive"
//!     identity/...
//! ```
//!
//! UCSI (most x86 laptops) often leaves identity unpopulated, reading 0x0, so all-zero identities are treated as not read.
use crate::error::Result;
use crate::usb::pd::PdIdentity;
use crate::usb::typec::*;
use crate::usb::PortPath;
use itertools::Itertools;
use std::fs;
use std::path::Path;

/// Default sysfs root of the typec class
pub const SYSFS_TYPEC: &str = "/sys/class/typec";

/// DisplayPort alternate mode SVID
const SVID_DISPLAYPORT: u16 = 0xff01;
/// Intel Thunderbolt 3 alternate mode SVID
const SVID_THUNDERBOLT: u16 = 0x8087;

fn read_attr(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn read_hex(path: &Path) -> Option<u32> {
    let s = read_attr(path)?;
    u32::from_str_radix(s.trim_start_matches("0x"), 16).ok()
}

/// Selected value of a choice attribute like "[host] device", or the only value if not a choice
pub(crate) fn selected(s: &str) -> Option<&str> {
    let mut words = s.split_whitespace();
    let first = words.clone().next()?;
    words
        .find_map(|w| w.strip_prefix('[').and_then(|w| w.strip_suffix(']')))
        .or_else(|| (!s.contains(' ')).then_some(first))
}

pub(crate) fn data_role(s: &str) -> Option<DataRole> {
    match selected(s)? {
        "host" => Some(DataRole::Host),
        "device" => Some(DataRole::Device),
        _ => None,
    }
}

pub(crate) fn power_role(s: &str) -> Option<PowerRole> {
    match selected(s)? {
        "source" => Some(PowerRole::Source),
        "sink" => Some(PowerRole::Sink),
        _ => None,
    }
}

pub(crate) fn orientation(s: &str) -> Option<Orientation> {
    match s {
        "normal" => Some(Orientation::Normal),
        "reverse" => Some(Orientation::Reverse),
        _ => None,
    }
}

pub(crate) fn mode_from_svid(svid: u16) -> TypecMode {
    match svid {
        SVID_DISPLAYPORT => TypecMode::DisplayPort,
        SVID_THUNDERBOLT => TypecMode::Thunderbolt,
        s => TypecMode::Other(format!("svid:{s:04x}")),
    }
}

fn mode_from_usb(s: &str) -> Option<TypecMode> {
    match s {
        "usb2" => Some(TypecMode::Usb2),
        "usb3" => Some(TypecMode::Usb3),
        "usb4" => Some(TypecMode::Thunderbolt),
        _ => None,
    }
}

/// USB modes of a `usb_capability`/`usb_mode` attribute: all listed and the bracketed active one
pub(crate) fn usb_modes(s: &str) -> (Vec<TypecMode>, Option<TypecMode>) {
    let mut all = Vec::new();
    let mut active = None;
    for w in s.split_whitespace() {
        let bracketed = w.strip_prefix('[').and_then(|w| w.strip_suffix(']'));
        if let Some(m) = mode_from_usb(bracketed.unwrap_or(w)) {
            if bracketed.is_some() {
                active = Some(m.clone());
            }
            all.push(m);
        }
    }
    (all, active)
}

/// Root hub port from a port-mapper link name: 'usb1-port2' is bus 1 port 2, '1-1-port2' a hub port
pub(crate) fn port_path_from_link(name: &str) -> Option<PortPath> {
    let (parent, port) = name.rsplit_once("-port")?;
    let port: u8 = port.parse().ok()?;
    let parent: PortPath = parent.parse().ok()?;
    let mut ports = parent.ports().to_vec();
    ports.push(port);
    Some(PortPath::new(parent.bus(), ports))
}

/// Major PD revision from 'usb_power_delivery_revision' like "3.0"; 0.0 is unknown
fn pd_revision(dir: &Path) -> Option<u8> {
    read_attr(&dir.join("usb_power_delivery_revision"))?
        .split('.')
        .next()?
        .parse()
        .ok()
        .filter(|r| (2..=3).contains(r))
}

/// Discover Identity from `identity/`; `None` if absent or all zero
fn read_identity(dir: &Path) -> Option<PdIdentity> {
    let id = dir.join("identity");
    let mut vdos: Vec<u32> = ["id_header", "cert_stat", "product"]
        .iter()
        .map(|f| read_hex(&id.join(f)))
        .collect::<Option<_>>()?;
    vdos.extend((1..=3).map_while(|n| read_hex(&id.join(format!("product_type_vdo{n}")))));
    if vdos[0] == 0 && vdos[2] == 0 {
        return None;
    }
    while vdos.len() > 3 && vdos.last() == Some(&0) {
        vdos.pop();
    }
    PdIdentity::from_vdos(&vdos, pd_revision(dir))
}

/// Alt mode child directories of `dir` named '<name>.N': SVID and whether active
fn altmodes(dir: &Path, name: &str) -> Vec<(u16, bool)> {
    let prefix = format!("{name}.");
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .and_then(|n| n.strip_prefix(&prefix))
                .is_some_and(|n| n.parse::<u32>().is_ok())
        })
        .sorted_by_key(|e| e.file_name())
        .filter_map(|e| {
            let p = e.path();
            let svid = u16::from_str_radix(&read_attr(&p.join("svid"))?, 16).ok()?;
            let active = read_attr(&p.join("active")).as_deref() == Some("yes");
            Some((svid, active))
        })
        .collect()
}

fn read_port(root: &Path, name: &str) -> Option<TypecPort> {
    let dir = root.join(name);
    let number: Option<u8> = name.strip_prefix("port")?.parse().ok();
    number?;

    let partner_dir = dir.join(format!("{name}-partner"));
    let cable_dir = dir.join(format!("{name}-cable"));

    let partner = partner_dir.is_dir().then(|| TypecPartner {
        identity: read_identity(&partner_dir),
    });
    let cable = cable_dir.is_dir().then(|| {
        let identity = read_identity(&cable_dir);
        let optical = identity
            .as_ref()
            .and_then(|i| i.cable())
            .and_then(|c| c.optical())
            == Some(true);
        let cable_type = match read_attr(&cable_dir.join("type")).as_deref() {
            Some("active") if optical => Some(CableType::Optical),
            Some("active") => Some(CableType::Active),
            Some("passive") => Some(CableType::Passive),
            _ => None,
        };
        TypecCable {
            cable_type,
            identity,
        }
    });

    let mut supported_modes = Vec::new();
    let mut active_modes = Vec::new();
    if let Some(s) = read_attr(&dir.join("usb_capability")) {
        supported_modes = usb_modes(&s).0;
    }
    if let Some(s) = read_attr(&partner_dir.join("usb_mode")) {
        active_modes.extend(usb_modes(&s).1);
    }
    supported_modes.extend(
        altmodes(&dir, name)
            .into_iter()
            .map(|(s, _)| mode_from_svid(s)),
    );
    active_modes.extend(
        altmodes(&partner_dir, &format!("{name}-partner"))
            .into_iter()
            .filter(|(_, a)| *a)
            .map(|(s, _)| mode_from_svid(s)),
    );

    let usb_ports = fs::read_dir(&dir)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|e| port_path_from_link(e.file_name().to_str()?))
                .sorted()
                .dedup()
                .collect()
        })
        .unwrap_or_default();

    Some(TypecPort {
        name: name.to_string(),
        number,
        connected: partner.is_some() || cable.is_some(),
        data_role: read_attr(&dir.join("data_role")).and_then(|s| data_role(&s)),
        power_role: read_attr(&dir.join("power_role")).and_then(|s| power_role(&s)),
        orientation: read_attr(&dir.join("orientation")).and_then(|s| orientation(&s)),
        supported_modes: supported_modes.into_iter().dedup().collect(),
        active_modes: active_modes.into_iter().dedup().collect(),
        partner,
        cable,
        usb_ports,
        tunnelled_buses: Vec::new(),
        path: Some(
            fs::canonicalize(&dir)
                .unwrap_or(dir)
                .to_string_lossy()
                .into_owned(),
        ),
    })
}

/// Read Type-C ports from a typec class directory; empty if it does not exist
pub fn read_typec_ports(root: &Path) -> Result<Vec<TypecPort>> {
    let entries = match fs::read_dir(root) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let ports: Vec<TypecPort> = entries
        .flatten()
        .filter_map(|e| read_port(root, e.file_name().to_str()?))
        .sorted_by_key(|p| p.number)
        .collect();
    log::debug!("Type-C ports: {ports:#?}");
    Ok(ports)
}

/// Overrides [`SYSFS_TYPEC`], for profiling a copy of another system's typec class
pub const SYSFS_TYPEC_ENV: &str = "CYME_SYSFS_TYPEC";

/// Profile the USB Type-C connectors on the system with partner and cable identity, linked to root hub ports
pub fn get_typec_ports() -> Result<Vec<TypecPort>> {
    let root = std::env::var_os(SYSFS_TYPEC_ENV)
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| SYSFS_TYPEC.into());
    log::debug!("Reading Type-C ports from {}", root.display());
    read_typec_ports(&root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn fixture() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/sysfs_typec")
    }

    #[test]
    fn test_selected() {
        assert_eq!(selected("[host] device"), Some("host"));
        assert_eq!(selected("source [sink]"), Some("sink"));
        assert_eq!(selected("host"), Some("host"));
        assert_eq!(selected("host device"), None);
        assert_eq!(data_role("host [device]"), Some(DataRole::Device));
        assert_eq!(power_role("[source] sink"), Some(PowerRole::Source));
        assert_eq!(orientation("unknown"), None);
    }

    #[test]
    fn test_port_path_from_link() {
        assert_eq!(
            port_path_from_link("usb1-port2"),
            Some(PortPath::new(1, vec![2]))
        );
        assert_eq!(
            port_path_from_link("3-1.2-port4"),
            Some(PortPath::new(3, vec![1, 2, 4]))
        );
        assert_eq!(port_path_from_link("port0-partner"), None);
        assert_eq!(port_path_from_link("usb4_port1"), None);
    }

    #[test]
    fn test_modes() {
        assert_eq!(mode_from_svid(0xff01), TypecMode::DisplayPort);
        assert_eq!(
            mode_from_svid(0x1234),
            TypecMode::Other(String::from("svid:1234"))
        );
        assert_eq!(
            usb_modes("usb2 [usb3] usb4"),
            (
                vec![TypecMode::Usb2, TypecMode::Usb3, TypecMode::Thunderbolt],
                Some(TypecMode::Usb3)
            )
        );
    }

    #[test]
    fn test_read_fixture() {
        let ports = read_typec_ports(&fixture()).unwrap();
        assert_eq!(ports.len(), 2);

        let p0 = &ports[0];
        assert_eq!(p0.name, "port0");
        assert_eq!(p0.number, Some(0));
        assert!(p0.connected);
        assert_eq!(p0.data_role, Some(DataRole::Host));
        assert_eq!(p0.power_role, Some(PowerRole::Source));
        assert_eq!(p0.orientation, Some(Orientation::Reverse));
        assert_eq!(
            p0.usb_ports,
            vec![PortPath::new(1, vec![1]), PortPath::new(2, vec![1])]
        );
        assert_eq!(
            p0.supported_modes,
            vec![
                TypecMode::Usb2,
                TypecMode::Usb3,
                TypecMode::Thunderbolt,
                TypecMode::DisplayPort
            ]
        );
        assert_eq!(
            p0.active_modes,
            vec![TypecMode::Usb3, TypecMode::DisplayPort]
        );
        let partner = p0.partner.as_ref().unwrap().identity.as_ref().unwrap();
        assert_eq!(partner.vendor_id(), 0x17ef);
        assert_eq!(partner.pd_revision, Some(3));
        let cable = p0.cable.as_ref().unwrap();
        assert_eq!(cable.cable_type, Some(CableType::Passive));
        let vdo = cable.vdo().unwrap();
        assert_eq!(vdo.max_current_ma(), Some(5000));
        assert_eq!(vdo.max_voltage_v(), 20);

        // UCSI with zeroed identities and no orientation
        let p1 = &ports[1];
        assert_eq!(p1.name, "port1");
        assert!(p1.connected);
        assert_eq!(p1.power_role, Some(PowerRole::Sink));
        assert_eq!(p1.orientation, None);
        assert_eq!(p1.partner, Some(TypecPartner { identity: None }));
        assert_eq!(p1.cable, None);
        assert!(p1.active_modes.is_empty());
    }

    fn real(name: &str) -> Vec<TypecPort> {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/data")
            .join(format!("sysfs_typec_{name}"));
        read_typec_ports(&root).unwrap()
    }

    /// Supported modes on all penguin42's Snapdragon UCSI ports (cyme#121)
    fn snapdragon_modes() -> Vec<TypecMode> {
        vec![
            TypecMode::Usb2,
            TypecMode::Usb3,
            TypecMode::Thunderbolt,
            TypecMode::DisplayPort,
        ]
    }

    /// Device Tree UCSI: no port-mapper links, identity or cable
    fn assert_snapdragon(p: &TypecPort) {
        assert!(p.connected);
        assert_eq!(p.supported_modes, snapdragon_modes());
        assert_eq!(p.partner, Some(TypecPartner { identity: None }));
        assert_eq!(p.cable, None);
        assert!(p.usb_ports.is_empty());
        assert!(p.pd_identities().is_empty());
    }

    #[test]
    fn test_real_soup_host() {
        let ports = real("soup");
        assert_eq!(ports.len(), 2);
        ports.iter().for_each(assert_snapdragon);

        // Dell hub with DP alt mode entered
        let p0 = &ports[0];
        assert_eq!(p0.data_role, Some(DataRole::Host));
        assert_eq!(p0.power_role, Some(PowerRole::Source));
        assert_eq!(p0.orientation, Some(Orientation::Reverse));
        assert_eq!(p0.active_modes, vec![TypecMode::DisplayPort]);

        // host but sink to dragon: roles are independent
        let p1 = &ports[1];
        assert_eq!(p1.data_role, Some(DataRole::Host));
        assert_eq!(p1.power_role, Some(PowerRole::Sink));
        assert!(p1.active_modes.is_empty());
    }

    #[test]
    fn test_real_dragon_device() {
        let ports = real("dragon");
        assert_eq!(ports.len(), 2);
        ports.iter().for_each(assert_snapdragon);

        // charger
        assert_eq!(ports[0].data_role, Some(DataRole::Device));
        assert_eq!(ports[0].power_role, Some(PowerRole::Sink));
        // device to soup
        assert_eq!(ports[1].data_role, Some(DataRole::Device));
        assert_eq!(ports[1].power_role, Some(PowerRole::Source));
        assert!(ports.iter().all(|p| p.active_modes.is_empty()));
    }

    #[test]
    fn test_real_dragon_hub() {
        let ports = real("dragon_hub");
        assert_eq!(ports.len(), 2);
        ports.iter().for_each(assert_snapdragon);
        assert_eq!(ports[0].orientation, Some(Orientation::Normal));
        assert_eq!(ports[0].data_role, Some(DataRole::Host));
    }

    #[test]
    fn test_missing_root() {
        assert!(read_typec_ports(Path::new("/nonexistent/typec"))
            .unwrap()
            .is_empty());
    }
}
