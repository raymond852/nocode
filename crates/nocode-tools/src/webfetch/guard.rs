//! WebFetch 的 URL 校验与出站保护。对应原 `webfetch-url.ts`、`webfetch-egress-guard.ts`
//! 和 `contracts` 的 public egress 判定。
//!
//! 形态层只看 URL 字面量；真实请求前还会做一次 DNS 解析，短名、私网域名和解析到
//! 环回/内网地址的域名都在这里拦住。解析结果会交给 reqwest 钉住，避免二次解析
//! 把请求带到另一个地址（TOCTOU）。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use url::{Host, Url};

pub const MAX_WEBFETCH_URL_CHARS: usize = 2_000;
/// DNS 预解析的上限；解析慢时直接拒绝，不把请求拖到超时。
const MAX_DNS_LOOKUP: Duration = Duration::from_secs(5);

/// 校验并规范化模型给的 URL：拒绝凭据与非 http(s)，http 升级成 https。
pub fn normalize_webfetch_url(value: &str) -> Result<Url, String> {
    if value.encode_utf16().count() > MAX_WEBFETCH_URL_CHARS {
        return Err("URL is too long".to_string());
    }
    let mut url = Url::parse(value.trim()).map_err(|_| format!("Invalid URL: {value}"))?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err("WebFetch only supports http and https URLs".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("WebFetch URLs must not include credentials".to_string());
    }
    if url.scheme() == "http" {
        url.set_scheme("https")
            .map_err(|_| format!("Invalid URL: {value}"))?;
    }
    match blocked_host_reason(&url) {
        Some(message) => Err(message),
        None => Ok(url),
    }
}

/// 形态层过滤：本地名、非公网 IP 字面量、单段主机名。
fn blocked_host_reason(url: &Url) -> Option<String> {
    let hostname = normalized_hostname(url);
    if hostname.is_empty() {
        return Some("URL must include a hostname".to_string());
    }
    // IP 字面量留给出站保护逐次判定
    if literal_ip(url).is_some() {
        return None;
    }
    if hostname == "localhost" || hostname.ends_with(".localhost") || hostname.ends_with(".local") {
        return Some("WebFetch requires a public hostname".to_string());
    }
    if hostname.split('.').count() < 2 {
        return Some("Invalid URL".to_string());
    }
    None
}

fn normalized_hostname(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default().trim().to_lowercase();
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(&host);
    host.strip_suffix('.').unwrap_or(host).to_string()
}

fn literal_ip(url: &Url) -> Option<IpAddr> {
    match url.host()? {
        Host::Ipv4(ip) => Some(IpAddr::V4(ip)),
        Host::Ipv6(ip) => Some(IpAddr::V6(ip)),
        Host::Domain(_) => None,
    }
}

/// 每次真实 GET 之前的字面量检查，重定向后也要过一次。
pub fn assert_literal_egress(url: &Url) -> Result<(), String> {
    let hostname = normalized_hostname(url);
    if hostname == "localhost" || hostname.ends_with(".localhost") {
        return Err("WebFetch cannot access private or local hostnames".to_string());
    }
    match literal_ip(url) {
        Some(ip) if !is_public_ip(ip) => {
            Err("WebFetch cannot access private or local IP addresses".to_string())
        }
        _ => Ok(()),
    }
}

/// 解析主机并确认所有地址都是公网地址；返回解析结果供 reqwest 钉住。
/// 字面量 IP 直接返回自身（形态检查已经拦过非公网地址）。
pub async fn resolve_public_egress(url: &Url) -> Result<Vec<SocketAddr>, String> {
    let port = url
        .port_or_known_default()
        .ok_or_else(|| "URL must include a port".to_string())?;
    if let Some(ip) = literal_ip(url) {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let hostname = normalized_hostname(url);
    let lookup = tokio::time::timeout(
        MAX_DNS_LOOKUP,
        tokio::net::lookup_host((hostname.as_str(), port)),
    )
    .await
    .map_err(|_| "WebFetch DNS lookup timed out".to_string())?
    .map_err(|error| format!("WebFetch DNS lookup failed: {error}"))?;
    let addresses: Vec<SocketAddr> = lookup.collect();
    if addresses.is_empty() {
        return Err("WebFetch host did not resolve to any address".to_string());
    }
    for address in &addresses {
        if !is_public_ip(address.ip()) {
            return Err(format!(
                "WebFetch cannot access private or local addresses ({})",
                address.ip()
            ));
        }
    }
    Ok(addresses)
}

/// 纯函数：一组地址是否全是公网地址。给单测用。
#[cfg(test)]
fn addresses_are_public(addresses: &[SocketAddr]) -> bool {
    !addresses.is_empty() && addresses.iter().all(|address| is_public_ip(address.ip()))
}

/// 同协议、同端口、主机只差 `www.`，且目标不带凭据、不是非公网主机时才跟随重定向。
pub fn is_permitted_redirect(from: &Url, to: &Url) -> bool {
    if !to.username().is_empty() || to.password().is_some() {
        return false;
    }
    if blocked_host_reason(to).is_some() {
        return false;
    }
    if from.scheme() != to.scheme() || from.port_or_known_default() != to.port_or_known_default() {
        return false;
    }
    strip_www(&normalized_hostname(from)) == strip_www(&normalized_hostname(to))
}

fn strip_www(hostname: &str) -> &str {
    hostname.strip_prefix("www.").unwrap_or(hostname)
}

/// 去掉凭据后的 URL 文本，给模型看的重定向信息不带口令。
pub fn redact_url_credentials(url: &Url) -> String {
    let mut clone = url.clone();
    let _ = clone.set_username("");
    let _ = clone.set_password(None);
    clone.to_string()
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => match unwrap_ipv6_carrier(v6) {
            Some(v4) => is_public_ipv4(v4),
            None => is_public_ipv6(v6),
        },
    }
}

