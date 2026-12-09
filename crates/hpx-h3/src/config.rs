use std::convert::TryFrom;

use crate::proto::{frame, varint::VarInt};

/// Maximum experimental settings appended to a SETTINGS frame.
pub(crate) const MAX_EXPERIMENTAL_SETTINGS: usize = 4;
/// Maximum entries in an explicit settings order.
pub(crate) const MAX_SETTINGS_ORDER: usize = 12;

/// Configures the HTTP/3 connection
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct Config {
    /// Just like in HTTP/2, HTTP/3 also uses the concept of "grease"
    /// to prevent potential interoperability issues in the future.
    /// In HTTP/3, the concept of grease is used to ensure that the protocol can evolve
    /// and accommodate future changes without breaking existing implementations.
    pub(crate) send_grease: bool,

    #[cfg(test)]
    pub(crate) send_settings: bool,

    /// HTTP/3 Settings
    pub settings: Settings,
}

/// HTTP/3 Settings
#[derive(Debug, Clone, Copy)]
pub struct Settings {
    /// The MAX_FIELD_SECTION_SIZE in HTTP/3 refers to the maximum size of the dynamic table used in HPACK compression.
    /// HPACK is the compression algorithm used in HTTP/3 to reduce the size of the header fields in HTTP requests and responses.

    /// In HTTP/3, the MAX_FIELD_SECTION_SIZE is set to 12.
    /// This means that the dynamic table used for HPACK compression can have a maximum size of 2^12 bytes, which is 4KB.
    pub(crate) max_field_section_size: u64,

    /// <https://datatracker.ietf.org/doc/html/draft-ietf-webtrans-http3/#section-3.1>
    /// Sets `SETTINGS_ENABLE_WEBTRANSPORT` if enabled
    pub(crate) enable_webtransport: bool,
    /// <https://www.rfc-editor.org/info/rfc8441> defines an extended CONNECT method in Section 4,
    /// enabled by the SETTINGS_ENABLE_CONNECT_PROTOCOL parameter.
    /// That parameter is only defined for HTTP/2.
    /// for extended CONNECT in HTTP/3; instead, the SETTINGS_ENABLE_WEBTRANSPORT setting implies that an endpoint supports extended CONNECT.
    pub(crate) enable_extended_connect: bool,
    /// Enable HTTP Datagrams, see <https://datatracker.ietf.org/doc/rfc9297/> for details
    pub(crate) enable_datagram: bool,
    /// The maximum number of concurrent streams that can be opened by the peer.
    pub(crate) max_webtransport_sessions: u64,

    /// `SETTINGS_QPACK_MAX_TABLE_CAPACITY` (RFC 9204).
    ///
    /// Defaults to 0; a non-zero value enables the dynamic table for header
    /// and trailer field sections in both directions.
    pub(crate) qpack_max_table_capacity: u64,

    /// `SETTINGS_QPACK_BLOCKED_STREAMS` (RFC 9204).
    pub(crate) qpack_blocked_streams: u64,

    /// Extra setting identifiers appended to the frame.
    pub(crate) extras: [(frame::SettingId, u64); MAX_EXPERIMENTAL_SETTINGS],

    /// Number of valid `extras` entries.
    pub(crate) extras_len: usize,

    /// Requested wire order for setting identifiers.
    pub(crate) order: [frame::SettingId; MAX_SETTINGS_ORDER],

    /// Number of valid `order` entries.
    pub(crate) order_len: usize,
}

