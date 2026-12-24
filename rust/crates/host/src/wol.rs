//! Wake-on-LAN(WoL) 밑바탕: MAC 주소 파싱·검사, 102바이트 매직 패킷 생성,
//! 같은 집 네트워크(사설 LAN) 방송 주소 계산, 여러 네트워크 카드별 UDP 전송.

use std::fmt;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::str::FromStr;
use std::time::Duration;

use viewer::lang::Lang;

/// 매직 패킷 길이: 0xFF 6바이트 + MAC 주소 6바이트 × 16회 = 102바이트
pub const MAGIC_PACKET_LEN: usize = 102;
/// WoL 전송에 사용하는 기본 UDP 포트 (9번 먼저, 7번 보조)
pub const WOL_PORTS: [u16; 2] = [9, 7];
/// 기본 반복 전송 횟수
pub const DEFAULT_REPEATS: usize = 3;
/// 반복 전송 사이 기본 대기 시간
pub const DEFAULT_GAP: Duration = Duration::from_millis(50);

/// 검사에 실패한 MAC 주소 오류 종류
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MacError {
    /// 형식·길이·문자가 올바르지 않음
    InvalidFormat,
    /// 00:00:00:00:00:00은 깨우기 대상으로 쓸 수 없음
    AllZero,
    /// FF:FF:FF:FF:FF:FF 방송 주소는 깨우기 대상으로 쓸 수 없음
    Broadcast,
    /// 첫 바이트 최하위 비트가 1인 멀티캐스트 주소는 깨우기 대상으로 쓸 수 없음
    Multicast,
}

impl MacError {
    /// 창에 보일 문장
    pub fn text(self, lang: Lang) -> &'static str {
        match self {
            MacError::InvalidFormat => lang.pick("올바른 MAC 주소 형식이 아닙니다", "This is not a valid MAC address"),
            MacError::AllZero => lang.pick("00:00:00:00:00:00은 사용할 수 없습니다", "00:00:00:00:00:00 can't be used"),
            MacError::Broadcast => lang.pick(
                "방송 MAC 주소(FF:FF:FF:FF:FF:FF)는 사용할 수 없습니다",
                "The broadcast MAC address (FF:FF:FF:FF:FF:FF) can't be used",
            ),
            MacError::Multicast => lang.pick("멀티캐스트 MAC 주소는 사용할 수 없습니다", "A multicast MAC address can't be used"),
        }
    }
}

/// 로그용 (한국어). 창에는 `text`
impl fmt::Display for MacError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.text(Lang::Ko))
    }
}

impl std::error::Error for MacError {}

/// 검증된 유니캐스트 MAC 주소 (6바이트)
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Mac(pub [u8; 6]);

impl Mac {
    /// 문자열에서 MAC 주소를 읽고 유니캐스트 여부를 검사한다.
    ///
    /// 허용 형식: `AA:BB:CC:DD:EE:FF`, `AA-BB-CC-DD-EE-FF`, `AABBCCDDEEFF` (대소문자 무관, 구분자 혼용 금지)
    pub fn parse(s: &str) -> Result<Self, MacError> {
        let s = s.trim();
        let bytes = if s.contains(':') {
            if s.contains('-') {
                return Err(MacError::InvalidFormat);
            }
            parse_separated(s, ':')?
        } else if s.contains('-') {
            parse_separated(s, '-')?
        } else {
            parse_compact(s)?
        };
        Self::from_octets(bytes)
    }

    /// 바이트 슬라이스(정확히 6바이트)에서 MAC 주소를 만들고 검사한다.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, MacError> {
        let arr: [u8; 6] = bytes.try_into().map_err(|_| MacError::InvalidFormat)?;
        Self::from_octets(arr)
    }

    /// 6바이트 배열이 깨우기 대상 유니캐스트 MAC인지 검사한다.
    pub fn from_octets(bytes: [u8; 6]) -> Result<Self, MacError> {
        if bytes == [0u8; 6] {
            return Err(MacError::AllZero);
        }
        if bytes == [0xFFu8; 6] {
            return Err(MacError::Broadcast);
        }
        if (bytes[0] & 0x01) != 0 {
            return Err(MacError::Multicast);
        }
        Ok(Self(bytes))
    }

    /// 원본 6바이트 배열을 돌려준다.
    pub const fn octets(self) -> [u8; 6] {
        self.0
    }

    /// 102바이트 WoL 매직 패킷(0xFF × 6 + MAC × 16)을 만든다.
    pub fn magic_packet(self) -> [u8; MAGIC_PACKET_LEN] {
        let mut pkt = [0xFFu8; MAGIC_PACKET_LEN];
        for i in 0..16 {
            let start = 6 + i * 6;
            pkt[start..start + 6].copy_from_slice(&self.0);
        }
        pkt
    }
}

