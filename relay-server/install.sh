#!/bin/sh
# Deullak relay server installer for a Linux server (tested on Ubuntu 24.04, Oracle Cloud).
# 들락 중계 서버 설치 (리눅스 서버, Ubuntu 24.04 · Oracle Cloud에서 확인).
#
# Usage / 사용:
#   sudo sh install.sh <public address> [port] [binary]
#     public address : this server's public IP or DNS name (goes into the connection string)
#                      이 서버의 공인 IP 또는 DNS 이름 (연결 문자열에 들어감)
#     port           : default 8444 / 기본 8444
#     binary         : path of deullak-relay (default: ./deullak-relay)
#
# What it does / 하는 일:
#   - installs /usr/local/bin/deullak-relay and a system account "deullak" (no login)
#   - systemd service deullak-relay (starts on boot); the key is made on first start in /var/lib/deullak-relay/relay.key
#   - opens the port (TCP and UDP) in iptables if the image uses it (Oracle's Ubuntu images do), and saves the rules
#   - prints the connection string "address:port#key" — enter it on your devices
#     (Deullak → Settings → Connect over the internet). It contains the key: keep it to your own devices.
# The cloud provider's own firewall (e.g. Oracle security list) must also allow the port, TCP and UDP.
# 클라우드 쪽 방화벽(예: Oracle 보안 목록)에서도 그 포트(TCP·UDP)를 열어야 합니다.
set -e
PUBLIC="$1"
PORT="${2:-8444}"
BIN="${3:-./deullak-relay}"
if [ -z "$PUBLIC" ]; then
  echo "usage: sudo sh install.sh <public address> [port] [binary]" >&2
  exit 1
fi
if [ "$(id -u)" != "0" ]; then
  echo "run with sudo" >&2
  exit 1
fi

install -m 0755 "$BIN" /usr/local/bin/deullak-relay
id deullak >/dev/null 2>&1 || useradd --system --no-create-home --shell /usr/sbin/nologin deullak

cat > /etc/systemd/system/deullak-relay.service <<EOF
[Unit]
Description=Deullak relay server
After=network-online.target
Wants=network-online.target

[Service]
User=deullak
StateDirectory=deullak-relay
StateDirectoryMode=0700
ExecStart=/usr/local/bin/deullak-relay --port ${PORT} --key-file /var/lib/deullak-relay/relay.key --public ${PUBLIC}
Restart=always
RestartSec=3
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true

[Install]
WantedBy=multi-user.target
EOF

# iptables: allow the port before the image's final REJECT rule, and keep it after reboot
if command -v iptables >/dev/null 2>&1 && iptables -S INPUT 2>/dev/null | grep -q REJECT; then
  for proto in tcp udp; do
    iptables -C INPUT -p $proto -m state --state NEW --dport "$PORT" -j ACCEPT 2>/dev/null || \
      iptables -I INPUT 1 -p $proto -m state --state NEW --dport "$PORT" -j ACCEPT
  done
  if command -v netfilter-persistent >/dev/null 2>&1; then netfilter-persistent save >/dev/null; fi
fi

systemctl daemon-reload
systemctl enable deullak-relay
# restart (not just start): when updating, the old relay may still be running from memory
# 업데이트할 때는 예전 중계 서버가 돌고 있을 수 있으므로 시작이 아니라 다시 시작
systemctl restart deullak-relay
sleep 1
systemctl is-active deullak-relay
echo
echo "Connection string / 연결 문자열:"
echo "  ${PUBLIC}:${PORT}#$(cat /var/lib/deullak-relay/relay.key)"