impl From<&frame::Settings> for Settings {
    fn from(settings: &frame::Settings) -> Self {
        let defaults: Self = Default::default();
        Self {
            max_field_section_size: settings
                .get(frame::SettingId::MAX_HEADER_LIST_SIZE)
                .unwrap_or(defaults.max_field_section_size),
            enable_webtransport: settings
                .get(frame::SettingId::ENABLE_WEBTRANSPORT)
                .map(|value| value != 0)
                .unwrap_or(defaults.enable_webtransport),
            max_webtransport_sessions: settings
                .get(frame::SettingId::WEBTRANSPORT_MAX_SESSIONS)
                .unwrap_or(defaults.max_webtransport_sessions),
            enable_datagram: settings
                .get(frame::SettingId::H3_DATAGRAM)
                .map(|value| value != 0)
                .unwrap_or(defaults.enable_datagram),
            enable_extended_connect: settings
                .get(frame::SettingId::ENABLE_CONNECT_PROTOCOL)
                .map(|value| value != 0)
                .unwrap_or(defaults.enable_extended_connect),
            qpack_max_table_capacity: settings
                .get(frame::SettingId::QPACK_MAX_TABLE_CAPACITY)
                .unwrap_or(defaults.qpack_max_table_capacity),
            qpack_blocked_streams: settings
                .get(frame::SettingId::QPACK_MAX_BLOCKED_STREAMS)
                .unwrap_or(defaults.qpack_blocked_streams),
            extras: defaults.extras,
            extras_len: 0,
            order: defaults.order,
            order_len: 0,
        }
    }
}

impl TryFrom<Config> for frame::Settings {
    type Error = frame::SettingsError;
    fn try_from(value: Config) -> Result<Self, Self::Error> {
        let Config {
            send_grease,
            #[cfg(test)]
                send_settings: _,
            settings:
                Settings {
                    max_field_section_size,
                    enable_webtransport,
                    enable_extended_connect,
                    enable_datagram,
                    max_webtransport_sessions,
                    qpack_max_table_capacity,
                    qpack_blocked_streams,
                    extras,
                    extras_len,
                    order,
                    order_len,
                },
        } = value;

        let mut entries =
            Vec::with_capacity(8 + MAX_EXPERIMENTAL_SETTINGS + usize::from(send_grease));
        entries.push((
            frame::SettingId::QPACK_MAX_TABLE_CAPACITY,
            qpack_max_table_capacity,
        ));
        entries.push((
            frame::SettingId::MAX_HEADER_LIST_SIZE,
            max_field_section_size,
        ));
        entries.push((
            frame::SettingId::QPACK_MAX_BLOCKED_STREAMS,
            qpack_blocked_streams,
        ));
        entries.push((
            frame::SettingId::ENABLE_CONNECT_PROTOCOL,
            enable_extended_connect as u64,
        ));
        entries.push((
            frame::SettingId::ENABLE_WEBTRANSPORT,
            enable_webtransport as u64,
        ));
        entries.push((frame::SettingId::H3_DATAGRAM, enable_datagram as u64));
        entries.push((
            frame::SettingId::WEBTRANSPORT_MAX_SESSIONS,
            max_webtransport_sessions,
        ));
        if send_grease {
            //  Grease Settings (https://www.rfc-editor.org/rfc/rfc9114.html#name-defined-settings-parameters)
            //= https://www.rfc-editor.org/rfc/rfc9114#section-7.2.4.1
            //# Setting identifiers of the format 0x1f * N + 0x21 for non-negative
            //# integer values of N are reserved to exercise the requirement that
            //# unknown identifiers be ignored.  Such settings have no defined
            //# meaning.  Endpoints SHOULD include at least one such setting in their
            //# SETTINGS frame.
            entries.push((frame::SettingId::grease(), 0));
        }
        let experimental = &extras[..extras_len.min(MAX_EXPERIMENTAL_SETTINGS)];
        entries.extend(experimental.iter().copied());

        // Apply the requested order; identifiers not listed keep their
        // default relative order after the explicitly ordered ones.
        if order_len > 0 {
            let mut ordered = Vec::with_capacity(entries.len());
            let mut used = vec![false; entries.len()];
            for id in &order[..order_len.min(MAX_SETTINGS_ORDER)] {
                if let Some(index) = entries
                    .iter()
                    .enumerate()
                    .position(|(index, (entry, _))| !used[index] && entry == id)
                {
                    ordered.push(entries[index]);
                    used[index] = true;
                }
            }
            for (index, entry) in entries.into_iter().enumerate() {
                if !used[index] {
                    ordered.push(entry);
                }
            }
            entries = ordered;
        }

        let mut settings = frame::Settings::default();
        for (id, value) in entries {
            settings.insert(id, value)?;
        }
        Ok(settings)
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            max_field_section_size: VarInt::MAX.0,
            enable_webtransport: false,
            enable_extended_connect: false,
            enable_datagram: false,
            max_webtransport_sessions: 0,
            qpack_max_table_capacity: 0,
            qpack_blocked_streams: 0,
            extras: [(frame::SettingId(0), 0); MAX_EXPERIMENTAL_SETTINGS],
            extras_len: 0,
            order: [frame::SettingId(0); MAX_SETTINGS_ORDER],
            order_len: 0,
        }
    }
}

