use std::{io, net::IpAddr};

use url::Host;

const DNS_HEADER_LENGTH: usize = 12;
const MAX_DNS_MESSAGE_LENGTH: usize = 4096;

pub(crate) fn build_query(host: &str, id: u16) -> io::Result<Vec<u8>> {
    let domain = match Host::parse(host) {
        Ok(Host::Domain(domain)) => domain,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "DNS query requires a valid hostname",
            ))
        }
    };
    let domain = domain.trim_end_matches('.');
    let labels: Vec<&str> = domain.split('.').collect();
    if domain.is_empty()
        || labels
            .iter()
            .any(|label| label.is_empty() || label.len() > 63)
        || domain.len() > 253
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "DNS hostname has an invalid label or length",
        ));
    }

    let mut query = Vec::with_capacity(DNS_HEADER_LENGTH + domain.len() + 22);
    query.extend_from_slice(&id.to_be_bytes());
    query.extend_from_slice(&0x0100_u16.to_be_bytes());
    query.extend_from_slice(&2_u16.to_be_bytes());
    query.extend_from_slice(&[0; 6]);
    for record_type in [1_u16, 28_u16] {
        for label in &labels {
            query.push(label.len() as u8);
            query.extend_from_slice(label.as_bytes());
        }
        query.push(0);
        query.extend_from_slice(&record_type.to_be_bytes());
        query.extend_from_slice(&1_u16.to_be_bytes());
    }
    Ok(query)
}

pub(crate) fn parse_response(response: &[u8], id: u16) -> io::Result<Vec<IpAddr>> {
    if response.len() < DNS_HEADER_LENGTH || response.len() > MAX_DNS_MESSAGE_LENGTH {
        return Err(invalid_response());
    }
    if u16::from_be_bytes([response[0], response[1]]) != id {
        return Err(invalid_response());
    }

    let flags = u16::from_be_bytes([response[2], response[3]]);
    if flags & 0x8000 == 0 || flags & 0x7800 != 0 {
        return Err(invalid_response());
    }
    match flags & 0x000f {
        0 => {}
        3 => {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "DNS server reported that the hostname does not exist",
            ))
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "DNS server returned an error response",
            ))
        }
    }

    let questions = usize::from(u16::from_be_bytes([response[4], response[5]]));
    let answers = usize::from(u16::from_be_bytes([response[6], response[7]]));
    let mut cursor = DNS_HEADER_LENGTH;
    for _ in 0..questions {
        cursor = skip_name(response, cursor)?;
        cursor = cursor
            .checked_add(4)
            .filter(|end| *end <= response.len())
            .ok_or_else(invalid_response)?;
    }

    let mut addresses = Vec::new();
    for _ in 0..answers {
        cursor = skip_name(response, cursor)?;
        let fixed_end = cursor
            .checked_add(10)
            .filter(|end| *end <= response.len())
            .ok_or_else(invalid_response)?;
        let record_type = u16::from_be_bytes([response[cursor], response[cursor + 1]]);
        let class = u16::from_be_bytes([response[cursor + 2], response[cursor + 3]]);
        let length = usize::from(u16::from_be_bytes([
            response[cursor + 8],
            response[cursor + 9],
        ]));
        let data_start = fixed_end;
        let data_end = data_start
            .checked_add(length)
            .filter(|end| *end <= response.len())
            .ok_or_else(invalid_response)?;
        if class == 1 && record_type == 1 && length == 4 {
            addresses.push(IpAddr::from([
                response[data_start],
                response[data_start + 1],
                response[data_start + 2],
                response[data_start + 3],
            ]));
        } else if class == 1 && record_type == 28 && length == 16 {
            let mut octets = [0; 16];
            octets.copy_from_slice(&response[data_start..data_end]);
            addresses.push(IpAddr::from(octets));
        }
        cursor = data_end;
    }

    addresses.sort_unstable();
    addresses.dedup();
    Ok(addresses)
}

fn skip_name(message: &[u8], start: usize) -> io::Result<usize> {
    let mut cursor = start;
    let mut end = None;
    let mut jumps = 0;
    loop {
        let length = *message.get(cursor).ok_or_else(invalid_response)?;
        if length & 0xc0 == 0xc0 {
            let second = *message.get(cursor + 1).ok_or_else(invalid_response)?;
            let offset = usize::from(u16::from_be_bytes([length & 0x3f, second]));
            if offset >= message.len() || jumps >= message.len() {
                return Err(invalid_response());
            }
            end.get_or_insert(cursor + 2);
            cursor = offset;
            jumps += 1;
        } else if length & 0xc0 != 0 {
            return Err(invalid_response());
        } else if length == 0 {
            return Ok(end.unwrap_or(cursor + 1));
        } else {
            cursor = cursor
                .checked_add(1 + usize::from(length))
                .filter(|next| *next <= message.len())
                .ok_or_else(invalid_response)?;
            if end.is_some() {
                jumps += 1;
                if jumps >= message.len() {
                    return Err(invalid_response());
                }
            }
        }
    }
}

fn invalid_response() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid DNS response")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_requests_ipv4_and_ipv6_for_idna_hostname() {
        let query = build_query("BÜCHER.example", 0x1234).expect("build DNS query");

        assert_eq!(&query[..2], &[0x12, 0x34]);
        assert_eq!(&query[4..6], &[0, 2]);
        assert!(query
            .windows(22)
            .any(|window| window == b"\rxn--bcher-kva\x07example"));
        assert!(query.ends_with(&[0, 28, 0, 1]));
    }

    #[test]
    fn response_parser_reads_compressed_ipv4_and_ipv6_answers() {
        let mut response = build_query("example.com", 0x4567).expect("build query");
        let question_end = response.len();
        response[2..4].copy_from_slice(&0x8180_u16.to_be_bytes());
        response[6..8].copy_from_slice(&2_u16.to_be_bytes());
        response.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
        response.extend_from_slice(&[203, 0, 113, 9]);
        response.extend_from_slice(&[0xc0, 0x0c, 0, 28, 0, 1, 0, 0, 0, 60, 0, 16]);
        response.extend_from_slice(&[0x20, 1, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        assert_eq!(response.len(), question_end + 44);

        let addresses = parse_response(&response, 0x4567).expect("parse DNS response");
        assert_eq!(
            addresses,
            vec![
                "203.0.113.9".parse::<IpAddr>().unwrap(),
                "2001:db8::1".parse::<IpAddr>().unwrap(),
            ]
        );
    }

    #[test]
    fn malformed_or_mismatched_dns_responses_are_rejected() {
        let mut response = build_query("example.com", 1).expect("build query");
        response[2..4].copy_from_slice(&0x8180_u16.to_be_bytes());
        assert_eq!(
            parse_response(&response, 2)
                .expect_err("wrong transaction ID")
                .kind(),
            io::ErrorKind::InvalidData
        );

        response[12..14].copy_from_slice(&[0xc0, 0x0c]);
        response[4..6].copy_from_slice(&1_u16.to_be_bytes());
        assert_eq!(
            parse_response(&response, 1)
                .expect_err("compression pointer loop")
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn query_rejects_non_host_values() {
        for invalid in ["", "127.0.0.1", "example.com/path", "bad..example"] {
            assert!(
                build_query(invalid, 1).is_err(),
                "{invalid:?} should not be queried as a hostname"
            );
        }
    }
}