impl fmt::Display for Mac {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = self.0;
        write!(
            f,
            "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
            b[0], b[1], b[2], b[3], b[4], b[5]
        )
    }
}

impl FromStr for Mac {
    type Err = MacError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

fn parse_hex_byte(pair: &str) -> Result<u8, MacError> {
    if pair.len() != 2 || !pair.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(MacError::InvalidFormat);
    }
    u8::from_str_radix(pair, 16).map_err(|_| MacError::InvalidFormat)
}

fn parse_separated(s: &str, sep: char) -> Result<[u8; 6], MacError> {
    let mut parts = s.split(sep);
    let mut out = [0u8; 6];
    for slot in &mut out {
        let part = parts.next().ok_or(MacError::InvalidFormat)?;
        *slot = parse_hex_byte(part)?;
    }
    if parts.next().is_some() {
        return Err(MacError::InvalidFormat);
    }
    Ok(out)
}

fn parse_compact(s: &str) -> Result<[u8; 6], MacError> {
    if s.len() != 12 || !s.is_ascii() {
        return Err(MacError::InvalidFormat);
    }
    let mut out = [0u8; 6];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = parse_hex_byte(&s[i * 2..i * 2 + 2])?;
    }
    Ok(out)
}

/// 문자열에서 MAC 주소를 읽고 검사하는 편의 함수
pub fn parse_mac(s: &str) -> Result<Mac, MacError> {
    Mac::parse(s)
}

/// MAC 주소를 대문자 콜론 형식(`AA:BB:CC:DD:EE:FF`)으로 바꾼다.
pub fn format_mac(mac: Mac) -> String {
    mac.to_string()
}

/// MAC 주소로 102바이트 WoL 매직 패킷을 만드는 편의 함수
pub fn magic_packet(mac: Mac) -> [u8; MAGIC_PACKET_LEN] {
    mac.magic_packet()
}

/// IPv4 주소와 서브넷 길이(prefix)로 서브넷 방송 주소를 계산한다.
///
/// `/32`(단일 호스트), `/31`(점대점), `/0`, `>32`는 LAN 방송 주소가 없으므로 `None`을 돌려준다.
pub fn subnet_broadcast(ip: Ipv4Addr, prefix: u8) -> Option<Ipv4Addr> {
    if prefix == 0 || prefix >= 31 {
        return None;
    }
    let host_mask = !0u32 >> prefix;
    Some(Ipv4Addr::from(u32::from(ip) | host_mask))
}

/// RFC 1918 사설 LAN 주소(10/8, 172.16/12, 192.168/16)인지 확인한다.
pub fn is_private_lan(ip: Ipv4Addr) -> bool {
    ip.is_private()
}

/// 사설 LAN 안에서만 유효한 서브넷 방송 주소를 계산한다.
///
/// 입력 IP와 계산된 방송 주소가 모두 사설 LAN(RFC 1918) 대역 안에 있을 때만 `Some`을 돌려준다.
pub fn lan_broadcast(ip: Ipv4Addr, prefix: u8) -> Option<Ipv4Addr> {
    if !is_private_lan(ip) {
        return None;
    }
    let bcast = subnet_broadcast(ip, prefix)?;
    is_private_lan(bcast).then_some(bcast)
}

/// 두 IPv4 주소가 지정한 서브넷 길이 기준으로 같은 대역인지 확인한다.
pub fn same_subnet(a: Ipv4Addr, b: Ipv4Addr, prefix: u8) -> bool {
    if prefix == 0 || prefix > 32 {
        return false;
    }
    let mask = !0u32 << (32 - prefix);
    (u32::from(a) & mask) == (u32::from(b) & mask)
}

