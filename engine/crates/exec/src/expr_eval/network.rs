use super::*;
use std::net::IpAddr;

pub(super) fn address(name: &str, args: &[ArrayRef], rows: usize) -> Result<ArrayRef> {
    check_arity(name, args, 1)?;
    if args[0].data_type() == &DataType::Null {
        return Ok(arrow::array::new_null_array(&DataType::Utf8, rows));
    }
    let mut out = arrow::array::StringBuilder::new();
    for row in 0..rows {
        let Some(text) = text_value(&args[0], row)? else {
            out.append_null();
            continue;
        };
        out.append_option(parse_address(name, text)?.map(|ip| ip.to_canonical().to_string()));
    }
    Ok(Arc::new(out.finish()))
}

fn parse_address(kind: &str, text: &str) -> Result<Option<IpAddr>> {
    match text.parse::<IpAddr>() {
        Ok(ip) => Ok(Some(ip)),
        Err(_) if kind == "KAVEON_TRY_CAST_IP" => Ok(None),
        Err(_) if kind == "IPADDRESS_LITERAL" => Err(KaveonError::InvalidLiteral(
            "invalid IPADDRESS literal".into(),
        )),
        Err(_) => Err(KaveonError::InvalidCastArgument(
            "invalid IP address".into(),
        )),
    }
}

fn bits(ip: IpAddr) -> u128 {
    match ip {
        IpAddr::V4(v) => v.to_ipv6_mapped().to_bits(),
        IpAddr::V6(v) => v.to_bits(),
    }
}

#[derive(Clone, Copy)]
struct Prefix {
    network: u128,
    mask: u128,
}

impl Prefix {
    fn parse(text: &str) -> Result<Self> {
        let invalid = || KaveonError::InvalidFunctionArgument("invalid CIDR".into());
        let (addr, width) = text.split_once('/').ok_or_else(invalid)?;
        let addr = addr.parse::<IpAddr>().map_err(|_| invalid())?;
        let width = width.parse::<u32>().map_err(|_| invalid())?;
        // IPv4 occupies the mapped ::ffff:0:0/96 block, even for /0.
        let keep = match addr {
            IpAddr::V4(_) if width <= 32 => 96 + width,
            IpAddr::V6(_) if width <= 128 => width,
            _ => return Err(invalid()),
        };
        let mask = u128::MAX.checked_shl(128 - keep).unwrap_or(0);
        let base = bits(addr);
        if addr.is_ipv4() && base & !mask != 0 {
            return Err(invalid());
        }
        Ok(Self {
            network: base & mask,
            mask,
        })
    }
    fn includes(self, ip: IpAddr) -> bool {
        bits(ip) & self.mask == self.network
    }
}

pub(super) fn contains(args: &[ArrayRef], rows: usize) -> Result<ArrayRef> {
    check_arity("CONTAINS", args, 2)?;
    evaluate_membership(&args[0], &args[1], "KAVEON_CAST_IP", rows)
}

pub(super) fn evaluate_membership(
    networks: &ArrayRef,
    addresses: &ArrayRef,
    kind: &str,
    rows: usize,
) -> Result<ArrayRef> {
    if addresses.data_type() == &DataType::Null {
        return Ok(arrow::array::new_null_array(&DataType::Boolean, rows));
    }
    let mut out = arrow::array::BooleanBuilder::with_capacity(rows);
    let mut cached = None;
    for row in 0..rows {
        let Some(text) = text_value(addresses, row)? else {
            out.append_null();
            continue;
        };
        // Keep cast errors observable even for a NULL prefix.
        let Some(addr) = parse_address(kind, text)? else {
            out.append_null();
            continue;
        };
        if networks.data_type() == &DataType::Null {
            out.append_null();
            continue;
        }
        let Some(network) = text_value(networks, row)? else {
            out.append_null();
            continue;
        };
        let prefix = match cached {
            Some((prev, prefix)) if prev == network => prefix,
            _ => {
                let p = Prefix::parse(network)?;
                cached = Some((network, p));
                p
            }
        };
        out.append_value(prefix.includes(addr));
    }
    Ok(Arc::new(out.finish()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_prefix_includes_both_ends_and_excludes_the_next_block() {
        for address in ["192.0.2.157", "2001:db8:abcf::1"] {
            let ip = address.parse::<IpAddr>().unwrap();
            let max = if ip.is_ipv4() { 32 } else { 128 };
            for width in 0..=max {
                let last = u128::MAX.checked_shr(128 - max + width).unwrap_or(0);
                let base = bits(ip) & !last;
                let addr = |n| IpAddr::V6(std::net::Ipv6Addr::from_bits(n)).to_canonical();
                let net = Prefix::parse(&format!("{}/{width}", addr(base))).unwrap();
                assert!(net.includes(ip));
                assert!(net.includes(addr(base)));
                assert!(net.includes(addr(base | last)));
                if width > 0 {
                    assert!(!net.includes(addr(base ^ (last + 1))));
                }
            }
        }
    }

    #[test]
    fn invalid_networks_return_argument_errors() {
        for text in [
            "10.0.0.1/8",
            "192.0.2.0",
            "::/129",
            "::/",
            "::/2/3",
            "::/-1",
            "::/x",
        ] {
            assert!(matches!(
                Prefix::parse(text),
                Err(KaveonError::InvalidFunctionArgument(_))
            ));
        }
    }

    #[test]
    fn fused_membership_preserves_cast_semantics() {
        let nets: ArrayRef = Arc::new(arrow::array::StringArray::from(vec![
            "10.0.0.0/8",
            "10.0.0.0/8",
            "::1/128",
            "::/0",
            "::/0",
        ]));
        let ips: ArrayRef = Arc::new(arrow::array::StringArray::from(vec![
            Some("::ffff:10.0.0.1"),
            Some("11.0.0.1"),
            Some("::1"),
            Some("bad"),
            None,
        ]));
        let kind = "KAVEON_TRY_CAST_IP";
        let fused = evaluate_membership(&nets, &ips, kind, 5).unwrap();
        let cast = address(kind, std::slice::from_ref(&ips), 5).unwrap();
        let original = contains(&[nets, cast], 5).unwrap();
        assert_eq!(fused.to_data(), original.to_data());
        let nulls = arrow::array::new_null_array(&DataType::Null, 5);
        assert!(matches!(
            evaluate_membership(&nulls, &ips, "KAVEON_CAST_IP", 5),
            Err(KaveonError::InvalidCastArgument(_))
        ));
    }
}
