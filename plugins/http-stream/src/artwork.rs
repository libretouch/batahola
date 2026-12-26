//! Addresses of covers and logos.
//!
//! Batahola only passes them on; whoever shows them fetches them. Built
//! without the `artwork` feature, this plugin does not ask for them either.

/// Whether this build reports pictures.
pub const ENABLED: bool = batahola_ipc::metadata::ARTWORK;

/// `address`, if it is one to report.
pub fn address(address: Option<String>) -> Option<String> {
    address.filter(|address| {
        ENABLED && (address.starts_with("http://") || address.starts_with("https://"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_web_addresses_are_reported_and_only_with_the_feature() {
        for (url, web) in [
            ("http://a/b.png", true),
            ("https://a/b.png", true),
            ("file:///b.png", false),
            ("b.png", false),
        ] {
            let expected = (web && ENABLED).then(|| url.to_owned());
            assert_eq!(address(Some(url.to_owned())), expected);
        }
        assert_eq!(address(None), None);
    }
}
