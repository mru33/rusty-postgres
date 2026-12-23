//! Integration tests for network address types.

use rusty_types::datum::Datum;
use rusty_types::network::{Cidr, Inet, MacAddr};
use rusty_types::oid;

#[test]
fn inet_parse_and_display() {
    let inet: Inet = "192.168.1.5/24".parse().unwrap();
    assert_eq!(inet.prefix(), 24);
    assert_eq!(inet.to_string(), "192.168.1.5/24");
    assert_eq!(inet.network().to_string(), "192.168.1.0");
    let host: Inet = "192.168.1.5".parse().unwrap();
    assert_eq!(host.prefix(), 32);
    assert_eq!(host.to_string(), "192.168.1.5");
}

#[test]
fn inet_ipv6_parse_and_display() {
    let inet: Inet = "2001:db8::1/64".parse().unwrap();
    assert_eq!(inet.prefix(), 64);
    assert_eq!(inet.to_string(), "2001:db8::1/64");
    assert!("2001:db8::1/129".parse::<Inet>().is_err());
}

#[test]
fn inet_containment_and_overlap() {
    let block: Inet = "192.168.1.0/24".parse().unwrap();
    let host: Inet = "192.168.1.7".parse().unwrap();
    let other: Inet = "192.168.2.7".parse().unwrap();
    assert!(block.contains(&host));
    assert!(host.contained_by(&block));
    assert!(!block.contains(&other));
    assert!(block.overlaps(&host));
    assert!(!block.overlaps(&other));
    assert!(block.contains(&"192.168.1.130/25".parse().unwrap()));
}

#[test]
fn cidr_parse_and_validation() {
    let cidr: Cidr = "192.168.1.0/24".parse().unwrap();
    assert_eq!(cidr.to_string(), "192.168.1.0/24");
    assert_eq!(cidr.prefix(), 24);
    assert!("192.168.1.5/24".parse::<Cidr>().is_err());
    assert!("192.168.1.0/33".parse::<Cidr>().is_err());
    assert!("not-an-address".parse::<Cidr>().is_err());
}

#[test]
fn cidr_containment_and_overlap() {
    let large: Cidr = "10.0.0.0/8".parse().unwrap();
    let small: Cidr = "10.1.0.0/16".parse().unwrap();
    let sibling: Cidr = "10.2.0.0/16".parse().unwrap();
    assert!(large.contains(&small));
    assert!(small.contained_by(&large));
    assert!(large.overlaps(&small));
    assert!(!small.overlaps(&sibling));
    assert!(!large.contains(&"192.168.0.0/16".parse().unwrap()));
}

#[test]
fn cidr_converts_to_inet() {
    let cidr: Cidr = "172.16.0.0/12".parse().unwrap();
    let inet: Inet = cidr.into();
    assert_eq!(inet.to_string(), "172.16.0.0/12");
}

#[test]
fn macaddr_parse_and_display() {
    let mac: MacAddr = "08:00:2b:01:02:03".parse().unwrap();
    assert_eq!(mac.to_string(), "08:00:2b:01:02:03");
    assert_eq!(mac.as_bytes(), &[0x08, 0x00, 0x2b, 0x01, 0x02, 0x03]);
    assert_eq!("08-00-2b-01-02-03".parse::<MacAddr>().unwrap(), mac);
    assert_eq!("08002b010203".parse::<MacAddr>().unwrap(), mac);
    assert!("08:00:2b:01:02".parse::<MacAddr>().is_err());
    assert!("08:00:2b:01:02:zz".parse::<MacAddr>().is_err());
}

#[test]
fn network_datums() {
    let inet = Datum::Inet("10.0.0.1/8".parse().unwrap());
    assert_eq!(inet.to_string(), "10.0.0.1/8");
    assert_eq!(inet.type_oid(), oid::OID_INET);
    assert_eq!(inet.type_name(), "inet");
    let cidr = Datum::Cidr("10.0.0.0/8".parse().unwrap());
    assert_eq!(cidr.type_oid(), oid::OID_CIDR);
    let mac = Datum::MacAddr("08:00:2b:01:02:03".parse().unwrap());
    assert_eq!(mac.type_oid(), oid::OID_MACADDR);
    assert_eq!(mac.type_name(), "macaddr");
}
