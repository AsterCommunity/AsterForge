//! Request authority checks shared by the two HTTP stacks.

use std::net::Ipv6Addr;

use http::Version;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct InvalidHost;

/// RFC 9112 §3.2 applies even if the target will supply the origin (§3.2.2). A non-text
/// field is present but invalid, not a missing field that another source may replace.
pub(super) fn request_host<'h>(
    version: Version,
    target_scheme: Option<&str>,
    authority: Option<&'h str>,
    mut fields: impl Iterator<Item = Option<&'h str>>,
) -> Result<Option<&'h str>, InvalidHost> {
    let host = match fields.next() {
        Some(Some(value)) if fields.next().is_none() => Some(value),
        None if version != Version::HTTP_11 => None,
        _ => return Err(InvalidHost),
    };
    let Some(selected) = authority.or(host) else {
        return if matches!(version, Version::HTTP_09 | Version::HTTP_10) {
            Ok(None)
        } else {
            Err(InvalidHost)
        };
    };
    let target = parse_authority(selected)?;
    if let (Some(_), Some(field)) = (authority, host)
        && field != selected
    {
        let other = parse_authority(field)?;
        // HTTP/2 compares entities after normalization (RFC 9113 §8.3.1); HTTP/3 requires
        // the same value (RFC 9114 §4.3.1). The target scheme is only for this comparison.
        if version == Version::HTTP_3
            || (version == Version::HTTP_2 && !same_authority(target, other, target_scheme))
        {
            return Err(InvalidHost);
        }
    }
    // An empty port denotes the default, just like an omitted port (RFC 9110 §4.2).
    Ok(Some(selected.strip_suffix(':').unwrap_or(selected)))
}

/// `Host = uri-host [ ":" port ]` (RFC 9110 §7.2, RFC 3986 §§3.2.2–3.2.3). Borrow the
/// framework's target or field: `http::uri::Authority::try_from(&str)` copies, accepts
/// userinfo and does not check the port digits or the contents of an IP literal.
fn parse_authority(value: &str) -> Result<(&str, &str), InvalidHost> {
    let (name, port) = if value.ends_with(']') {
        (value, "")
    } else {
        value.rsplit_once(':').unwrap_or((value, ""))
    };
    // The grammar is *DIGIT, not the range of a local TCP socket.
    if name.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return Err(InvalidHost);
    }
    if let Some(literal) = name.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        if literal.parse::<Ipv6Addr>().is_err() && !ipv_future(literal) {
            return Err(InvalidHost);
        }
    } else {
        let mut bytes = name.bytes();
        while let Some(byte) = bytes.next() {
            if byte == b'%' {
                if !bytes.next().is_some_and(|b| b.is_ascii_hexdigit())
                    || !bytes.next().is_some_and(|b| b.is_ascii_hexdigit())
                {
                    return Err(InvalidHost);
                }
            } else if !name_byte(byte) {
                return Err(InvalidHost);
            }
        }
    }
    Ok((name, port))
}

/// Unreserved characters and sub-delimiters, not just DNS label characters.
fn name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=".contains(&byte)
}

fn ipv_future(literal: &str) -> bool {
    let Some((version, address)) = literal
        .strip_prefix(['v', 'V'])
        .and_then(|s| s.split_once('.'))
    else {
        return false;
    };
    !version.is_empty()
        && version.bytes().all(|b| b.is_ascii_hexdigit())
        && !address.is_empty()
        && address.bytes().all(|b| name_byte(b) || b == b':')
}

fn effective_port<'a>(port: &'a str, scheme: Option<&str>) -> &'a str {
    if port.is_empty() {
        return match scheme {
            Some("http") => "80",
            Some("https") => "443",
            _ => "",
        };
    }
    match port.trim_start_matches('0') {
        "" => "0",
        digits => digits,
    }
}

fn same_authority(
    (a, a_port): (&str, &str),
    (b, b_port): (&str, &str),
    scheme: Option<&str>,
) -> bool {
    let ip = |name: &str| {
        name.strip_prefix('[')?
            .strip_suffix(']')?
            .parse::<Ipv6Addr>()
            .ok()
    };
    effective_port(a_port, scheme) == effective_port(b_port, scheme)
        && (a.eq_ignore_ascii_case(b) || ip(a).is_some_and(|address| Some(address) == ip(b)))
}

#[cfg(test)]
mod tests;
