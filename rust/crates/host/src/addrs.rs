//! 이 PC의 IPv4 주소들 (메인 창의 '접속 주소'용): 같은 네트워크(LAN)와 Tailscale(100.64.0.0/10).

use std::net::Ipv4Addr;

pub struct Addr {
    pub ip: Ipv4Addr,
    /// 네트워크 어댑터 이름 (예: "Wi-Fi", "이더넷", "Tailscale")
    pub adapter: String,
    pub tailscale: bool,
}

/// 켜져 있는 어댑터의 IPv4 주소 (루프백·자동 할당 169.254는 빼고, LAN 먼저 Tailscale 나중)
pub fn local_ipv4s() -> Vec<Addr> {
    use windows::Win32::NetworkManagement::IpHelper::*;
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};
    let mut out = Vec::new();
    unsafe {
        let mut size = 32 * 1024u32;
        let mut buf: Vec<u64> = Vec::new();
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        for _ in 0..3 {
            buf = vec![0u64; (size as usize).div_ceil(8)];
            let r = GetAdaptersAddresses(AF_INET.0 as u32, flags, None, Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH), &mut size);
            if r == 111 {
                continue; // ERROR_BUFFER_OVERFLOW → 더 크게
            }
            if r != 0 {
                return out;
            }
            break;
        }
        let mut p = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !p.is_null() {
            let a = &*p;
            let name = a.FriendlyName.to_string().unwrap_or_default();
            let desc = a.Description.to_string().unwrap_or_default().to_lowercase();
            let tailscale_if = desc.contains("tailscale") || name.to_lowercase().contains("tailscale");
            // 가상 어댑터(Hyper-V·WSL·VMware·VirtualBox)는 다른 기기에서 쓸 수 없으니 뺀다 (Tailscale은 남김)
            let virt = !tailscale_if && ["virtual", "vmware", "loopback", "hyper-v"].iter().any(|k| desc.contains(k));
            // 켜짐(1), 루프백(24) 아님
            if a.OperStatus.0 == 1 && a.IfType != 24 && !virt {
                let mut u = a.FirstUnicastAddress;
                while !u.is_null() {
                    let sa = (*u).Address.lpSockaddr;
                    if !sa.is_null() && (*sa).sa_family == AF_INET {
                        let sin = &*(sa as *const SOCKADDR_IN);
                        let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.S_un.S_addr));
                        let o = ip.octets();
                        if !ip.is_loopback() && !ip.is_link_local() {
                            out.push(Addr { ip, adapter: name.clone(), tailscale: o[0] == 100 && (64..128).contains(&o[1]) });
                        }
                    }
                    u = (*u).Next;
                }
            }
            p = a.Next;
        }
    }
    out.sort_by_key(|a| a.tailscale);
    out
}

/// 물리 이더넷(유선) IANA IfType
const IF_TYPE_ETHERNET_CSMACD: u32 = 6;
/// 물리 Wi-Fi(무선) IANA IfType
const IF_TYPE_IEEE80211: u32 = 71;

/// Wake-on-LAN용 물리 네트워크 카드 종류 (정렬 시 유선이 무선보다 앞)
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NicKind {
    Eth,
    Wifi,
    /// 깨우는 데는 못 쓰고, 이 PC가 어느 네트워크에 있는지만 알린다 (for_standby)
    Net,
}

impl NicKind {
    /// 메시지/설정 저장에 쓰는 짧은 이름 (`"eth"` / `"wifi"` / `"net"`). 예전 보기는 모르는 이름의 카드를 버린다
    pub const fn as_str(self) -> &'static str {
        match self {
            NicKind::Eth => "eth",
            NicKind::Wifi => "wifi",
            NicKind::Net => "net",
        }
    }
}

/// Wake-on-LAN용 물리 네트워크 카드 정보
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WolAdapter {
    pub mac: crate::wol::Mac,
    pub ip: Ipv4Addr,
    pub prefix: u8,
    pub kind: NicKind,
    pub name: String,
}

fn is_tailscale_ip(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && (64..128).contains(&o[1])
}

