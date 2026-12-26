<p align="center"><img src="installer/deullak-icon.png" width="128" alt="들락 아이콘"></p>

<p align="center"><a href="README.md">English</a> · <b>한국어</b></p>

공식 소개 페이지: https://deullak-site.vercel.app

# 들락 (Deullak)

내 컴퓨터를 수시로 편하게 드나드는 개인용 경량 원격 제어 프로그램 (Windows).
*A lightweight personal remote desktop tool for effortless drop-ins.*

- **연결**: 다른 PC의 화면을 보고 조작합니다. 영상은 GPU에서 디코딩해 바로 그려서 지연이 짧습니다(같은 집 와이파이에서 약 8~14ms).
- **이 PC 호스팅**: 이 PC를 다른 기기에서 볼 수 있게 합니다. 설치 없이 바로 하거나, 설치해서 PC를 켜면 자동으로 시작하게 합니다. 잠금 화면과 관리자 확인 창(UAC)도 원격에서 다룰 수 있습니다.
- **브라우저로도 접속**: 휴대폰·태블릿은 프로그램 없이 브라우저로 접속합니다(같은 네트워크·VPN은 물론, 호스트에서 허용을 켜면 내 중계 서버를 거쳐 집 밖에서도 주소·QR 코드로 접속). 직접 접속에서는 UDP(QUIC) 전송도 고를 수 있습니다.
- 소리, 클립보드(글자·파일 복사·붙여넣기), 파일 보내기·받기, 여러 모니터(한 창에 함께 보기·골라서 보기), 원격 해상도 바꾸기, 원격 커서 모양, 원격 Ctrl+Alt+Del 보내기.
- **자는 PC 깨우기**: 유선으로 연결된 데스크톱에 맞는 기능입니다. 같은 집에서는 바로, 집 밖에서는 집에 켜져 있는 다른 PC가 깨우기 신호를 대신 보냅니다([준비할 것](docs/manual.ko.md#2-4-자는-pc-깨우기)).
- **켜진 모니터가 없을 때**: 보는 쪽과 호스트에 알려 주고, 모니터를 켜면 화면이 저절로 나옵니다([모니터 없이 쓰는 PC](docs/manual.ko.md#모니터가-꺼져-있거나-없는-pc)).
- 같은 네트워크나 Tailscale 같은 VPN에서는 기기끼리 직접 연결하고, **인터넷 너머는 내가 운영하는 중계 서버**를 거쳐 호스트의 ID로
  연결합니다(공유기 설정 없음, 중계 서버는 지나가는 내용을 볼 수 없음).

화면은 한국어와 영어로 나옵니다. Windows 표시 언어를 따르고(웹 뷰어는 브라우저 언어), 메인 창의 **설정 → 언어**에서 바꿀 수 있습니다.

## 설치

[Releases](../../releases)에서 받습니다.

- **`Deullak.exe`** (설치 필요 없음): 접속과 이 PC 호스팅(아래 참고)을 다 하는 파일 하나. 받아서 바로 실행하면 됩니다.
- **`Deullak-Setup-<버전>.exe`** (설치 프로그램): `Deullak.exe`를 `C:\Program Files\Deullak`에 설치하고 시작 메뉴에 "들락"을 만듭니다.
  이 PC를 늘 호스트로 쓰려면 설치할 때 **이 PC 호스팅**을 고르세요(나중에 메인 창에서 설치해도 됩니다).
- **`deullak-relay-linux-x86_64` / `-arm64`, `deullak-relay-install.sh`**: 내 리눅스 서버에 올리는 중계 서버(설명서의 [방법 B. 내 중계 서버](docs/manual.ko.md#방법-b-내-중계-서버) 참고).

> 아직 코드 서명이 없어서, **스마트 앱 컨트롤**(새 Windows 11 PC 일부에서 기본으로 켜짐)이 `Deullak.exe`와 설치 프로그램을 막을 수 있습니다.
> 서명 없는 파일을 하나하나 따로 판단하기 때문에, 실행되는지가 릴리스마다 달라질 수 있습니다. 그런 PC에서는 **웹 브라우저**로
> 접속하세요(같은 네트워크·VPN 또는 내 중계 서버). 코드 서명은 [아래](#코드-서명-정책-code-signing-policy)를 참고하세요.

**가상 머신**: 3D 가속(또는 GPU 패스스루)이 켜져 있어야 메인 창이 열립니다(없으면 `egui_glow requires opengl 2.0+` 같은 OpenGL 2.0 오류가 납니다).
가상 그래픽에서는 화면 캡처가 안 될 수 있고, 하드웨어 인코더가 없어 CPU 인코딩으로 느릴 수 있습니다.

## 사용법

**→ [사용 설명서](docs/manual.ko.md)** — 처음부터 순서대로: 준비하기, 연결 방법 고르기(같은 집 안, 또는 집 밖에서 Tailscale이나
내 중계 서버), 휴대폰과 태블릿, 그리고 부록(보안과 개인정보, 원격 화면 창, 클립보드와 파일, 문제 해결).

간단히:

1. **들어갈 PC에서**: 들락 → **이 PC 호스팅** 탭 → **설치 (관리자 확인)**(또는 설치 없이 **지금 호스팅 시작**) → 접속 비밀번호 정하기.
2. **다른 기기에서**: **연결** 탭 → **＋ 컴퓨터 추가** → **주소 또는 ID**에 호스트의 주소(예: `x.x.x.x:8443`) 또는 중계 서버를 쓰면 ID(이름은 비워 둬도 됨) → **연결**.
   처음에는 인증서 지문이 호스트의 **이 PC 호스팅** 탭에 나오는 것과 같은지 확인하세요. 한 번 연결하면 그 컴퓨터의 다른 연결 방식(같은 네트워크·Tailscale·들락 ID)이 저절로 더해지며, 연결하기 전에 오른쪽 칸에서 지금 잰 왕복 시간과 추천 방식을 미리 보고 고를 수 있습니다.
3. **휴대폰·태블릿**: 브라우저에서 `https://<호스트 주소>:8443`을 열거나, 집 밖에서 내 중계 서버를 쓸 때는 호스트 탭에서 브라우저 접속을 켜고 나오는 주소·QR 코드로 엽니다.

집 밖에서는 [Tailscale](https://tailscale.com/)이나 내 중계 서버를 씁니다 —
[연결 방법 고르기](docs/manual.ko.md#2-연결-방법-고르기) 참고. 호스트 포트를 인터넷에 열지 마세요.

## 보안

- 접속 비밀번호는 scrypt 해시로만 저장합니다. 로그인이 10분 안에 5번 틀리면 그 주소는 잠깁니다. 한 번에 한 기기만 접속합니다.
- 통신은 TLS(HTTPS/WSS)로 암호화합니다. 들락 메인 창은 호스트 인증서의 지문을 저장해서 다른 인증서면 다시 확인받습니다.
  호스트의 **이 PC 호스팅** 탭에 그 지문이 나와서, 처음 접속할 때 맞춰 볼 수 있습니다.
- 로그인은 7일 동안 기억합니다. 호스트에는 그 로그인 토큰의 SHA-256만 지금 비밀번호에 묶어 저장해서, 호스트가 다시 시작해도
  유지되고 비밀번호를 바꾸면 모두 끝납니다.
- 호스트 설정(`%ProgramData%\Deullak`: 비밀번호 해시, 인증서 개인키)은 SYSTEM과 관리자만 읽을 수 있습니다.
  설치 없이 호스팅할 때는 `%LOCALAPPDATA%\Deullak\host`(일반 권한) 또는 `%ProgramData%\Deullak\portable`(임시 서비스)을 쓰고,
  비밀번호는 그때만 쓰고 저장하지 않습니다.
- 호스트 설정을 바꾸는 것(비밀번호·포트·켜기/끄기)은 그 PC의 관리자 계정에서만 됩니다.
- 설치한 호스트와 임시 서비스는 SYSTEM 권한으로 돌기 때문에 **접속 비밀번호가 PC 전체 권한과 같습니다.** 길게 정하고, 중계 서버나 VPN을 거쳐 쓰세요.
- 중계 서버: 기기는 중계 키를 HMAC 도전-응답으로 증명합니다(키 자체는 보내지 않음). 키가 없으면 바로 끊고, 계속 틀리면 잠시 막습니다.
  호스트의 TLS를 그대로 넘겨주기만 해서 화면·입력·비밀번호를 볼 수 없고, 접속 기기의 실제 IP를 호스트에 알려 줘서 로그인 잠금이 기기별로 그대로 동작합니다.

## 개인정보 (Privacy)

들락은 사용자가 지정한 호스트와 사용자가 직접 정한 중계 서버에만 연결하며, 그 밖의 어떤 네트워크 시스템에도 정보를 보내지 않습니다.
사용 통계·오류 보고·업데이트 확인 같은 외부 전송이 없습니다. 로그는 이 PC에만 남습니다
(`%LOCALAPPDATA%\Deullak\logs`, 호스트는 `%ProgramData%\Deullak` 또는 `%LOCALAPPDATA%\Deullak\host`).

*Deullak will not transfer any information to other networked systems unless specifically requested by the user
(it only connects to the hosts you add and to the relay server you set yourself). There is no telemetry.*

## 코드 서명 정책 (Code signing policy)

- 배포 파일(`Deullak.exe`, 설치 프로그램, 리눅스용 중계 서버)은 이 저장소의 소스에서 GitHub Actions로 자동 빌드합니다([`.github/workflows/release.yml`](.github/workflows/release.yml)).
- 배포 파일은 아직 코드 서명이 없습니다.
- 팀 역할 (Team roles):
  - 커밋·리뷰 (Committers and reviewers): [pripostre1-cloud](https://github.com/pripostre1-cloud)
  - 서명 승인 (Approvers): [pripostre1-cloud](https://github.com/pripostre1-cloud)

## 빌드

필요한 것: Windows 10/11 x64, [Rust](https://rustup.rs/)(`winget install Rustlang.Rustup`),
Visual Studio Build Tools의 C++ 도구(`winget install Microsoft.VisualStudio.2022.BuildTools`, CMake 포함 — 소리용 libopus를 빌드).

- **`build-rust.bat`** → `dist\Deullak.exe`
  (빌드 폴더는 `%LOCALAPPDATA%\RemoteBuild` — CMake가 한글 경로를 못 다뤄서)
- **`build-installer.bat`** → `dist\Deullak-Setup-<버전>.exe` ([Inno Setup 6](https://jrsoftware.org/isinfo.php) 필요: `winget install JRSoftware.InnoSetup --scope user`)
- 아이콘을 바꾸려면 `installer\deullak-icon.png`(512×512)를 바꾸고 `py -3.15 installer\make_icon.py`를 실행합니다(Python 3.15).
- 리눅스용 중계 서버 (정적 링크, 다른 도구 없이 Rust에 들어 있는 `rust-lld`로):
  `rustup target add x86_64-unknown-linux-musl` 후 `rust\`에서 `CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld`로
  `cargo build --release -p relay --bin deullak-relay --target x86_64-unknown-linux-musl` (ARM은 `aarch64-unknown-linux-musl`).

## 구조

```
rust/                       Rust workspace
  crates/app/     Deullak.exe (main.rs: 메인 창 mainwin.rs, 원격 화면 창, 호스팅 엔진 모드)
  crates/viewer/  원격 화면 창: Media Foundation GPU 디코더 → Direct3D 11, 소리(WASAPI), 입력, 클립보드, 설정 저장(store.rs)
  crates/host/    호스트 엔진: DXGI 화면 캡처 → GPU에서 NV12 → NVENC(또는 Media Foundation 하드웨어 인코더),
                  WASAPI 소리(Opus/PCM), SendInput 입력, HTTPS/WebSocket 서버, Windows 서비스·제어 파이프, 설치
  crates/relay/   중계 서버와 손잡기 (Windows·리눅스 공통): bin deullak-relay
relay-server/               install.sh — 리눅스 서버에 중계 서버를 systemd 서비스로 설치
web/                        브라우저 뷰어 (호스트 exe 안에 들어감)
installer/                  설치 프로그램(deullak.iss), 아이콘
release-notes/              버전마다 릴리스 페이지 설명 (프로그램 소개, 받을 파일, 바뀐 점)
```

## 제한 사항

- 호스트와 원격 화면 창은 Windows 전용입니다. 브라우저 접속은 어느 기기든 됩니다.
- **스마트 앱 컨트롤**은 코드 서명된 빌드가 나올 때까지 서명 없는 `Deullak.exe`와 설치 프로그램을 막을 수 있어서, 그런 PC에서는
  호스팅은 물론 들락 실행 자체가 안 될 수 있습니다. 웹 브라우저로 접속하는 것은 됩니다(같은 네트워크·VPN·내 중계 서버).
- 직접 연결(P2P)은 일부 통신사·회사 네트워크(NAT)에서는 안 되고, 그때는 중계 서버를 거칩니다.
  브라우저로 중계 서버를 거쳐 접속할 때도 직접 연결 없이 중계 서버를 거칩니다.
- 브라우저 뷰어의 UDP(QUIC) 전송은 직접 접속(같은 네트워크·VPN)과 WebTransport를 지원하는 브라우저(Chrome·Edge 등)에서만 됩니다. 중계 서버를 거치면 TCP로 보냅니다.
- 하드웨어 인코더: NVIDIA는 NVENC를 바로 쓰고, AMD·인텔은 각자의 Media Foundation 인코더를 씁니다(AMD 내장 그래픽에서 시험).
  하드웨어 인코더가 전혀 없으면(가상 머신 등) Windows에 들어 있는 H.264 소프트웨어 인코더로 보냅니다(더 느림).

## 라이선스

[MIT](LICENSE)
