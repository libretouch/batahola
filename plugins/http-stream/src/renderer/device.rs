//! Who this device is to others.

use std::{fs, net::IpAddr, path::Path};

/// What this device is called: the configured name, or else the one the
/// system has. Asked each time, so that a new name counts at once.
pub fn name(configured: &str) -> String {
    if !configured.is_empty() {
        return configured.to_owned();
    }
    let pretty = fs::read_to_string("/etc/machine-info")
        .ok()
        .and_then(|text| pretty_hostname(&text));
    pretty
        .or_else(|| {
            let name = fs::read_to_string("/proc/sys/kernel/hostname").ok()?;
            Some(name.trim().to_owned())
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "Batahola".to_owned())
}

/// `PRETTY_HOSTNAME` of `machine-info(5)`, which is quoted like in a shell.
fn pretty_hostname(text: &str) -> Option<String> {
    let value = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("PRETTY_HOSTNAME="))?
        .trim();
    let quoted = |quote| value.strip_prefix(quote)?.strip_suffix(quote);
    if let Some(value) = quoted('\'') {
        return Some(value.to_owned());
    }
    let mut name = String::new();
    let mut chars = quoted('"').unwrap_or(value).chars();
    while let Some(c) = chars.next() {
        name.push(if c == '\\' { chars.next()? } else { c });
    }
    Some(name)
}

/// An id that stays the same for as long as the plugin's state is kept.
/// Others recognise the device by it.
pub fn id(state: &Path) -> String {
    let path = state.join("renderer-id");
    if let Ok(id) = fs::read_to_string(&path)
        && is_uuid(id.trim())
    {
        return id.trim().to_owned();
    }
    let id = fs::read_to_string("/proc/sys/kernel/random/uuid")
        .map(|id| id.trim().to_owned())
        .unwrap_or_default();
    let kept = fs::create_dir_all(state).and_then(|()| fs::write(&path, format!("{id}\n")));
    if let Err(err) = kept {
        tracing::warn!(%err, path = %path.display(), "cannot keep the renderer's id");
    }
    id
}

fn is_uuid(text: &str) -> bool {
    text.len() == 36
        && text
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
}

/// Whether `address` can only be on a local network. UPnP is not for others,
/// and answering them would let anyone aim this device at a third party.
pub fn is_local(address: IpAddr) -> bool {
    match address.to_canonical() {
        IpAddr::V4(address) => {
            address.is_private() || address.is_link_local() || address.is_loopback()
        }
        IpAddr::V6(address) => {
            address.is_unique_local() || address.is_unicast_link_local() || address.is_loopback()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pretty_hostname_is_unquoted() {
        let parse = |line: &str| pretty_hostname(&format!("CHASSIS=embedded\n{line}\n"));
        assert_eq!(
            parse("PRETTY_HOSTNAME=\"Küche \\\"1\\\"\"").as_deref(),
            Some("Küche \"1\"")
        );
        assert_eq!(parse("PRETTY_HOSTNAME=Bad").as_deref(), Some("Bad"));
        assert_eq!(parse("PRETTY_HOSTNAME='a b'").as_deref(), Some("a b"));
        assert_eq!(parse(""), None);
    }

    #[test]
    fn an_id_is_kept() {
        let state = std::env::temp_dir().join(format!("renderer-id-{}", std::process::id()));
        let first = id(&state);
        assert!(is_uuid(&first));
        assert_eq!(id(&state), first);
        fs::remove_dir_all(&state).unwrap();
    }

    #[test]
    fn only_local_addresses_are_local() {
        for (address, local) in [
            ("192.168.1.2", true),
            ("10.0.0.1", true),
            ("169.254.1.1", true),
            ("fe80::1", true),
            ("fd00::1", true),
            ("::ffff:192.168.1.2", true),
            ("8.8.8.8", false),
            ("2001:db8::1", false),
        ] {
            assert_eq!(is_local(address.parse().unwrap()), local, "{address}");
        }
    }
}