/// 한 네트워크 카드에서 보낼 출발지·목적지 쌍
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendTarget {
    /// 소켓을 묶을 이 PC 네트워크 카드의 IPv4 주소
    pub bind_ip: Ipv4Addr,
    /// 매직 패킷을 보낼 목적지 IPv4 주소(사설 방송 주소 또는 시험용 루프백)
    pub dest_ip: Ipv4Addr,
}

/// 매직 패킷 전송 결과 요약
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendReport {
    /// 실제로 전송에 성공한 UDP 데이터그램 총 수
    pub packets_sent: usize,
    /// 최소 한 개 이상 전송에 성공한 대상 목록(중복 없음)
    pub sent_targets: Vec<SendTarget>,
    /// 카드 바인드·설정·전송 중 실패한 대상과 오류 메시지
    pub errors: Vec<(SendTarget, String)>,
}

/// 수집한 네트워크 카드 목록으로 전송 대상을 만든다.
///
/// 입력 순서(유선 우선)를 유지하며, `/32`·비사설 대역을 빼고 `(bind_ip, dest_ip)` 중복을 제거한다.
pub fn plan_targets(adapters: &[crate::addrs::WolAdapter]) -> Vec<SendTarget> {
    let mut out: Vec<SendTarget> = Vec::new();
    for a in adapters {
        let Some(dest_ip) = lan_broadcast(a.ip, a.prefix) else {
            continue;
        };
        let target = SendTarget { bind_ip: a.ip, dest_ip };
        if !out.contains(&target) {
            out.push(target);
        }
    }
    out
}

/// 대상 IPv4 주소와 같은 서브넷에 있는 네트워크 카드만 전송 대상으로 고른다.
pub fn plan_targets_for_subnet(
    adapters: &[crate::addrs::WolAdapter],
    target_ip: Ipv4Addr,
) -> Vec<SendTarget> {
    let filtered: Vec<_> = adapters
        .iter()
        .filter(|a| same_subnet(a.ip, target_ip, a.prefix))
        .cloned()
        .collect();
    plan_targets(&filtered)
}

