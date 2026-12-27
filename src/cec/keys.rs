//! Named CEC 1.4 User Control Codes allowed for a machine client.

/// A key that can only be constructed by looking up an allowed name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoteKey {
    name: &'static str,
    code: u8,
}

impl RemoteKey {
    pub const fn name(self) -> &'static str {
        self.name
    }

    pub const fn code(self) -> u8 {
        self.code
    }
}

const ALLOWED: &[(&str, u8)] = &[
    ("select", 0x00),
    ("up", 0x01),
    ("down", 0x02),
    ("left", 0x03),
    ("right", 0x04),
    ("root_menu", 0x09),
    ("setup_menu", 0x0a),
    ("contents_menu", 0x0b),
    ("favorite_menu", 0x0c),
    ("exit", 0x0d),
    ("number_0", 0x20),
    ("number_1", 0x21),
    ("number_2", 0x22),
    ("number_3", 0x23),
    ("number_4", 0x24),
    ("number_5", 0x25),
    ("number_6", 0x26),
    ("number_7", 0x27),
    ("number_8", 0x28),
    ("number_9", 0x29),
    ("enter", 0x2b),
    ("clear", 0x2c),
    ("channel_up", 0x30),
    ("channel_down", 0x31),
    ("display_information", 0x35),
    ("play", 0x44),
    ("stop", 0x45),
    ("pause", 0x46),
    ("rewind", 0x48),
    ("fast_forward", 0x49),
    ("forward", 0x4b),
    ("backward", 0x4c),
    ("f1_blue", 0x71),
    ("f2_red", 0x72),
    ("f3_green", 0x73),
    ("f4_yellow", 0x74),
];

/// Exact, case-sensitive lookup. There is no numeric form or raw-code input.
pub fn key_by_name(name: &str) -> Option<RemoteKey> {
    ALLOWED
        .iter()
        .find(|(allowed, _)| *allowed == name)
        .map(|&(name, code)| RemoteKey { name, code })
}

#[cfg(test)]
mod tests {
    use super::{ALLOWED, key_by_name};

    #[test]
    fn forbidden_codes_have_no_name_and_raw_codes_do_not_parse() {
        for code in [0x34, 0x40, 0x41, 0x42, 0x43, 0x69, 0x6a, 0x6b, 0x6c, 0x6d]
            .into_iter()
            .chain(0x60..=0x68)
        {
            assert!(!ALLOWED.iter().any(|&(_, allowed)| allowed == code));
            assert!(key_by_name(&format!("{code:02X}")).is_none());
        }
        for raw_or_forbidden in [
            "0x44",
            "44",
            "Down",
            "power",
            "volume_up",
            "mute",
            "input_select",
        ] {
            assert!(key_by_name(raw_or_forbidden).is_none());
        }
    }
}