/// IPv4 映射地址和 NAT64 众所周知前缀都把 IPv4 编进 IPv6，先还原再判定。
fn unwrap_ipv6_carrier(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return Some(mapped);
    }
    let octets = ip.octets();
    let nat64 = [0x00, 0x64, 0xff, 0x9b, 0, 0, 0, 0, 0, 0, 0, 0];
    (octets[..12] == nat64).then(|| Ipv4Addr::new(octets[12], octets[13], octets[14], octets[15]))
}

fn in_v4_network(ip: Ipv4Addr, network: [u8; 4], prefix: u32) -> bool {
    let mask = u32::MAX.checked_shl(32 - prefix).unwrap_or(0);
    u32::from(ip) & mask == u32::from(Ipv4Addr::from(network)) & mask
}

/// 与 ipaddr.js 的 `range() === "unicast"` 同范围，并额外排除 198.18.0.0/15。
fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    const NON_PUBLIC: &[([u8; 4], u32)] = &[
        ([0, 0, 0, 0], 8),
        ([10, 0, 0, 0], 8),
        ([100, 64, 0, 0], 10),
        ([127, 0, 0, 0], 8),
        ([169, 254, 0, 0], 16),
        ([172, 16, 0, 0], 12),
        ([192, 0, 0, 0], 24),
        ([192, 0, 2, 0], 24),
        ([192, 88, 99, 0], 24),
        ([192, 168, 0, 0], 16),
        ([198, 18, 0, 0], 15),
        ([198, 51, 100, 0], 24),
        ([203, 0, 113, 0], 24),
        ([224, 0, 0, 0], 4),
        ([240, 0, 0, 0], 4),
    ];
    !NON_PUBLIC
        .iter()
        .any(|(network, prefix)| in_v4_network(ip, *network, *prefix))
}

fn in_v6_network(ip: Ipv6Addr, network: [u16; 8], prefix: u32) -> bool {
    let mask = u128::MAX.checked_shl(128 - prefix).unwrap_or(0);
    u128::from(ip) & mask == u128::from(Ipv6Addr::from(network)) & mask
}

