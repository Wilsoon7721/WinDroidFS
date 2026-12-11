pub mod adb;
pub mod adb_files;
pub mod driver;
pub mod folders;
pub mod frame;
pub mod global_drive;
pub mod instance;
pub mod ipc;
pub mod logging;
pub mod pairing;
pub mod phone;
pub mod phone_versions;
pub mod read_cache;
pub mod session;
pub mod socket;
pub mod tether;
pub mod updater;
pub mod usb_watch;
pub mod webdav;
pub mod wifi;
pub mod winfsp_fs;

/// The phone protocol, generated from `packages/binary-protocol/windroid.proto`.
pub mod windroid {
    include!(concat!(env!("OUT_DIR"), "/windroid.rs"));
}

pub mod android {
    //! USB identities shared by the daemon and the driver service.

    /// Standard Android manufacturer vendor IDs
    pub const ANDROID_VIDS: &[u16] = &[
        0x04e8, // Samsung
        0x18d1, // Google / Nexus / Pixel
        0x22d9, // OnePlus / Oppo
        0x2717, // Xiaomi
        0x1004, // LG
        0x0fce, // Sony
        0x22b8, // Motorola
        0x2a70, // OnePlus
    ];

    /// The phone's identity once it's in Accessory Mode (Google VID, AOA PIDs)
    pub const AOA_VID: u16 = 0x18d1;
    pub const AOA_PIDS: std::ops::RangeInclusive<u16> = 0x2d00..=0x2d05;

    pub fn is_aoa_identity(vid: u16, pid: u16) -> bool {
        vid == AOA_VID && AOA_PIDS.contains(&pid)
    }

    /// A phone in its normal (MTP / file transfer) mode, i.e. what the AOA handshake is sent to.
    pub fn is_normal_android_identity(vid: u16, pid: u16) -> bool {
        ANDROID_VIDS.contains(&vid) && !is_aoa_identity(vid, pid)
    }

    pub const PHONE_MAKER_VIDS: &[u16] = &[
        0x0b05, 0x0e8d, 0x1bbb, 0x12d1, 0x2d95, 0x19d2, 0x17ef, 0x0bb4, 0x2ae5, 0x2e04, 0x2a45,
        0x1782, 0x05c6, 0x04dd, 0x0482, 0x2207, 0x1f3a,
    ];

    pub fn restorable_vids() -> Vec<u16> {
        ANDROID_VIDS
            .iter()
            .chain(PHONE_MAKER_VIDS)
            .copied()
            .collect()
    }

    pub type InterfaceClass = (u8, u8, u8);
    pub const MTP_INTERFACE: InterfaceClass = (0x06, 0x01, 0x01);
    pub const ADB_INTERFACE: InterfaceClass = (0xff, 0x42, 0x01);

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Recognised {
        KnownVendor,
        AdbInterface,
        PhoneMakerMtp,
    }

    impl Recognised {
        pub fn reason(self) -> &'static str {
            match self {
                Recognised::KnownVendor => "known Android vendor",
                Recognised::AdbInterface => "has an ADB interface",
                Recognised::PhoneMakerMtp => "phone maker with an MTP interface",
            }
        }
    }

    pub fn recognise(vid: u16, pid: u16, interfaces: &[InterfaceClass]) -> Option<Recognised> {
        if is_aoa_identity(vid, pid) {
            None
        } else if ANDROID_VIDS.contains(&vid) {
            Some(Recognised::KnownVendor)
        } else if interfaces.contains(&ADB_INTERFACE) {
            Some(Recognised::AdbInterface)
        } else if PHONE_MAKER_VIDS.contains(&vid) && interfaces.contains(&MTP_INTERFACE) {
            Some(Recognised::PhoneMakerMtp)
        } else {
            None
        }
    }

    pub fn may_be_phone(interfaces: &[InterfaceClass]) -> bool {
        interfaces.contains(&MTP_INTERFACE) || interfaces.contains(&ADB_INTERFACE)
    }

    pub fn describe_interfaces(interfaces: &[InterfaceClass]) -> String {
        if interfaces.is_empty() {
            return "no interfaces".into();
        }
        interfaces
            .iter()
            .map(|(c, s, p)| format!("{c:02x}/{s:02x}/{p:02x}"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub fn parse_compatible_id(id: &str) -> Option<InterfaceClass> {
        let rest = id.to_ascii_lowercase();
        let rest = rest.strip_prefix("usb\\class_")?;
        let (class, rest) = rest.split_once("&subclass_")?;
        let (sub, proto) = rest.split_once("&prot_")?;
        Some((
            u8::from_str_radix(class, 16).ok()?,
            u8::from_str_radix(sub, 16).ok()?,
            u8::from_str_radix(proto, 16).ok()?,
        ))
    }

    /// Every accessory identity as `(vid, pid)` pairs.
    pub fn aoa_identities() -> Vec<(u16, u16)> {
        AOA_PIDS.map(|pid| (AOA_VID, pid)).collect()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn recognises_phones_and_leaves_other_devices_alone() {
            assert_eq!(
                recognise(0x04e8, 0x6860, &[]),
                Some(Recognised::KnownVendor)
            );
            assert_eq!(
                recognise(0x0b05, 0x7770, &[ADB_INTERFACE]),
                Some(Recognised::AdbInterface)
            );
            assert_eq!(
                recognise(0x0e8d, 0x2008, &[MTP_INTERFACE]),
                Some(Recognised::PhoneMakerMtp)
            );
            assert_eq!(recognise(0x0b05, 0x19af, &[(0x03, 0x00, 0x00)]), None);
            assert_eq!(recognise(0x04a9, 0x3299, &[MTP_INTERFACE]), None);
            assert_eq!(recognise(0x18d1, 0x2d01, &[ADB_INTERFACE]), None);
        }

        #[test]
        fn parses_windows_compatible_ids() {
            assert_eq!(
                parse_compatible_id(r"USB\Class_06&SubClass_01&Prot_01"),
                Some(MTP_INTERFACE)
            );
            assert_eq!(
                parse_compatible_id(r"USB\Class_ff&SubClass_42&Prot_01"),
                Some(ADB_INTERFACE)
            );
            assert_eq!(parse_compatible_id(r"USB\Class_06&SubClass_01"), None);
            assert_eq!(parse_compatible_id(r"USB\MS_COMP_MTP"), None);
        }
    }
}
