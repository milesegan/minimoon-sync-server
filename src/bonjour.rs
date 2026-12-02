//! Bonjour advertising: `_minimoonsync._tcp` with `id`, `name`, and `pv` TXT records.

use crate::network::{is_excluded_interface, is_usable_private_ipv4};
use anyhow::Result;
use mdns_sd::{IfKind, IfPredicate, ServiceDaemon, ServiceInfo};
use std::collections::HashMap;
use std::net::IpAddr;
use std::time::Duration;
use uuid::Uuid;

/// The Bonjour service type advertised on the local network.
pub const SERVICE_TYPE: &str = "_minimoonsync._tcp.local.";

/// The sync protocol version advertised in the `pv` TXT record.
pub const PROTOCOL_VERSION: &str = "1";

const FALLBACK_DISPLAY_NAME: &str = "Minimoon Sync";
const FALLBACK_HOST_LABEL: &str = "minimoon-sync";
const MAX_DNS_LABEL_BYTES: usize = 63;
const UNREGISTER_TIMEOUT: Duration = Duration::from_millis(250);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(250);

/// Details advertised for a running sync server instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Advertisement {
    pub server_id: Uuid,
    pub name: String,
    pub port: u16,
}

/// Manages a registered Bonjour advertisement; dropping it withdraws and shuts down the daemon.
pub struct Advertiser {
    daemon: ServiceDaemon,
    fullname: Option<String>,
    current: Option<Advertisement>,
}