/// 지정한 대상 목록·포트·횟수로 매직 패킷을 보낸다.
///
/// 안전을 위해 소켓을 열기 전에 모든 대상과 포트를 검사한다.
/// - 각 대상은 `(사설 LAN -> 사설 LAN)` 또는 `(루프백 -> 루프백)`만 허용한다.
/// - 사설 LAN 대상이 하나라도 있으면 포트는 `WOL_PORTS`(9, 7)만 허용한다.
/// - 루프백 전용일 때만 시험용 임시 포트(0이 아닌 포트)를 허용한다.
///
/// 오류 문장은 `lang`으로 만든다.
pub fn send_magic_to(
    mac: Mac,
    targets: &[SendTarget],
    ports: &[u16],
    repeats: usize,
    gap: Duration,
    lang: Lang,
) -> Result<SendReport, String> {
    if targets.is_empty() {
        return Err(lang.pick("보낼 네트워크 카드 대상이 없습니다", "There is no network adapter to send from").into());
    }
    if ports.is_empty() {
        return Err(lang.pick("보낼 UDP 포트가 없습니다", "There is no UDP port to send to").into());
    }
    if repeats == 0 {
        return Err(lang.pick("전송 횟수는 1 이상이어야 합니다", "The number of sends must be 1 or more").into());
    }

    let mut has_lan_target = false;
    for t in targets {
        let ok_lan = is_private_lan(t.bind_ip) && is_private_lan(t.dest_ip);
        let ok_loopback = t.bind_ip.is_loopback() && t.dest_ip.is_loopback();
        if !ok_lan && !ok_loopback {
            let what = lang.pick("깨우기 신호를 보낼 수 없는 주소입니다", "Wake-up signals can't be sent between these addresses");
            return Err(format!("{what}: {} -> {}", t.bind_ip, t.dest_ip));
        }
        if ok_lan {
            has_lan_target = true;
        }
    }

    for &port in ports {
        if port == 0 {
            return Err(lang.pick("UDP 포트 0은 사용할 수 없습니다", "UDP port 0 can't be used").into());
        }
        if has_lan_target && !WOL_PORTS.contains(&port) {
            let what = lang.pick("깨우기 신호는 포트 9와 7로만 보낼 수 있습니다", "Wake-up signals can only be sent to ports 9 and 7");
            return Err(format!("{what}: {port}"));
        }
    }

    let mut report = SendReport {
        packets_sent: 0,
        sent_targets: Vec::new(),
        errors: Vec::new(),
    };
    let mut sockets: Vec<(&SendTarget, UdpSocket)> = Vec::new();

    for t in targets {
        let sock = match UdpSocket::bind(SocketAddrV4::new(t.bind_ip, 0)) {
            Ok(s) => s,
            Err(e) => {
                let what = lang.pick("네트워크 카드를 쓸 수 없음", "Couldn't use the network adapter");
                report.errors.push((t.clone(), format!("{what}: {e}")));
                continue;
            }
        };
        if !t.dest_ip.is_loopback()
            && let Err(e) = sock.set_broadcast(true)
        {
            let what = lang.pick("방송 전송을 켜지 못함", "Couldn't turn on broadcast");
            report.errors.push((t.clone(), format!("{what}: {e}")));
            continue;
        }
        sockets.push((t, sock));
    }

    if sockets.is_empty() {
        return Err(first_error(&report, lang.pick("깨우기 신호를 보낼 준비를 하지 못했습니다", "Couldn't get ready to send the wake-up signal")));
    }

    let pkt = mac.magic_packet();
    for round in 0..repeats {
        if round > 0 && !gap.is_zero() {
            std::thread::sleep(gap);
        }
        for (target, sock) in &sockets {
            for &port in ports {
                match sock.send_to(&pkt, SocketAddrV4::new(target.dest_ip, port)) {
                    Ok(n) if n == MAGIC_PACKET_LEN => {
                        report.packets_sent += 1;
                        if !report.sent_targets.contains(*target) {
                            report.sent_targets.push((*target).clone());
                        }
                    }
                    Ok(n) => {
                        let what = lang.pick("일부만 보냄", "Only part was sent");
                        report.errors.push(((*target).clone(), format!("UDP {port}: {what} ({n}/{MAGIC_PACKET_LEN})")));
                    }
                    Err(e) => {
                        let what = lang.pick("보내지 못함", "Couldn't send");
                        report.errors.push(((*target).clone(), format!("UDP {port}: {what}: {e}")));
                    }
                }
            }
        }
    }

    if report.packets_sent > 0 {
        Ok(report)
    } else {
        Err(first_error(&report, lang.pick("깨우기 신호를 보내지 못했습니다", "Couldn't send the wake-up signal")))
    }
}

/// `what` 뒤에 첫 번째 오류를 붙인 문장
fn first_error(report: &SendReport, what: &str) -> String {
    match report.errors.first() {
        Some((_, e)) => format!("{what}: {e}"),
        None => what.to_string(),
    }
}

/// 이 PC의 모든 물리 LAN 카드(유선 우선)에서 각 서브넷 방송 주소로 WoL 패킷을 보낸다.
pub fn send_lan(mac: Mac, lang: Lang) -> Result<SendReport, String> {
    let targets = plan_targets(&crate::addrs::wol_adapters());
    if targets.is_empty() {
        return Err(lang
            .pick(
                "깨우기 신호를 보낼 수 있는 네트워크 카드가 없습니다. 이 PC가 집 네트워크에 연결되어 있는지 확인하세요",
                "No network adapter can send the wake-up signal. Check that this PC is connected to the home network",
            )
            .into());
    }
    send_magic_to(mac, &targets, &WOL_PORTS, DEFAULT_REPEATS, DEFAULT_GAP, lang)
}