/// Windows가 알려 준 네트워크 인터페이스 하나 (GetIfTable2에서 깨우기에 필요한 것만).
/// 카드 이름은 언어마다 다르고 사용자가 바꿀 수도 있어서 판단에 쓰지 않는다.
#[derive(Clone, Debug)]
pub(crate) struct IfRow {
    pub index: u32,
    pub if_type: u32,
    /// NDIS 물리 매체 (14=이더넷, 9=Wi-Fi, 10=블루투스 …)
    pub medium: i32,
    /// 실제 장치가 있는 카드 (HardwareInterface). 가상 카드·VPN은 아님
    pub hardware: bool,
    /// 꽂는 곳(커넥터)이 있음 (ConnectorPresent)
    pub connector: bool,
    pub up: bool,
    pub mac: Vec<u8>,
    pub name: String,
}

/// NdisPhysicalMediumWirelessWan / NdisPhysicalMediumBluetooth: 장치는 진짜지만 매직 패킷으로 깨울 수 없다
const MEDIUM_WWAN: i32 = 8;
const MEDIUM_BLUETOOTH: i32 = 10;

impl IfRow {
    /// 켜져 있는 진짜 유선·무선 카드면 그 종류와 MAC
    fn physical(&self) -> Option<(NicKind, crate::wol::Mac)> {
        if !(self.up && self.hardware && self.connector) || matches!(self.medium, MEDIUM_WWAN | MEDIUM_BLUETOOTH) {
            return None;
        }
        let kind = match self.if_type {
            IF_TYPE_ETHERNET_CSMACD => NicKind::Eth,
            IF_TYPE_IEEE80211 => NicKind::Wifi,
            _ => return None,
        };
        Some((kind, crate::wol::Mac::from_bytes(&self.mac).ok()?))
    }
}

/// IP가 붙은 인터페이스 `index`의 신호를 실제로 받는 진짜 카드들.
/// - 그 인터페이스가 진짜 카드면 그것 하나
/// - 가상 이더넷이면(Hyper-V 외부 스위치, 네트워크 브리지, 카드 묶기) 아래층에 깔린 진짜 카드.
///   층 정보로 찾지 못하면 MAC이 같은 진짜 카드 (Hyper-V는 가상 쪽에 진짜 카드의 MAC을 물려준다)
/// - 아래에 진짜 카드가 없으면(내부 전용 스위치, WSL, VPN) 없음
///
/// `stack`: (위층, 아래층) 인터페이스 번호 쌍 (GetIfStackTable)
pub(crate) fn physical_nics<'a>(rows: &'a [IfRow], stack: &[(u32, u32)], index: u32) -> Vec<&'a IfRow> {
    let Some(row) = rows.iter().find(|r| r.index == index) else { return Vec::new() };
    if row.physical().is_some() {
        return vec![row];
    }
    // 가상 Wi-Fi(모바일 핫스팟, Wi-Fi Direct)의 주소는 이 PC가 만든 네트워크라서 깨우는 데 쓸 수 없다
    if row.hardware || row.if_type != IF_TYPE_ETHERNET_CSMACD {
        return Vec::new();
    }
    let mut seen = vec![index];
    let mut i = 0;
    while let Some(&high) = seen.get(i) {
        for (_, low) in stack.iter().filter(|(h, _)| *h == high) {
            if !seen.contains(low) {
                seen.push(*low);
            }
        }
        i += 1;
    }
    let below: Vec<&IfRow> = rows.iter().filter(|r| seen.contains(&r.index) && r.physical().is_some()).collect();
    if !below.is_empty() {
        return below;
    }
    rows.iter().filter(|r| r.mac == row.mac && r.physical().is_some()).collect()
}

/// 깨우기에 쓸 수 있는 주소인지 (특수 주소와 Tailscale은 뺀다)
fn usable_lan_ip(ip: Ipv4Addr, prefix: u8) -> bool {
    (1..=32).contains(&prefix)
        && !(ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast() || is_tailscale_ip(ip))
}