impl Advertiser {
    /// Creates a new mDNS advertiser daemon.
    pub fn new() -> Result<Self> {
        Ok(Self {
            daemon: ServiceDaemon::new()?,
            fullname: None,
            current: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn new_with_port(port: u16) -> Result<Self> {
        Ok(Self {
            daemon: ServiceDaemon::new_with_port(port)?,
            fullname: None,
            current: None,
        })
    }

    /// Advertises the service, replacing any earlier advertisement whose details differ.
    pub fn advertise(&mut self, advertisement: &Advertisement) -> Result<()> {
        if self.current.as_ref() == Some(advertisement) {
            return Ok(());
        }

        self.withdraw();
        let info = build_service_info(advertisement)?;
        let fullname = info.get_fullname().to_string();
        self.daemon.register(info)?;
        tracing::info!("advertising {fullname} on port {}", advertisement.port);
        self.fullname = Some(fullname);
        self.current = Some(advertisement.clone());
        Ok(())
    }

    /// Withdraws the active advertisement if one is registered.
    pub fn withdraw(&mut self) {
        if let Some(fullname) = self.fullname.take() {
            if let Ok(done) = self.daemon.unregister(&fullname) {
                let _ = done.recv_timeout(UNREGISTER_TIMEOUT);
            }
        }
        self.current = None;
    }
}

impl Drop for Advertiser {
    fn drop(&mut self) {
        self.withdraw();
        if let Ok(done) = self.daemon.shutdown() {
            let _ = done.recv_timeout(SHUTDOWN_TIMEOUT);
        }
    }
}

/// Returns the friendly display name for this machine (computer name, falling back to hostname).
pub fn default_display_name() -> String {
    #[cfg(target_os = "macos")]
    if let Some(name) = macos_computer_name() {
        return name;
    }

    hostname_display_name()
}

#[cfg(target_os = "macos")]
fn macos_computer_name() -> Option<String> {
    use core_foundation::base::TCFType;
    use core_foundation::string::{CFString, CFStringRef};
    use std::ffi::c_void;

    #[link(name = "SystemConfiguration", kind = "framework")]
    extern "C" {
        fn SCDynamicStoreCopyComputerName(
            store: *const c_void,
            name_encoding: *mut u32,
        ) -> CFStringRef;
    }

    // SAFETY: Passing null uses a temporary session and returns an owned CFStringRef or null.
    let ptr = unsafe { SCDynamicStoreCopyComputerName(std::ptr::null(), std::ptr::null_mut()) };
    if ptr.is_null() {
        return None;
    }

    // SAFETY: `ptr` is non-null and follows Core Foundation's Copy rule (+1 retain count).
    let cf_string = unsafe { CFString::wrap_under_create_rule(ptr) };
    let name = cf_string.to_string();
    let trimmed = name.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn hostname_display_name() -> String {
    let host = gethostname::gethostname().to_string_lossy().into_owned();
    normalize_display_name(&host)
}

fn normalize_display_name(raw: &str) -> String {
    let stripped = strip_local_suffix(raw).trim();
    if stripped.is_empty() {
        FALLBACK_DISPLAY_NAME.to_string()
    } else {
        stripped.to_string()
    }
}

fn strip_local_suffix(raw: &str) -> &str {
    let trimmed = raw.trim().trim_end_matches('.');
    if trimmed.len() >= 6 && trimmed.as_bytes()[trimmed.len() - 6..].eq_ignore_ascii_case(b".local")
    {
        // Safe because ".local" is 6 ASCII bytes, so `trimmed.len() - 6` is a UTF-8 boundary.
        &trimmed[..trimmed.len() - 6]
    } else {
        trimmed
    }
}

/// Normalizes an OS hostname into a single-label mDNS hostname (`<label>.local.`, RFC 6762 §3).
fn normalize_host_label(raw_host: &str) -> String {
    let first_label = strip_local_suffix(raw_host)
        .trim()
        .split('.')
        .find(|segment| !segment.trim().is_empty())
        .unwrap_or("");
    let base = first_label
        .trim()
        .chars()
        .map(|ch| if ch.is_whitespace() { '-' } else { ch })
        .collect::<String>();
    let base = base.trim_matches('-');
    let truncated = truncate_utf8(base, MAX_DNS_LABEL_BYTES).trim_end_matches('-');
    let label = if truncated.is_empty() {
        FALLBACK_HOST_LABEL
    } else {
        truncated
    };
    format!("{label}.local.")
}

fn is_advertisable_interface(name: &str, ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ipv4) => is_usable_private_ipv4(ipv4) && !is_excluded_interface(name),
        IpAddr::V6(_) => false,
    }
}

fn build_service_info(advertisement: &Advertisement) -> Result<ServiceInfo> {
    let host = gethostname::gethostname().to_string_lossy().into_owned();
    build_service_info_with_host(advertisement, &host)
}

fn build_service_info_with_host(
    advertisement: &Advertisement,
    raw_host: &str,
) -> Result<ServiceInfo> {
    let txt = build_txt_records(advertisement);
    let display_name = txt
        .get("name")
        .map(String::as_str)
        .unwrap_or(FALLBACK_DISPLAY_NAME);
    let instance = truncate_label(display_name);
    let host = normalize_host_label(raw_host);
    // The HTTP listener binds IPv4 only (`0.0.0.0`), so advertise only reachable private
    // LAN IPv4 interfaces (excluding IPv6, loopback, link-local, and VPN/virtual tunnels).
    let mut info = ServiceInfo::new(SERVICE_TYPE, &instance, &host, "", advertisement.port, txt)?
        .enable_addr_auto();
    info.set_interfaces(vec![IfKind::Predicate(IfPredicate::new(|intf| {
        is_advertisable_interface(&intf.name, intf.ip())
    }))]);
    Ok(info)
}

fn build_txt_records(advertisement: &Advertisement) -> HashMap<String, String> {
    let display_name = if advertisement.name.trim().is_empty() {
        default_display_name()
    } else {
        advertisement.name.trim().to_string()
    };

    let mut txt = HashMap::with_capacity(3);
    txt.insert("id".to_string(), advertisement.server_id.to_string());
    txt.insert(
        "name".to_string(),
        truncate_txt_value("name", &display_name),
    );
    txt.insert("pv".to_string(), PROTOCOL_VERSION.to_string());
    txt
}

/// DNS labels are at most 63 bytes; cut on a UTF-8 character boundary.
fn truncate_label(name: &str) -> String {
    let trimmed = name.trim();
    let source = if trimmed.is_empty() {
        FALLBACK_DISPLAY_NAME
    } else {
        trimmed
    };
    truncate_utf8(source, MAX_DNS_LABEL_BYTES).to_string()
}

/// RFC 6763 §6.1: each `key=value` TXT entry has a single length byte (<= 255 bytes total).
fn truncate_txt_value(key: &str, value: &str) -> String {
    let max_bytes = usize::from(u8::MAX).saturating_sub(key.len() + 1);
    truncate_utf8(value, max_bytes).to_string()
}

fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    let mut end = text.len().min(max_bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn builds_service_info_matching_shared_contract() {
        let server_id = Uuid::new_v4();
        let advertisement = Advertisement {
            server_id,
            name: "Miles’s MacBook Pro".to_string(),
            port: 41324,
        };

        let info = build_service_info_with_host(&advertisement, "vader-2.local").unwrap();

        assert_eq!(info.get_type(), "_minimoonsync._tcp.local.");
        assert_eq!(info.get_port(), 41324);
        assert_eq!(info.get_hostname(), "vader-2.local.");
        assert!(info.is_addr_auto());
        assert_eq!(
            info.get_fullname(),
            "Miles’s MacBook Pro._minimoonsync._tcp.local."
        );
        assert_eq!(
            info.get_property_val_str("id"),
            Some(server_id.to_string().as_str())
        );
        assert_eq!(
            info.get_property_val_str("name"),
            Some("Miles’s MacBook Pro")
        );
        assert_eq!(info.get_property_val_str("pv"), Some("1"));
        assert_eq!(info.get_properties().len(), 3);
    }

    #[test]
    fn truncates_long_names_on_a_character_boundary() {
        let long = "é".repeat(40);
        let label = truncate_label(&long);
        assert!(label.len() <= 63);
        assert!(long.starts_with(&label));
        assert_eq!(truncate_label(""), FALLBACK_DISPLAY_NAME);
        assert_eq!(truncate_label("   "), FALLBACK_DISPLAY_NAME);
    }

    #[test]
    fn truncates_long_txt_name_within_rfc_limit() {
        let advertisement = Advertisement {
            server_id: Uuid::new_v4(),
            name: "é".repeat(150),
            port: 41324,
        };

        let info = build_service_info_with_host(&advertisement, "studio-pc").unwrap();
        let txt_name = info.get_property_val_str("name").unwrap();
        assert!(txt_name.len() <= 250);
        assert!("é".repeat(150).starts_with(txt_name));
    }

    #[test]
    fn normalizes_host_labels_and_display_names() {
        assert_eq!(normalize_host_label("vader-2.local"), "vader-2.local.");
        assert_eq!(normalize_host_label("vader-2.local."), "vader-2.local.");
        assert_eq!(normalize_host_label("MILES-PC.LOCAL"), "MILES-PC.local.");
        assert_eq!(
            normalize_host_label("workstation.corp.example.com"),
            "workstation.local."
        );
        assert_eq!(
            normalize_host_label(".leading-dot.local"),
            "leading-dot.local."
        );
        assert_eq!(normalize_host_label("   "), "minimoon-sync.local.");
        assert_eq!(normalize_host_label("my host"), "my-host.local.");

        let hyphen_at_limit = format!("{}-tail", "a".repeat(62));
        assert_eq!(
            normalize_host_label(&hyphen_at_limit),
            format!("{}.local.", "a".repeat(62))
        );

        assert_eq!(normalize_display_name("vader-2.local"), "vader-2");
        assert_eq!(normalize_display_name("MILES-PC.LOCAL."), "MILES-PC");
        assert_eq!(normalize_display_name("aé"), "aé");
        assert_eq!(normalize_display_name("  "), FALLBACK_DISPLAY_NAME);
    }

    #[test]
    fn filters_to_usable_private_ipv4_lan_interfaces() {
        assert!(is_advertisable_interface(
            "en0",
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 17))
        ));
        assert!(is_advertisable_interface(
            "Wi-Fi",
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))
        ));
        assert!(!is_advertisable_interface(
            "utun0",
            IpAddr::V4(Ipv4Addr::new(10, 8, 0, 2))
        ));
        assert!(!is_advertisable_interface(
            "docker0",
            IpAddr::V4(Ipv4Addr::new(172, 17, 0, 1))
        ));
        assert!(!is_advertisable_interface(
            "lo0",
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        ));
        assert!(!is_advertisable_interface(
            "en0",
            IpAddr::V4(Ipv4Addr::new(169, 254, 1, 2))
        ));
        assert!(!is_advertisable_interface(
            "en0",
            IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))
        ));
        assert!(!is_advertisable_interface(
            "en0",
            IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1))
        ));
    }

    #[test]
    fn default_display_name_is_non_empty() {
        assert!(!default_display_name().trim().is_empty());
    }

    #[test]
    fn advertiser_advertise_and_withdraw_lifecycle() {
        // Use an ephemeral port in tests so unit tests never broadcast on UDP 5353.
        let mut advertiser = Advertiser::new_with_port(0).unwrap();
        let first = Advertisement {
            server_id: Uuid::new_v4(),
            name: "Studio Mac".to_string(),
            port: 41324,
        };
        advertiser.advertise(&first).unwrap();
        let fullname = advertiser.fullname.clone().unwrap();
        assert!(fullname.ends_with("._minimoonsync._tcp.local."));

        // Re-advertising identical details is a no-op.
        advertiser.advertise(&first).unwrap();
        assert_eq!(advertiser.fullname.as_deref(), Some(fullname.as_str()));

        // Updating advertisement replaces the active registration cleanly.
        let updated = Advertisement {
            port: 41325,
            ..first
        };
        advertiser.advertise(&updated).unwrap();
        assert_eq!(advertiser.current.as_ref(), Some(&updated));

        advertiser.withdraw();
        assert!(advertiser.fullname.is_none());
        assert!(advertiser.current.is_none());
    }
}
