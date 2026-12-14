use socket2::{Domain, Protocol, Socket, Type};
use std::net::{Ipv4Addr, SocketAddrV4};

pub fn parse_mac_address(s: &str) -> Option<[u8; 6]> {
    let parts: Vec<&str> = s.trim().split([':', '-']).collect();
    if parts.len() != 6 {
        return None;
    }
    let mut mac = [0u8; 6];
    for (i, part) in parts.iter().enumerate() {
        mac[i] = u8::from_str_radix(part, 16).ok()?;
    }
    Some(mac)
}

pub fn format_mac_address(mac: [u8; 6]) -> String {
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

/// Builds the standard 102-byte Wake-on-LAN Magic Packet (`6 x 0xFF` followed by `16 x MAC`).
pub fn build_magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut packet = [0u8; 102];
    packet[..6].fill(0xFF);
    for i in 0..16 {
        let start = 6 + i * 6;
        packet[start..start + 6].copy_from_slice(&mac);
    }
    packet
}

/// Broadcasts Wake-on-LAN Magic Packets on UDP ports 9 and 7 to wake a sleeping peer PC on LAN.
pub fn send_wake_on_lan(mac: [u8; 6]) -> std::io::Result<()> {
    let packet = build_magic_packet(mac);
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_broadcast(true)?;
    sock.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into())?;

    for port in [9u16, 7u16] {
        let target = SocketAddrV4::new(Ipv4Addr::BROADCAST, port);
        sock.send_to(&packet, &target.into())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magic_packet_and_mac_roundtrip() {
        let mac = parse_mac_address("AA:BB:CC:11:22:33").expect("parse mac");
        assert_eq!(format_mac_address(mac), "AA:BB:CC:11:22:33");
        let pkt = build_magic_packet(mac);
        assert_eq!(&pkt[..6], &[0xFF; 6]);
        assert_eq!(&pkt[6..12], &mac);
        assert_eq!(&pkt[96..102], &mac);
    }
}