/// 켜져 있는 인터페이스의 주소 (번호, IP, 서브넷 길이)를 진짜 카드와 짝지어 깨우기용 목록을 만든다
pub(crate) fn pair_wol_adapters(addrs: &[(u32, Ipv4Addr, u8)], rows: &[IfRow], stack: &[(u32, u32)]) -> Vec<WolAdapter> {
    let mut out = Vec::new();
    for &(index, ip, prefix) in addrs.iter().filter(|a| usable_lan_ip(a.1, a.2)) {
        for nic in physical_nics(rows, stack, index) {
            if let Some((kind, mac)) = nic.physical() {
                out.push(WolAdapter { mac, ip, prefix, kind, name: nic.name.clone() });
            }
        }
    }
    sort_wol_adapters(&mut out);
    out
}

/// 유선(Eth)을 앞에, 무선(Wifi)을 뒤에 두고 `(mac, ip, prefix)`가 같은 항목은 하나만 남긴다.
pub(crate) fn sort_wol_adapters(list: &mut Vec<WolAdapter>) {
    list.sort_by(|a, b| {
        a.kind
            .cmp(&b.kind)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.ip.cmp(&b.ip))
            .then_with(|| a.prefix.cmp(&b.prefix))
    });
    let mut seen = std::collections::HashSet::new();
    list.retain(|a| seen.insert((a.mac, a.ip, a.prefix)));
}

/// 이 PC의 물리 유선·무선 네트워크 카드의 MAC, IPv4, 서브넷 길이, 종류, 이름을 모은다.
///
/// 유선 카드가 앞에 오며 가상 카드, VPN, Tailscale은 뺀다. IP가 가상 카드 쪽에 붙어 있으면
/// (Hyper-V 외부 스위치 등) 그 아래 진짜 카드의 MAC과 이름을 쓴다.
pub fn wol_adapters() -> Vec<WolAdapter> {
    pair_wol_adapters(&up_ipv4s(), &if_rows(), &if_stack())
}

/// 로그인한 기기에 알릴 카드들
pub fn wol_adapters_to_tell() -> Vec<WolAdapter> {
    for_standby(wol_adapters(), crate::awake::win::modern_standby())
}

/// 최신 대기 모드 PC는 자는 동안 와이파이 신호로 깨어나지 않는다 → 와이파이 카드는 깨우기 주소가 아니라 네트워크로만 알린다
/// (이 PC가 켜져 있을 때 같은 네트워크의 다른 PC를 대신 깨워 줄 수 있는지는 이것으로 안다)
pub(crate) fn for_standby(mut list: Vec<WolAdapter>, modern_standby: bool) -> Vec<WolAdapter> {
    for a in list.iter_mut().filter(|a| modern_standby && a.kind == NicKind::Wifi) {
        a.kind = NicKind::Net;
    }
    list
}

/// 켜져 있는 인터페이스의 IPv4 주소: (인터페이스 번호, IP, 서브넷 길이)
fn up_ipv4s() -> Vec<(u32, Ipv4Addr, u8)> {
    use windows::Win32::NetworkManagement::IpHelper::*;
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};
    let mut out = Vec::new();
    unsafe {
        let mut size = 32 * 1024u32;
        let mut buf: Vec<u64> = Vec::new();
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        let mut ok = false;
        for _ in 0..3 {
            buf = vec![0u64; (size as usize).div_ceil(8)];
            let r = GetAdaptersAddresses(
                AF_INET.0 as u32,
                flags,
                None,
                Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
                &mut size,
            );
            if r == 111 {
                continue; // ERROR_BUFFER_OVERFLOW → 더 크게
            }
            if r == 0 {
                ok = true;
            }
            break;
        }
        if !ok {
            return out;
        }
        let mut p = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !p.is_null() {
            let a = &*p;
            let mut u = a.FirstUnicastAddress;
            while a.OperStatus.0 == 1 && !u.is_null() {
                let sa = (*u).Address.lpSockaddr;
                if !sa.is_null() && (*sa).sa_family == AF_INET {
                    let sin = &*(sa as *const SOCKADDR_IN);
                    let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.S_un.S_addr));
                    out.push((a.Anonymous1.Anonymous.IfIndex, ip, (*u).OnLinkPrefixLength));
                }
                u = (*u).Next;
            }
            p = a.Next;
        }
    }
    out
}

