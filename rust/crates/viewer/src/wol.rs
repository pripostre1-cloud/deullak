//! Wake-on-LAN(WoL) 공통 검사·형식 변환: MAC 주소 파싱·검사, 102바이트 매직 패킷 생성,
//! 같은 집 네트워크(사설 LAN) 방송 주소·서브넷 판정.
//!
//! `viewer::store`와 `host::wol`이 같은 검사 규칙을 쓰도록 이 모듈에 모아 둔다.

use std::fmt;
use std::net::Ipv4Addr;
use std::str::FromStr;

use crate::lang::Lang;

/// 매직 패킷 길이: 0xFF 6바이트 + MAC 주소 6바이트 × 16회 = 102바이트
pub const MAGIC_PACKET_LEN: usize = 102;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_format_and_magic_packet() {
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

        let mac = Mac::from_octets(expected).unwrap();
        let pkt = magic_packet(mac);
        assert_eq!(pkt.len(), MAGIC_PACKET_LEN);
        assert_eq!(&pkt[..6], &[0xFF; 6]);
        for i in 0..16 {
            assert_eq!(&pkt[6 + i * 6..12 + i * 6], &expected);
        }
    }

    #[test]
    fn rejects_invalid_mac_and_localizes_errors() {
        assert_eq!(parse_mac("00:00:00:00:00:00"), Err(MacError::AllZero));
        assert_eq!(parse_mac("FF:FF:FF:FF:FF:FF"), Err(MacError::Broadcast));
        assert_eq!(parse_mac("01:00:5E:00:00:01"), Err(MacError::Multicast));
        assert_eq!(parse_mac("03:11:22:33:44:55"), Err(MacError::Multicast));
        for bad in [
            "",
            "02:11:22:33:44",
            "02:11:22:33:44:55:66",
            "02:11-22:33:44:55",
            "02:11:22:33:44:ZZ",
            "+2:11:22:33:44:55",
            "02112233445",
        ] {
            assert_eq!(parse_mac(bad), Err(MacError::InvalidFormat), "input={bad}");
        }
        for e in [MacError::InvalidFormat, MacError::AllZero, MacError::Broadcast, MacError::Multicast] {
            assert!(!e.text(Lang::Ko).is_ascii() && e.text(Lang::En).is_ascii());
            assert_eq!(e.to_string(), e.text(Lang::Ko));
        }
    }

    #[test]
    fn broadcast_and_subnet_rules() {
        assert_eq!(
            subnet_broadcast(Ipv4Addr::new(192, 168, 10, 5), 24),
            Some(Ipv4Addr::new(192, 168, 10, 255))
        );
        assert_eq!(
            subnet_broadcast(Ipv4Addr::new(192, 168, 10, 5), 23),
            Some(Ipv4Addr::new(192, 168, 11, 255))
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

        assert!(same_subnet(Ipv4Addr::new(192, 168, 10, 5), Ipv4Addr::new(192, 168, 11, 200), 23));
        assert!(!same_subnet(Ipv4Addr::new(192, 168, 10, 5), Ipv4Addr::new(192, 168, 12, 1), 23));
        assert!(!same_subnet(Ipv4Addr::new(192, 168, 10, 5), Ipv4Addr::new(192, 168, 10, 5), 0));
    }
}
