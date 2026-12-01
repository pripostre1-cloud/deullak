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