/// 이 PC의 모든 네트워크 인터페이스 (필터 층은 빼고). 읽지 못하면 빈 목록
fn if_rows() -> Vec<IfRow> {
    use windows::Win32::NetworkManagement::IpHelper::{FreeMibTable, GetIfTable2, MIB_IF_TABLE2};
    // InterfaceAndOperStatusFlags의 비트 (netioapi.h)
    const HARDWARE: u8 = 1 << 0;
    const FILTER: u8 = 1 << 1;
    const CONNECTOR: u8 = 1 << 2;
    let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    unsafe {
        if GetIfTable2(&mut table).is_err() || table.is_null() {
            return Vec::new();
        }
        // Table은 길이가 NumEntries인 배열의 첫 칸 (표 전체를 가리키는 포인터에서 바로 얻는다)
        let rows = std::slice::from_raw_parts((&raw const (*table).Table).cast(), (*table).NumEntries as usize);
        let out = rows
            .iter()
            .map(|r: &windows::Win32::NetworkManagement::IpHelper::MIB_IF_ROW2| (r, r.InterfaceAndOperStatusFlags._bitfield))
            .filter(|(_, f)| f & FILTER == 0)
            .map(|(r, f)| {
                let alias = &r.Alias[..r.Alias.iter().position(|c| *c == 0).unwrap_or(r.Alias.len())];
                IfRow {
                    index: r.InterfaceIndex,
                    if_type: r.Type,
                    medium: r.PhysicalMediumType.0,
                    hardware: f & HARDWARE != 0,
                    connector: f & CONNECTOR != 0,
                    up: r.OperStatus.0 == 1,
                    mac: r.PhysicalAddress[..(r.PhysicalAddressLength as usize).min(r.PhysicalAddress.len())].to_vec(),
                    name: String::from_utf16_lossy(alias),
                }
            })
            .collect();
        FreeMibTable(table.cast());
        out
    }
}

