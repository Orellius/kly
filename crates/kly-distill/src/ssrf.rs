use anyhow::{bail, Context, Result};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use url::Url;

pub fn validate_ip(ip: IpAddr, allow_localhost: bool) -> Result<()> {
    match ip {
        IpAddr::V4(v4) => validate_ipv4(v4, allow_localhost),
        IpAddr::V6(v6) => validate_ipv6(v6, allow_localhost),
    }
}

fn validate_ipv4(ip: Ipv4Addr, allow_localhost: bool) -> Result<()> {
    let o = ip.octets();
    if ip.is_loopback() {
        if allow_localhost {
            return Ok(());
        }
        bail!("SSRF blocked: loopback IP {ip}");
    }
    // 0.0.0.0/8 (unspecified / current network)
    if o[0] == 0 {
        bail!("SSRF blocked: unspecified IP {ip}");
    }
    // 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16
    if ip.is_private() {
        bail!("SSRF blocked: private IP {ip}");
    }
    // 169.254.0.0/16 (link-local & cloud metadata 169.254.169.254)
    if ip.is_link_local() {
        bail!("SSRF blocked: link-local/metadata IP {ip}");
    }
    // 100.64.0.0/10 (CGNAT)
    if o[0] == 100 && (64..=127).contains(&o[1]) {
        bail!("SSRF blocked: CGNAT IP {ip}");
    }
    if ip.is_broadcast() || ip.is_multicast() || ip.is_documentation() {
        bail!("SSRF blocked: non-global IP {ip}");
    }
    Ok(())
}

fn validate_ipv6(ip: Ipv6Addr, allow_localhost: bool) -> Result<()> {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return validate_ipv4(v4, allow_localhost);
    }
    if ip.is_loopback() {
        if allow_localhost {
            return Ok(());
        }
        bail!("SSRF blocked: IPv6 loopback {ip}");
    }
    if ip.is_unspecified() || ip.is_multicast() {
        bail!("SSRF blocked: non-global IPv6 {ip}");
    }
    let segs = ip.segments();
    // fe80::/10 link-local
    if (segs[0] & 0xffc0) == 0xfe80 {
        bail!("SSRF blocked: IPv6 link-local {ip}");
    }
    // fc00::/7 unique local
    if (segs[0] & 0xfe00) == 0xfc00 {
        bail!("SSRF blocked: IPv6 ULA {ip}");
    }
    Ok(())
}

/// Validate URL scheme, hostname, and resolved DNS IP addresses before connecting.
pub async fn validate_url_and_resolve(url: &Url, allow_localhost: bool) -> Result<Vec<SocketAddr>> {
    match url.scheme() {
        "http" | "https" => {}
        other => bail!("SSRF blocked: disallowed scheme '{other}'"),
    }

    let host = url
        .host_str()
        .context("URL missing host")?
        .to_ascii_lowercase();

    let is_local_name = host == "localhost" || host == "127.0.0.1" || host == "::1" || host == "[::1]";
    if (host.ends_with(".local") || host.ends_with(".internal") || host == "metadata.google.internal")
        && !(allow_localhost && is_local_name)
    {
        bail!("SSRF blocked: internal host '{host}'");
    }

    let port = url.port_or_known_default().unwrap_or(80);
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
        .await
        .with_context(|| format!("DNS lookup failed for '{host}'"))?
        .collect();

    if addrs.is_empty() {
        bail!("DNS returned zero addresses for '{host}'");
    }

    for addr in &addrs {
        validate_ip(addr.ip(), allow_localhost)?;
    }

    Ok(addrs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_metadata_private_and_cgnat() {
        assert!(validate_ip("169.254.169.254".parse().unwrap(), true).is_err());
        assert!(validate_ip("10.0.0.1".parse().unwrap(), true).is_err());
        assert!(validate_ip("172.16.5.1".parse().unwrap(), true).is_err());
        assert!(validate_ip("192.168.1.1".parse().unwrap(), true).is_err());
        assert!(validate_ip("100.64.0.1".parse().unwrap(), true).is_err());
        assert!(validate_ip("::ffff:169.254.169.254".parse().unwrap(), true).is_err());
        assert!(validate_ip("127.0.0.1".parse().unwrap(), false).is_err());
        assert!(validate_ip("127.0.0.1".parse().unwrap(), true).is_ok());
        assert!(validate_ip("1.1.1.1".parse().unwrap(), false).is_ok());
    }
}