impl Settings {
    /// <https://datatracker.ietf.org/doc/html/draft-ietf-webtrans-http3/#section-3.1>
    /// Sets `SETTINGS_ENABLE_WEBTRANSPORT` if enabled
    pub const fn enable_webtransport(&self) -> bool {
        self.enable_webtransport
    }

    /// Enable HTTP Datagrams, see <https://datatracker.ietf.org/doc/rfc9297/> for details
    pub const fn enable_datagram(&self) -> bool {
        self.enable_datagram
    }

    /// <https://www.rfc-editor.org/info/rfc8441> defines an extended CONNECT method in Section 4,
    /// enabled by the SETTINGS_ENABLE_CONNECT_PROTOCOL parameter.
    /// That parameter is only defined for HTTP/2.
    /// for extended CONNECT in HTTP/3; instead, the SETTINGS_ENABLE_WEBTRANSPORT setting implies that an endpoint supports extended CONNECT.
    pub const fn enable_extended_connect(&self) -> bool {
        self.enable_extended_connect
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            send_grease: true,
            #[cfg(test)]
            send_settings: true,
            settings: Default::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::frame::SettingId;

    #[test]
    fn order_and_extras_are_encoded_in_order() {
        let mut config = Config {
            send_grease: false,
            ..Config::default()
        };
        config.settings.max_field_section_size = 1234;
        config.settings.order[0] = SettingId::MAX_HEADER_LIST_SIZE;
        config.settings.order[1] = SettingId::QPACK_MAX_TABLE_CAPACITY;
        config.settings.order_len = 2;

        // A grease-shaped experimental identifier.
        let experimental = SettingId(0x1f * 3 + 0x21);
        config.settings.extras[0] = (experimental, 7);
        config.settings.extras_len = 1;

        let settings: frame::Settings = config.try_into().expect("settings");
        let entries: Vec<_> = settings.iter().collect();

        assert_eq!(
            entries[0],
            (SettingId::MAX_HEADER_LIST_SIZE, 1234),
            "{entries:?}"
        );
        assert_eq!(
            entries[1],
            (SettingId::QPACK_MAX_TABLE_CAPACITY, 0),
            "{entries:?}"
        );
        assert!(entries.contains(&(experimental, 7)), "{entries:?}");
    }

    #[test]
    fn qpack_capacity_is_advertised() {
        let mut config = Config::default();
        config.settings.qpack_max_table_capacity = 4096;
        config.settings.qpack_blocked_streams = 100;

        let settings: frame::Settings = config.try_into().expect("settings");
        assert_eq!(
            settings.get(SettingId::QPACK_MAX_TABLE_CAPACITY),
            Some(4096)
        );
        assert_eq!(
            settings.get(SettingId::QPACK_MAX_BLOCKED_STREAMS),
            Some(100)
        );
    }

    #[test]
    fn unlisted_settings_keep_their_default_order() {
        let mut config = Config {
            send_grease: false,
            ..Config::default()
        };
        config.settings.order[0] = SettingId::QPACK_MAX_BLOCKED_STREAMS;
        config.settings.order_len = 1;

        let settings: frame::Settings = config.try_into().expect("settings");
        let entries: Vec<_> = settings.iter().collect();
        assert_eq!(
            entries[0].0,
            SettingId::QPACK_MAX_BLOCKED_STREAMS,
            "{entries:?}"
        );
        // Everything else still appears, in the default order.
        assert_eq!(entries[1].0, SettingId::QPACK_MAX_TABLE_CAPACITY);
        assert_eq!(entries[2].0, SettingId::MAX_HEADER_LIST_SIZE);
    }
}
