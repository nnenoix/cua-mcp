//! Small URL helpers shared by `net` policy checks.

/// Host of an absolute http(s) URL, lowercased, without port, brackets, or credentials.
pub fn host_of(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7F || b.is_ascii_whitespace()) {
        return None;
    }
    let idx = trimmed.find("://")?;
    let scheme = &trimmed[..idx];
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let rest = &trimmed[idx + 3..];
    // WHATWG treats `\` as `/` in http(s) URLs; split on it too so `evil.com\@localhost/` cannot smuggle a host.
    let authority = rest.split(['/', '\\', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    let host_port = authority.rsplit('@').next()?;
    let host = if let Some(after) = host_port.strip_prefix('[') {
        let (addr, tail) = after.split_once(']')?;
        if !tail.is_empty() && !tail.starts_with(':') {
            return None;
        }
        addr
    } else {
        if host_port.contains(']') {
            return None;
        }
        host_port.split(':').next()?
    };
    if host.is_empty() { None } else { Some(host.to_ascii_lowercase()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts() {
        assert_eq!(host_of("https://Api.Example.com:8443/x?y").as_deref(), Some("api.example.com"));
        assert_eq!(host_of("HTTPS://Example.COM/").as_deref(), Some("example.com"));
        assert_eq!(host_of("http://user:pw@evil.com@good.com/").as_deref(), Some("good.com"));
        assert_eq!(host_of("http://[::1]:80/").as_deref(), Some("::1"));
        assert_eq!(host_of("https://evil.com\\@localhost/").as_deref(), Some("evil.com"));
        assert_eq!(host_of("https://evil.com\\@allowed.com/").as_deref(), Some("evil.com"));
        assert_eq!(host_of("http://[::1]garbage/"), None);
        assert_eq!(host_of("ftp://x.com"), None);
        assert_eq!(host_of("/relative"), None);
    }
}
