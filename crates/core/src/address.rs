//! Addresses as people write them.

/// Splits an optional `:port` off; IPv6 addresses need brackets to carry one.
pub fn split_port(host: &str) -> (String, Option<u16>) {
    if let Some((name, port)) = host.rsplit_once(':')
        && (!name.contains(':') || name.ends_with(']'))
        && let Ok(port) = port.parse()
    {
        return (name.trim_matches(['[', ']']).to_owned(), Some(port));
    }
    (host.trim_matches(['[', ']']).to_owned(), None)
}

pub fn join_port(host: &str, port: Option<u16>) -> String {
    match port {
        Some(port) if host.contains(':') => format!("[{host}]:{port}"),
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_with_optional_port() {
        for (input, host, port) in [
            ("10.0.0.1", "10.0.0.1", None),
            ("dvr.lan:8000", "dvr.lan", Some(8000)),
            ("fe80::1", "fe80::1", None),
            ("[fe80::1]:8000", "fe80::1", Some(8000)),
        ] {
            assert_eq!(split_port(input), (host.to_owned(), port));
            assert_eq!(join_port(host, port), input);
        }
    }
}
