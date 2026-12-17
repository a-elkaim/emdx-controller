//! Wake-on-LAN.

use anyhow::{bail, Context, Result};
use std::time::Duration;

use tokio::net::UdpSocket;

/// Parse `aa:bb:cc:dd:ee:ff` (or `-` separated) into bytes.
pub fn parse_mac(mac: &str) -> Result<[u8; 6]> {
    let parts: Vec<&str> = mac.trim().split([':', '-']).collect();
    if parts.len() != 6 {
        bail!("invalid MAC address {mac:?}");
    }
    let mut out = [0u8; 6];
    for (slot, part) in out.iter_mut().zip(parts) {
        if part.is_empty() || part.len() > 2 {
            bail!("invalid MAC address {mac:?}");
        }
        *slot =
            u8::from_str_radix(part, 16).with_context(|| format!("invalid MAC address {mac:?}"))?;
    }
    Ok(out)
}

/// 6 × `FF` followed by the MAC repeated 16 times.
pub fn magic_packet(mac: [u8; 6]) -> Vec<u8> {
    let mut packet = vec![0xFF; 6];
    for _ in 0..16 {
        packet.extend_from_slice(&mac);
    }
    packet
}

/// Wake a display with the standard magic packet (UDP 9), as the ePaper app does for a
/// display without low power Wi-Fi, which is all of those seen so far. Sent three
/// times, since a missed packet leaves the display asleep:
///
/// - broadcast on every network of this computer (one broadcast to 255.255.255.255
///   leaves through one network only);
/// - to the display's address `host`, like the app.
///
/// It only wakes a display on Wi-Fi: asleep on the wired network (PoE+ or Ethernet
/// dongle), an EM32DX answers nothing, and only its power button wakes it.
///
/// Nothing answers a magic packet: whether the display woke up shows when it answers.
/// (The app's other wake, a key sent to the low power Wi-Fi chip's own address, is only
/// for displays that report that chip.)
pub async fn wake(mac: &str, host: Option<&str>) -> Result<()> {
    let packet = magic_packet(parse_mac(mac)?);
    let mut targets = vec!["255.255.255.255:9".to_string()];
    targets.extend(broadcast_addresses().into_iter().map(|a| format!("{a}:9")));
    if let Some(host) = host {
        targets.push(format!("{host}:9"));
    }
    targets.dedup();
    let socket = UdpSocket::bind("0.0.0.0:0").await?;
    socket.set_broadcast(true)?;
    let mut sent = 0;
    let mut last_error = None;
    for round in 0..3 {
        if round > 0 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        for target in &targets {
            match socket.send_to(&packet, target.as_str()).await {
                Ok(_) => sent += 1,
                Err(e) => last_error = Some(format!("{target}: {e}")),
            }
        }
    }
    if sent == 0 {
        bail!(
            "sending the Wake-on-LAN packet failed ({})",
            last_error.unwrap_or_default()
        );
    }
    Ok(())
}

/// The broadcast address of each IPv4 network this computer is on
fn broadcast_addresses() -> Vec<std::net::Ipv4Addr> {
    let mut out: Vec<_> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| !i.is_loopback())
        .filter_map(|i| match i.addr {
            if_addrs::IfAddr::V4(v4) => v4.broadcast.or_else(|| {
                let mask = u32::from(v4.netmask);
                (mask != u32::MAX).then(|| (u32::from(v4.ip) | !mask).into())
            }),
            _ => None,
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

pub async fn wake_to(mac: &str, target: &str) -> Result<()> {
    let packet = magic_packet(parse_mac(mac)?);
    // From loopback to a loopback target (nothing for a firewall to ask about),
    // else from every interface, for the LAN broadcast
    let loopback = target
        .parse::<std::net::SocketAddr>()
        .is_ok_and(|a| a.ip().is_loopback());
    let socket = UdpSocket::bind(if loopback { "127.0.0.1:0" } else { "0.0.0.0:0" }).await?;
    socket.set_broadcast(true)?;
    socket
        .send_to(&packet, target)
        .await
        .with_context(|| format!("sending Wake-on-LAN packet to {target}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_macs() {
        assert_eq!(
            parse_mac("b0:f2:f6:55:0d:0b").unwrap(),
            [0xB0, 0xF2, 0xF6, 0x55, 0x0D, 0x0B]
        );
        assert_eq!(
            parse_mac("B0-F2-F6-55-D-B").unwrap(),
            [0xB0, 0xF2, 0xF6, 0x55, 0x0D, 0x0B]
        );
        assert!(parse_mac("b0:f2:f6:55:0d").is_err());
        assert!(parse_mac("b0:f2:f6:55:0d:zz").is_err());
        assert!(parse_mac("b0:f2:f6:55:0d:0b0").is_err());
    }

    #[test]
    fn builds_magic_packet() {
        let mac = [1, 2, 3, 4, 5, 6];
        let p = magic_packet(mac);
        assert_eq!(p.len(), 102);
        assert_eq!(&p[..6], &[0xFF; 6]);
        for i in 0..16 {
            assert_eq!(&p[6 + i * 6..12 + i * 6], &mac);
        }
    }

    #[tokio::test]
    async fn sends_packet_over_udp() {
        let rx = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = rx.local_addr().unwrap().to_string();
        wake_to("01:02:03:04:05:06", &addr).await.unwrap();
        let mut buf = [0u8; 200];
        let (n, _) = rx.recv_from(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], magic_packet([1, 2, 3, 4, 5, 6]).as_slice());
    }
}