/// 인터페이스가 쌓인 순서: (위층 번호, 아래층 번호). 읽지 못하면 빈 목록
fn if_stack() -> Vec<(u32, u32)> {
    use windows::Win32::NetworkManagement::IpHelper::{FreeMibTable, GetIfStackTable, MIB_IFSTACK_ROW, MIB_IFSTACK_TABLE};
    let mut table: *mut MIB_IFSTACK_TABLE = std::ptr::null_mut();
    unsafe {
        if GetIfStackTable(&mut table).is_err() || table.is_null() {
            return Vec::new();
        }
        let rows: &[MIB_IFSTACK_ROW] = std::slice::from_raw_parts((&raw const (*table).Table).cast(), (*table).NumEntries as usize);
        let out = rows.iter().map(|r| (r.HigherLayerInterfaceIndex, r.LowerLayerInterfaceIndex)).collect();
        FreeMibTable(table.cast());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAN: Ipv4Addr = Ipv4Addr::new(192, 168, 10, 20);

    /// 시험용 인터페이스. `flags`: h=HardwareInterface, c=ConnectorPresent, u=켜짐
    fn row(index: u32, if_type: u32, medium: i32, flags: &str, mac_tail: u8, name: &str) -> IfRow {
        IfRow {
            index,
            if_type,
            medium,
            hardware: flags.contains('h'),
            connector: flags.contains('c'),
            up: flags.contains('u'),
            mac: vec![0x02, 0xAA, 0xBB, 0xCC, 0xDD, mac_tail],
            name: name.into(),
        }
    }

    /// `index`에 LAN 주소가 붙었을 때 고르는 카드 (이름, 종류)
    fn picked(rows: &[IfRow], stack: &[(u32, u32)], index: u32) -> Vec<(String, &'static str)> {
        pair_wol_adapters(&[(index, LAN, 24)], rows, stack).into_iter().map(|a| (a.name, a.kind.as_str())).collect()
    }

    #[test]
    fn physical_cards_are_picked_whatever_their_name() {
        let rows = [
            row(1, 6, 14, "hcu", 1, "회사 VPN용 랜"),
            row(2, 71, 9, "hcu", 2, "WLAN virtuell"),
            row(3, 6, 0, "hcu", 3, "Ethernet"), // 매체를 알려 주지 않는 드라이버
        ];
        assert_eq!(picked(&rows, &[], 1), [("회사 VPN용 랜".to_string(), "eth")]);
        assert_eq!(picked(&rows, &[], 2), [("WLAN virtuell".to_string(), "wifi")]);
        assert_eq!(picked(&rows, &[], 3).len(), 1);
    }

    #[test]
    fn virtual_vpn_and_unwakeable_cards_are_left_out() {
        let nic = row(1, 6, 14, "hcu", 1, "Ethernet");
        // 가상 카드들: 이름이 평범해도, 어느 나라 말이어도 뺀다 (아래층에도 진짜 카드가 없음)
        for (if_type, medium, flags) in [(6, 0, "u"), (6, 14, "u"), (6, 14, "cu"), (6, 14, "hu"), (53, 0, "u"), (131, 0, "u"), (71, 9, "u")] {
            let rows = [nic.clone(), row(2, if_type, medium, flags, 2, "Ethernet 2")];
            assert_eq!(picked(&rows, &[(2, 50), (50, 51)], 2), [], "{if_type} {medium} {flags}");
        }
        // 장치는 진짜지만 깨울 수 없거나, 꺼져 있거나, MAC이 이상함
        for bad in [row(2, 6, 10, "hcu", 2, "Bluetooth"), row(2, 6, 8, "hcu", 2, "LTE"), row(2, 243, 8, "hcu", 2, "LTE"), row(2, 6, 14, "hc", 2, "Ethernet 2")] {
            assert_eq!(picked(&[nic.clone(), bad.clone()], &[], 2), [], "{bad:?}");
        }
        for mac in [vec![], vec![0; 6], vec![0xFF; 6], vec![2; 5], vec![2; 8]] {
            assert_eq!(picked(&[IfRow { mac: mac.clone(), ..nic.clone() }], &[], 1), [], "{mac:?}");
        }
        // 표에 없는 번호, 표를 읽지 못함
        assert_eq!(picked(&[nic], &[], 9), []);
        assert_eq!(picked(&[], &[], 1), []);
    }

    #[test]
    fn address_on_a_virtual_card_is_paired_with_the_real_one_below() {
        let nic = row(1, 6, 14, "hcu", 1, "이더넷");
        let wifi = row(2, 71, 9, "hcu", 2, "Wi-Fi");
        let vsw = row(10, 6, 0, "u", 0, "vSwitch (External)");
        let veth = |mac| row(11, 6, 0, "u", mac, "vEthernet (External)");

        // 층으로 이어짐 (사이에 필터 층 40, 41이 있고 표에는 없다). 가상 쪽 MAC이 달라도 진짜 MAC을 쓴다
        let rows = [nic.clone(), wifi.clone(), vsw.clone(), veth(9)];
        let stack = [(11, 40), (40, 10), (10, 41), (41, 1)];
        assert_eq!(picked(&rows, &stack, 11), [("이더넷".to_string(), "eth")]);
        let a = &pair_wol_adapters(&[(11, LAN, 24)], &rows, &stack)[0];
        assert_eq!((a.mac.octets()[5], a.ip, a.prefix), (1, LAN, 24));

        // 층 정보가 없어도 물려받은 MAC으로 찾는다
        assert_eq!(picked(&[nic.clone(), wifi.clone(), vsw.clone(), veth(1)], &[(11, 40), (40, 10)], 11), [("이더넷".to_string(), "eth")]);
        assert_eq!(picked(&[nic.clone(), wifi.clone(), veth(2)], &[], 11), [("Wi-Fi".to_string(), "wifi")]);

        // 내부 전용 스위치(이 PC의 vEthernet 두 개와 같은 모양)는 짝이 없다
        assert_eq!(picked(&[nic.clone(), vsw.clone(), veth(9)], &[(11, 40), (40, 10), (41, 1)], 11), []);
        // 카드 두 개를 묶은 것: 둘 다 (어느 쪽으로 와도 깨울 수 있게), 유선 먼저
        assert_eq!(picked(&[wifi.clone(), nic.clone(), veth(9)], &[(11, 2), (11, 1)], 11), [("이더넷".to_string(), "eth"), ("Wi-Fi".to_string(), "wifi")]);
        // 아래 카드가 꺼져 있으면 뺀다. 층이 고리 모양이어도 끝난다
        assert_eq!(picked(&[row(1, 6, 14, "hc", 1, "이더넷"), veth(1)], &[(11, 1)], 11), []);
        assert_eq!(picked(&[nic, veth(9)], &[(11, 40), (40, 11), (40, 40)], 11), []);
        // 모바일 핫스팟: 가상 Wi-Fi가 진짜 Wi-Fi 위에 있어도 쓰지 않는다
        assert_eq!(picked(&[wifi, row(12, 71, 9, "u", 2, "로컬 영역 연결* 10")], &[(12, 2)], 12), []);
    }

    #[test]
    fn special_addresses_are_left_out() {
        let rows = [row(1, 6, 14, "hcu", 1, "Ethernet")];
        for bad_ip in [
            Ipv4Addr::new(100, 64, 0, 10),
            Ipv4Addr::new(100, 127, 255, 254),
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::new(169, 254, 1, 2),
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::new(224, 0, 0, 1),
            Ipv4Addr::BROADCAST,
        ] {
            assert!(pair_wol_adapters(&[(1, bad_ip, 24)], &rows, &[]).is_empty(), "{bad_ip}");
        }
        for (prefix, n) in [(0, 0), (1, 1), (24, 1), (32, 1), (33, 0)] {
            assert_eq!(pair_wol_adapters(&[(1, LAN, prefix)], &rows, &[]).len(), n, "/{prefix}");
        }
    }

    #[test]
    fn this_pc_tables_are_readable() {
        // 값은 출력하지 않고 앞뒤가 맞는지만 본다
        let (rows, stack) = (if_rows(), if_stack());
        assert!(!rows.is_empty(), "인터페이스 표를 읽지 못함");
        for r in &rows {
            assert!(!r.name.is_empty() && !r.name.contains('\0'));
            assert!(rows.iter().filter(|o| o.index == r.index).count() == 1);
        }
        for a in up_ipv4s() {
            assert!(rows.iter().any(|r| r.index == a.0 && r.up), "주소가 붙은 인터페이스가 표에 없음");
        }
        assert!(stack.iter().all(|(high, low)| high != low));
    }

    #[test]
    fn sort_wol_adapters_eth_before_wifi_and_dedup() {
        let mac_a = crate::wol::Mac::from_octets([0x02, 0x00, 0x00, 0x00, 0x00, 0x01]).unwrap();
        let mac_b = crate::wol::Mac::from_octets([0x02, 0x00, 0x00, 0x00, 0x00, 0x02]).unwrap();
        let mut list = vec![
            WolAdapter {
                mac: mac_b,
                ip: Ipv4Addr::new(192, 168, 1, 20),
                prefix: 24,
                kind: NicKind::Wifi,
                name: "Wi-Fi".into(),
            },
            WolAdapter {
                mac: mac_a,
                ip: Ipv4Addr::new(192, 168, 1, 10),
                prefix: 24,
                kind: NicKind::Eth,
                name: "Ethernet".into(),
            },
            WolAdapter {
                mac: mac_b,
                ip: Ipv4Addr::new(192, 168, 1, 11),
                prefix: 24,
                kind: NicKind::Eth,
                name: "Ethernet 2".into(),
            },
            // 정렬한 뒤 이웃하지 않는 중복도 지운다
            WolAdapter {
                mac: mac_a,
                ip: Ipv4Addr::new(192, 168, 1, 10),
                prefix: 24,
                kind: NicKind::Eth,
                name: "Ethernet 3".into(),
            },
        ];

        sort_wol_adapters(&mut list);
        let names: Vec<_> = list.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["Ethernet", "Ethernet 2", "Wi-Fi"]);
    }

    #[test]
    fn wol_adapters_smoke_invariants() {
        // 실제 MAC/IP를 출력하지 않고 불변식만 검증한다.
        let list = wol_adapters();
        let mut seen_wifi = false;
        for a in list {
            assert!(!a.ip.is_loopback());
            assert!(!a.ip.is_link_local());
            assert!(!is_tailscale_ip(a.ip));
            assert!((1..=32).contains(&a.prefix));
            if a.kind == NicKind::Wifi {
                seen_wifi = true;
            } else {
                assert!(!seen_wifi, "유선 카드가 무선 카드보다 앞에 와야 합니다");
            }
        }
    }
}