/// 只把全球单播（2000::/3）视作公网，再排除其中的特殊用途段。
fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    const SPECIAL: &[([u16; 8], u32)] = &[
        ([0x0064, 0xff9b, 0x0001, 0, 0, 0, 0, 0], 48),
        ([0x0100, 0, 0, 0, 0, 0, 0, 0], 64),
        ([0x2001, 0x0002, 0, 0, 0, 0, 0, 0], 48),
        ([0x2001, 0x0010, 0, 0, 0, 0, 0, 0], 28),
        ([0x2001, 0x0020, 0, 0, 0, 0, 0, 0], 28),
        ([0x2001, 0x0db8, 0, 0, 0, 0, 0, 0], 32),
        ([0x2002, 0, 0, 0, 0, 0, 0, 0], 16),
        ([0x2001, 0, 0, 0, 0, 0, 0, 0], 32),
    ];
    if !in_v6_network(ip, [0x2000, 0, 0, 0, 0, 0, 0, 0], 3) {
        return false;
    }
    !SPECIAL
        .iter()
        .any(|(network, prefix)| in_v6_network(ip, *network, *prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(value: &str) -> Url {
        Url::parse(value).unwrap()
    }

    #[test]
    fn http_is_upgraded_and_https_stays() {
        assert_eq!(
            normalize_webfetch_url("http://example.com/a")
                .unwrap()
                .as_str(),
            "https://example.com/a"
        );
        assert_eq!(
            normalize_webfetch_url(" https://example.com ")
                .unwrap()
                .as_str(),
            "https://example.com/"
        );
    }

    #[test]
    fn invalid_forms_get_the_original_messages() {
        assert_eq!(
            normalize_webfetch_url("nonsense").unwrap_err(),
            "Invalid URL: nonsense"
        );
        assert_eq!(
            normalize_webfetch_url("ftp://example.com").unwrap_err(),
            "WebFetch only supports http and https URLs"
        );
        assert_eq!(
            normalize_webfetch_url("https://u:p@example.com").unwrap_err(),
            "WebFetch URLs must not include credentials"
        );
        let long = format!("https://example.com/{}", "a".repeat(2_000));
        assert_eq!(
            normalize_webfetch_url(&long).unwrap_err(),
            "URL is too long"
        );
    }

    #[test]
    fn local_and_single_label_hosts_are_rejected() {
        for host in ["localhost", "foo.localhost", "printer.local", "LOCALHOST"] {
            assert_eq!(
                normalize_webfetch_url(&format!("https://{host}/")).unwrap_err(),
                "WebFetch requires a public hostname",
                "{host}"
            );
        }
        assert_eq!(
            normalize_webfetch_url("https://intranet/").unwrap_err(),
            "Invalid URL"
        );
    }

    #[test]
    fn private_literals_are_blocked_at_egress() {
        for value in [
            "https://127.0.0.1/",
            "https://10.1.2.3/",
            "https://172.16.0.1/",
            "https://192.168.1.1/",
            "https://169.254.169.254/latest/meta-data",
            "https://100.64.0.1/",
            "https://198.18.0.1/",
            "https://198.19.255.255/",
            "https://0.0.0.0/",
            "https://224.0.0.1/",
            "https://255.255.255.255/",
            "https://[::1]/",
            "https://[fe80::1]/",
            "https://[fc00::1]/",
            "https://[::ffff:127.0.0.1]/",
            "https://[::ffff:10.0.0.1]/",
            "https://[64:ff9b::a00:1]/",
            "https://[64:ff9b::7f00:1]/",
            "https://[64:ff9b:1::1]/",
            "https://[2001:db8::1]/",
        ] {
            let url = normalize_webfetch_url(value).unwrap_or_else(|e| panic!("{value}: {e}"));
            assert_eq!(
                assert_literal_egress(&url).unwrap_err(),
                "WebFetch cannot access private or local IP addresses",
                "{value}"
            );
        }
    }

    #[test]
    fn decimal_and_hex_ipv4_forms_are_normalized_before_the_check() {
        // URL 解析器把这些写法统一成点分形式
        for value in [
            "https://2130706433/",
            "https://0x7f.0.0.1/",
            "https://127.1/",
        ] {
            let url = normalize_webfetch_url(value).unwrap_or_else(|e| panic!("{value}: {e}"));
            assert!(assert_literal_egress(&url).is_err(), "{value}");
        }
    }

    #[test]
    fn public_addresses_pass() {
        for value in [
            "https://example.com/",
            "https://8.8.8.8/",
            "https://[2606:4700:4700::1111]/",
            "https://[::ffff:8.8.8.8]/",
            "https://[64:ff9b::808:808]/",
        ] {
            let url = normalize_webfetch_url(value).unwrap();
            assert!(assert_literal_egress(&url).is_ok(), "{value}");
        }
    }

    #[test]
    fn redirects_stay_on_the_same_host_modulo_www() {
        let from = parsed("https://example.com/a");
        assert!(is_permitted_redirect(
            &from,
            &parsed("https://www.example.com/b")
        ));
        assert!(is_permitted_redirect(
            &parsed("https://www.example.com/"),
            &parsed("https://example.com/")
        ));
        assert!(!is_permitted_redirect(&from, &parsed("https://other.com/")));
        assert!(!is_permitted_redirect(
            &from,
            &parsed("http://example.com/")
        ));
        assert!(!is_permitted_redirect(
            &from,
            &parsed("https://example.com:8443/")
        ));
        assert!(!is_permitted_redirect(
            &from,
            &parsed("https://u:p@example.com/")
        ));
        assert!(!is_permitted_redirect(
            &from,
            &parsed("https://sub.example.com/")
        ));
    }

    #[test]
    fn credentials_are_redacted_from_display() {
        assert_eq!(
            redact_url_credentials(&parsed("https://u:p@example.com/a")),
            "https://example.com/a"
        );
    }

    #[test]
    fn only_public_resolved_addresses_pass() {
        let public: SocketAddr = "93.184.216.34:443".parse().unwrap();
        let loopback: SocketAddr = "127.0.0.1:443".parse().unwrap();
        let private: SocketAddr = "10.1.2.3:443".parse().unwrap();
        let ipv6_loopback: SocketAddr = "[::1]:443".parse().unwrap();
        assert!(addresses_are_public(&[public]));
        assert!(!addresses_are_public(&[public, loopback]));
        assert!(!addresses_are_public(&[private]));
        assert!(!addresses_are_public(&[ipv6_loopback]));
        assert!(!addresses_are_public(&[]));
    }
}