/// 대상 IPv4 주소와 같은 서브넷에 속한 이 PC의 물리 LAN 카드에서만 WoL 패킷을 보낸다.
pub fn send_lan_for_subnet(mac: Mac, target_ip: Ipv4Addr, lang: Lang) -> Result<SendReport, String> {
    let targets = plan_targets_for_subnet(&crate::addrs::wol_adapters(), target_ip);
    if targets.is_empty() {
        return Err(if lang == Lang::Ko {
            format!("{target_ip}와 같은 네트워크에 연결된 네트워크 카드가 이 PC에 없습니다")
        } else {
            format!("This PC has no network adapter on the same network as {target_ip}")
        });
    }
    send_magic_to(mac, &targets, &WOL_PORTS, DEFAULT_REPEATS, DEFAULT_GAP, lang)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::addrs::{NicKind, WolAdapter};

    fn fake_mac() -> Mac {
        Mac::from_octets([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]).unwrap()
    }

    fn adapter(mac_tail: u8, ip: Ipv4Addr, prefix: u8, kind: NicKind, name: &str) -> WolAdapter {
        WolAdapter {
            mac: Mac::from_octets([0x02, 0x11, 0x22, 0x33, 0x44, mac_tail]).unwrap(),
            ip,
            prefix,
            kind,
            name: name.into(),
        }
    }

    #[test]
    fn magic_packet_shape() {
        let mac = fake_mac();
        let pkt = magic_packet(mac);
        assert_eq!(pkt.len(), 102);
        assert_eq!(&pkt[..6], &[0xFF; 6]);
        for i in 0..16 {
            let start = 6 + i * 6;
            assert_eq!(&pkt[start..start + 6], &mac.octets());
        }
    }

    #[test]
    fn parse_and_format_mac_valid() {
        let expected = [0x02, 0xAB, 0xCD, 0xEF, 0x12, 0x34];
        for input in [
            "02:AB:CD:EF:12:34",
            "02:ab:cd:ef:12:34",
            "02-ab-CD-ef-12-34",
            "02abcdef1234",
            "  02:ab:cd:ef:12:34  ",
        ] {
            let mac = parse_mac(input).expect(input);
            assert_eq!(mac.octets(), expected);
            assert_eq!(format_mac(mac), "02:AB:CD:EF:12:34");
        }
        assert_eq!(Mac::from_bytes(&expected).unwrap().octets(), expected);
        assert_eq!(Mac::from_bytes(&[0x02; 5]), Err(MacError::InvalidFormat));
        assert_eq!(Mac::from_bytes(&[0x02; 7]), Err(MacError::InvalidFormat));
    }

    #[test]
    fn parse_mac_rejects_invalid() {
        assert_eq!(parse_mac("00:00:00:00:00:00"), Err(MacError::AllZero));
        assert_eq!(parse_mac("00-00-00-00-00-00"), Err(MacError::AllZero));
        assert_eq!(parse_mac("FF:FF:FF:FF:FF:FF"), Err(MacError::Broadcast));
        assert_eq!(parse_mac("ff-ff-ff-ff-ff-ff"), Err(MacError::Broadcast));
        assert_eq!(parse_mac("01:00:5E:00:00:01"), Err(MacError::Multicast));
        assert_eq!(parse_mac("33:33:00:00:00:01"), Err(MacError::Multicast));
        assert_eq!(parse_mac("03:11:22:33:44:55"), Err(MacError::Multicast));

        for bad in [
            "",
            "02:11:22:33:44",
            "02:11:22:33:44:55:66",
            "02:11-22:33:44:55",
            "02:11:22:33:44:ZZ",
            "+2:11:22:33:44:55",
            "02:11:22:33:44:55:",
            "02:11:22:33:44:5",
            "02112233445",
            "0211223344556",
        ] {
            assert_eq!(parse_mac(bad), Err(MacError::InvalidFormat), "input={bad}");
        }
    }

    #[test]
    fn subnet_broadcast_prefixes() {
        assert_eq!(
            subnet_broadcast(Ipv4Addr::new(192, 168, 10, 5), 24),
            Some(Ipv4Addr::new(192, 168, 10, 255))
        );
        assert_eq!(
            subnet_broadcast(Ipv4Addr::new(192, 168, 10, 5), 23),
            Some(Ipv4Addr::new(192, 168, 11, 255))
        );
        assert_eq!(
            subnet_broadcast(Ipv4Addr::new(192, 168, 11, 42), 23),
            Some(Ipv4Addr::new(192, 168, 11, 255))
        );
        assert_eq!(
            subnet_broadcast(Ipv4Addr::new(172, 16, 4, 20), 16),
            Some(Ipv4Addr::new(172, 16, 255, 255))
        );
        assert_eq!(
            subnet_broadcast(Ipv4Addr::new(10, 0, 0, 1), 30),
            Some(Ipv4Addr::new(10, 0, 0, 3))
        );
        assert_eq!(subnet_broadcast(Ipv4Addr::new(192, 168, 1, 5), 32), None);
        assert_eq!(subnet_broadcast(Ipv4Addr::new(192, 168, 1, 5), 31), None);
        assert_eq!(subnet_broadcast(Ipv4Addr::new(192, 168, 1, 5), 0), None);
        assert_eq!(subnet_broadcast(Ipv4Addr::new(192, 168, 1, 5), 33), None);

        assert_eq!(
            lan_broadcast(Ipv4Addr::new(192, 168, 10, 5), 24),
            Some(Ipv4Addr::new(192, 168, 10, 255))
        );
        assert_eq!(lan_broadcast(Ipv4Addr::new(203, 0, 113, 10), 24), None);
        assert_eq!(lan_broadcast(Ipv4Addr::new(100, 64, 0, 5), 10), None);
        assert_eq!(lan_broadcast(Ipv4Addr::new(192, 168, 1, 5), 8), None);

        assert!(same_subnet(
            Ipv4Addr::new(192, 168, 10, 5),
            Ipv4Addr::new(192, 168, 11, 200),
            23
        ));
        assert!(!same_subnet(
            Ipv4Addr::new(192, 168, 10, 5),
            Ipv4Addr::new(192, 168, 12, 1),
            23
        ));
        assert!(!same_subnet(
            Ipv4Addr::new(192, 168, 10, 5),
            Ipv4Addr::new(192, 168, 10, 5),
            0
        ));
    }

    #[test]
    fn plan_targets_multi_nic_and_subnet_filter() {
        let adapters = vec![
            adapter(1, Ipv4Addr::new(192, 168, 1, 10), 24, NicKind::Eth, "Eth-A"),
            adapter(1, Ipv4Addr::new(192, 168, 1, 10), 24, NicKind::Eth, "Eth-A-dup"),
            adapter(2, Ipv4Addr::new(10, 20, 0, 5), 23, NicKind::Eth, "Eth-B"),
            adapter(3, Ipv4Addr::new(192, 168, 2, 15), 32, NicKind::Eth, "Eth-32"),
            adapter(4, Ipv4Addr::new(192, 168, 50, 8), 24, NicKind::Wifi, "WiFi-A"),
        ];

        let all = plan_targets(&adapters);
        assert_eq!(
            all,
            vec![
                SendTarget {
                    bind_ip: Ipv4Addr::new(192, 168, 1, 10),
                    dest_ip: Ipv4Addr::new(192, 168, 1, 255),
                },
                SendTarget {
                    bind_ip: Ipv4Addr::new(10, 20, 0, 5),
                    dest_ip: Ipv4Addr::new(10, 20, 1, 255),
                },
                SendTarget {
                    bind_ip: Ipv4Addr::new(192, 168, 50, 8),
                    dest_ip: Ipv4Addr::new(192, 168, 50, 255),
                },
            ]
        );

        let filtered = plan_targets_for_subnet(&adapters, Ipv4Addr::new(10, 20, 1, 99));
        assert_eq!(
            filtered,
            vec![SendTarget {
                bind_ip: Ipv4Addr::new(10, 20, 0, 5),
                dest_ip: Ipv4Addr::new(10, 20, 1, 255),
            }]
        );
    }

    #[test]
    fn send_magic_to_loopback_two_ports_repeats() {
        let rx9 = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        let rx7 = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        rx9.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        rx7.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let p9 = rx9.local_addr().unwrap().port();
        let p7 = rx7.local_addr().unwrap().port();

        let mac = fake_mac();
        let expected = mac.magic_packet();
        let target = SendTarget {
            bind_ip: Ipv4Addr::LOCALHOST,
            dest_ip: Ipv4Addr::LOCALHOST,
        };

        let report =
            send_magic_to(mac, std::slice::from_ref(&target), &[p9, p7], 3, Duration::ZERO, Lang::Ko)
                .unwrap();
        assert_eq!(report.packets_sent, 6);
        assert_eq!(report.sent_targets, vec![target]);
        assert!(report.errors.is_empty());

        for rx in [&rx9, &rx7] {
            for _ in 0..3 {
                let mut buf = [0u8; 256];
                let (n, _) = rx.recv_from(&mut buf).unwrap();
                assert_eq!(n, MAGIC_PACKET_LEN);
                assert_eq!(&buf[..n], &expected);
            }
        }
    }

    #[test]
    fn send_magic_to_multi_target_loopback() {
        let rx1 = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        let rx2 = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        rx1.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        rx2.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let ports = [rx1.local_addr().unwrap().port(), rx2.local_addr().unwrap().port()];

        let targets = [
            SendTarget {
                bind_ip: Ipv4Addr::LOCALHOST,
                dest_ip: Ipv4Addr::LOCALHOST,
            },
            SendTarget {
                bind_ip: Ipv4Addr::LOCALHOST,
                dest_ip: Ipv4Addr::LOCALHOST,
            },
        ];

        let mac = fake_mac();
        let expected = mac.magic_packet();
        let report = send_magic_to(mac, &targets, &ports, 2, Duration::ZERO, Lang::Ko).unwrap();
        assert_eq!(report.packets_sent, 8);
        assert_eq!(report.sent_targets.len(), 1);
        assert!(report.errors.is_empty());

        for rx in [&rx1, &rx2] {
            for _ in 0..4 {
                let mut buf = [0u8; 256];
                let (n, _) = rx.recv_from(&mut buf).unwrap();
                assert_eq!(n, MAGIC_PACKET_LEN);
                assert_eq!(&buf[..n], &expected);
            }
        }
    }

    #[test]
    fn send_magic_to_rejects_external_ip_and_bad_args() {
        let mac = fake_mac();
        let lo = SendTarget {
            bind_ip: Ipv4Addr::LOCALHOST,
            dest_ip: Ipv4Addr::LOCALHOST,
        };
        let lan = SendTarget {
            bind_ip: Ipv4Addr::new(192, 168, 10, 5),
            dest_ip: Ipv4Addr::new(192, 168, 10, 255),
        };
        let ext = SendTarget {
            bind_ip: Ipv4Addr::new(192, 168, 10, 5),
            dest_ip: Ipv4Addr::new(198, 51, 100, 255),
        };
        let global_bcast = SendTarget {
            bind_ip: Ipv4Addr::new(192, 168, 10, 5),
            dest_ip: Ipv4Addr::BROADCAST,
        };
        let mixed = SendTarget {
            bind_ip: Ipv4Addr::LOCALHOST,
            dest_ip: Ipv4Addr::new(192, 168, 10, 255),
        };

        // 막는 이유를 두 언어로 (영어 문장에 한글이 섞이지 않게)
        for (targets, ports, repeats) in [
            (vec![], &WOL_PORTS[..], 1),
            (vec![lo.clone()], &[][..], 1),
            (vec![lo.clone()], &WOL_PORTS[..], 0),
            (vec![lo], &[0][..], 1),
            (vec![ext], &WOL_PORTS[..], 1),
            (vec![global_bcast], &WOL_PORTS[..], 1),
            (vec![mixed], &WOL_PORTS[..], 1),
            (vec![lan], &[53][..], 1),
        ] {
            let e = |lang| send_magic_to(mac, &targets, ports, repeats, Duration::ZERO, lang).unwrap_err();
            assert!(!e(Lang::Ko).is_ascii() && e(Lang::En).is_ascii(), "{} / {}", e(Lang::Ko), e(Lang::En));
        }
        for e in [MacError::InvalidFormat, MacError::AllZero, MacError::Broadcast, MacError::Multicast] {
            assert!(!e.text(Lang::Ko).is_ascii() && e.text(Lang::En).is_ascii());
            assert_eq!(e.to_string(), e.text(Lang::Ko));
        }
    }
}
