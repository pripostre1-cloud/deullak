<p align="center"><img src="installer/deullak-icon.png" width="128" alt="들락 아이콘"></p>

<p align="center"><a href="README.md">English</a> · <b>한국어</b></p>

# 들락 (Deullak)

내 컴퓨터를 수시로 편하게 드나드는 개인용 경량 원격 제어 프로그램 (Windows).
*A lightweight personal remote desktop tool for effortless drop-ins.*

- **연결**: 다른 PC의 화면을 보고 조작합니다. 영상은 GPU에서 디코딩해 바로 그려서 지연이 짧습니다(같은 집 와이파이에서 약 8~14ms).
- **이 PC 호스팅**: 이 PC를 다른 기기에서 볼 수 있게 합니다. 설치 없이 바로 하거나, 설치해서 PC를 켜면 자동으로 시작하게 합니다. 잠금 화면과 관리자 확인 창(UAC)도 원격에서 다룰 수 있습니다.
- **브라우저로도 접속**: 휴대폰·태블릿은 프로그램 없이 브라우저로 접속합니다.
- 소리, 클립보드(글자·파일 복사·붙여넣기), 파일 보내기·받기, 여러 모니터, 원격 해상도 바꾸기, 원격 커서 모양.
- 같은 네트워크나 Tailscale 같은 VPN에서는 기기끼리 직접 연결하고, **인터넷 너머는 내가 운영하는 중계 서버**를 거쳐 호스트의 ID로
  연결합니다(공유기 설정 없음, 중계 서버는 지나가는 내용을 볼 수 없음).

화면은 한국어와 영어로 나옵니다. Windows 표시 언어를 따르고(웹 뷰어는 브라우저 언어), 메인 창의 **설정 → 언어**에서 바꿀 수 있습니다.

## 설치

[Releases](../../releases)에서 받습니다.

- **`Deullak.exe`** (설치 필요 없음): 접속과 이 PC 호스팅(아래 참고)을 다 하는 파일 하나. 받아서 바로 실행하면 됩니다.
- **`Deullak-Setup-<버전>.exe`** (설치 프로그램): `Deullak.exe`를 `C:\Program Files\Deullak`에 설치하고 시작 메뉴에 "들락"을 만듭니다.
  이 PC를 늘 호스트로 쓰려면 설치할 때 **이 PC 호스팅**을 고르세요(나중에 메인 창에서 설치해도 됩니다).
- **`deullak-relay-linux-x86_64` / `-arm64`, `deullak-relay-install.sh`**: 내 리눅스 서버에 올리는 중계 서버([인터넷 너머 연결](#인터넷-너머-연결-중계-서버) 참고).

> 아직 코드 서명이 없어서, **스마트 앱 컨트롤**(새 Windows 11 PC 일부에서 기본으로 켜짐)이 `Deullak.exe`와 설치 프로그램을 막을 수 있습니다.
> 서명 없는 파일을 하나하나 따로 판단하기 때문에, 실행되는지가 릴리스마다 달라질 수 있습니다. 그런 PC에서는 **웹 브라우저**로
> 접속하세요(같은 네트워크 또는 VPN). 코드 서명은 [아래](#코드-서명-정책-code-signing-policy)를 참고하세요.

## 사용법

### 이 PC를 호스트로 (접속 받기)

들락을 열고 **이 PC 호스팅** 탭. 두 가지 방법이 있습니다.

**설치 없이 지금 호스팅** — 잠깐 쓸 PC에서 (어느 폴더의 `Deullak.exe`든, 예를 들어 다운로드 폴더에서 바로).
1. **지금 호스팅 시작**을 누릅니다. 이번에만 쓰는 접속 비밀번호를 만들어 탭에 보여 줍니다(**새로 만들기**·**직접 정하기**로 바꿈).
2. 탭에 나오는 **접속 주소**(예: `192.168.0.2:8443`)와 그 비밀번호로 다른 기기에서 접속합니다.
3. 창이 열려 있는 동안만 호스팅합니다. **호스팅 끝내기**를 누르거나 창을 닫으면 끝납니다.

- 기본은 일반 권한으로 돌아서 잠금 화면과 관리자 확인 창(UAC)은 보거나 다룰 수 없습니다.
  처음에 Windows 방화벽이 들락을 허용할지 물으면 **허용**을 누르세요(일반 사용자 계정이면 관리자 비밀번호가 필요합니다).
- **잠금 화면과 관리자 확인 창(UAC)도 원격에서 다루기**를 고르면 관리자 확인을 한 번 받아서, 창이 열려 있는 동안
  임시 서비스(`DeullakHost`, SYSTEM 권한)로 돌고, 끝내면 그 서비스와 방화벽 규칙을 지웁니다.

**이 PC 호스팅 설치** — 늘 접속할 내 PC에서.
1. **이 PC 호스팅 설치**(관리자 확인)를 누르고 **접속 비밀번호**를 정합니다(8자 이상).
2. 탭에 나오는 **접속 주소**를 다른 기기에서 씁니다.

설치한 호스트는 Windows 서비스 `DeullakHost`로 PC를 켜면 자동으로 시작하고, 지금 화면에 연결된 세션에 SYSTEM 권한으로
호스트를 띄웁니다. 그래서 로그인 화면·잠금 화면·UAC 창까지 보이고 조작할 수 있습니다. 같은 탭에서 켜기/끄기, 비밀번호 바꾸기,
PC를 켜면 자동 시작, 다시 시작, 최근 로그 보기를 할 수 있습니다(관리자 계정에서).

### 다른 PC에 접속하기

1. 들락을 열고 **연결** 탭 → **호스트 추가** → 주소(예: `192.168.0.2:8443`)와 이름.
2. **연결** → 처음에는 호스트의 인증서를 확인하고(자체 서명 인증서, 지문을 저장해서 다음부터는 그 인증서일 때만 접속) 비밀번호를 넣습니다.
3. 원격 화면 창이 열립니다. 한 번 로그인하면 7일 동안 다시 묻지 않습니다.

**설정** 탭에서 원격 화면 기본값(FPS·화질·코덱·소리·시스템 키·수직 동기·통계)과 화면 언어를 정합니다.

### 휴대폰·태블릿 (브라우저)

브라우저에서 `https://<호스트 주소>:<포트>` 를 엽니다. 자체 서명 인증서라서 처음에는 경고가 뜨니 **고급 → 계속**을 누르세요.
HTTPS로 접속해야 하드웨어 디코딩(WebCodecs)과 소리가 됩니다.
터치: 탭 = 클릭, 끌기 = 드래그, 길게 누르기 = 우클릭, 두 손가락 = 스크롤.

### 인터넷 너머 연결 (중계 서버)

다른 네트워크의 PC에 공유기 설정 없이 들어가려면 **중계 서버**를 직접 돌립니다. 늘 켜져 있는 서버(예: Oracle Cloud 무료 VM,
저렴한 VPS)에 올리는 작은 프로그램입니다. 호스트는 중계 서버에 바깥으로 연결해서 **ID**로 등록해 두고, 그 ID로 접속하는 기기를
중계 서버가 호스트와 이어 줍니다. 그 안은 지금과 같은 TLS 연결(호스트 인증서 확인)이라 중계 서버는 암호화된 바이트만 넘겨줍니다.
들락에 다른 사람의 중계 서버는 들어 있지 않습니다 — 각자 자기 것을 씁니다.

1. **서버** (리눅스): Releases에서 `deullak-relay-linux-x86_64`(ARM 서버면 `-arm64`)와 `deullak-relay-install.sh`를 받아서
   ```sh
   mv deullak-relay-linux-x86_64 deullak-relay
   sudo sh deullak-relay-install.sh <서버 공인 IP 또는 이름>
   ```
   systemd 서비스(포트 8444)로 설치되고 **연결 문자열** `주소:8444#키`가 나옵니다.
   클라우드 쪽 방화벽(예: Oracle 보안 목록)에서도 8444 포트(TCP·UDP)를 열어 주세요.
   또는 늘 켜 두는 Windows PC(호스팅 설치됨)에서 **설정 → 이 PC를 중계 서버로**를 켜도 됩니다(공유기 포트포워딩 필요).
2. **각 기기**: 들락 → **설정 → 인터넷 너머 연결** → 연결 문자열 붙여 넣기 → **저장** (**연결 시험**으로 확인).
   연결 문자열에는 중계 키가 들어 있으니 내 기기에만 넣으세요(키는 언제든 새로 만들 수 있음).
3. **호스트**: **이 PC 호스팅** 탭에 **ID `123 456 789`** 가 나옵니다(설치하든 안 하든 같은 PC면 같은 ID).
4. **접속**: **호스트 추가** → 주소 대신 그 ID → **연결**.

**직접 연결.** ID로 접속하면 원격 화면 창이 먼저 호스트와 직접 이어 봅니다. 중계 서버는 두 기기가 서로를 찾게 도와주기만 하고
(UDP 구멍 뚫기), 화면은 두 기기 사이를 QUIC으로 바로 오갑니다. 그 안은 늘 쓰던 TLS 연결 그대로라(호스트 인증서 확인) 보안은
같습니다. 중계를 거치면 서버까지 왕복한 만큼 지연이 늘지만 직접 연결은 그만큼 짧습니다(휴대폰 데이터로 한국의 호스트에 접속한
시험에서 직접 약 30ms, 오사카 중계 서버를 거치면 90~100ms). 공유기·통신사 때문에 안 되면 3초쯤 뒤 중계로 붙습니다.
지금 어느 길인지는 통계에 나옵니다(**경로 직접(P2P)** / **경로 중계**). 늘 중계를 쓰려면 **설정 → 인터넷 너머 연결 → 연결 방식**.

브라우저 인터넷 접속은 다음에 추가할 예정입니다. 중계 서버 없이 [Tailscale](https://tailscale.com/) 같은 VPN을 써도 됩니다
(호스트의 `100.x.x.x` 주소로 접속). 호스트 포트 자체를 인터넷에 여는 것은 위험합니다.

## 원격 화면 창

- **설정 막대**: 창 위쪽 가운데의 **▾ 설정**을 누르면 열립니다. 모니터, FPS, 화질, 코덱, 특수키, 시스템 키, 마우스(데스크톱/게임), 소리, 수직 동기, 통계, 전체화면, 연결 끊기.
- **단축키** (모두 **Ctrl+Alt+Shift** +)

  | 키 | 동작 |
  |---|---|
  | K | 시스템 키 원격 ↔ 이 기기 (Win, Alt+Tab, Alt+F4 등) |
  | S | 통계 보이기/숨기기 |
  | F | 전체화면 |
  | M | 게임 마우스 (마우스를 잠그고 이동량을 보냄) |
  | V | 수직 동기 (기본 꺼짐 = 지연 최소) |
  | C | 코덱 바꾸기 (H.264 → H.265 → AV1) |
  | ↑ / ↓ | 화질 올리기/내리기 |
  | 1~9 | 모니터 고르기 |
  | L | 원격 PC 화면 잠금 |
  | Q | 종료 |

- **클립보드**: 자동으로 주고받습니다. 탐색기에서 파일·폴더를 복사(Ctrl+C)하면 상대 PC로 보내 두었다가 그 PC 클립보드에 넣습니다 → 상대 PC 탐색기에서 붙여넣기(Ctrl+V). 합계 2GB·5000개까지.
- **화질은 연결에 맞춰 저절로 조절됩니다**: 설정한 화질이 상한입니다. 호스트는 프레임이 얼마나 빨리 확인되는지를 보고, 회선이
  못 따라오면 비트레이트를 내리고(지연이 쌓이지 않게 프레임은 건너뜀) 회선이 풀리면 다시 올립니다. 휴대폰 망에서 몇 초마다
  생기는 짧은 멈춤은 무시합니다 — 화질을 낮춰 봐도 그대로면 회선 자체의 흔들림으로 보고 화질을 되돌립니다. 지금 쓰는
  비트레이트는 통계에 나옵니다.
- **코덱**: H.264는 Windows에 들어 있습니다. H.265와 AV1은 접속하는 기기에 Microsoft Store의 *HEVC Video Extensions*, *AV1 Video Extension*이 있어야 합니다.
- Ctrl+Alt+Del은 Windows 구조상 보낼 수 없습니다. 특수키 메뉴의 작업 관리자를 쓰세요.

## 보안

- 접속 비밀번호는 scrypt 해시로만 저장합니다. 로그인이 10분 안에 5번 틀리면 그 주소는 잠깁니다. 한 번에 한 기기만 접속합니다.
- 통신은 TLS(HTTPS/WSS)로 암호화합니다. 들락 메인 창은 호스트 인증서의 지문을 저장해서 다른 인증서면 다시 확인받습니다.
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
- 아이콘을 바꾸려면 `installer\deullak-icon.png`(512×512)를 바꾸고 `python installer\make_icon.py`.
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
  호스팅은 물론 들락 실행 자체가 안 될 수 있습니다. 웹 브라우저로 접속하는 것은 됩니다(같은 네트워크·VPN).
- 브라우저는 아직 인터넷 너머로 접속할 수 없습니다(같은 네트워크·VPN만). 직접 연결은 일부 통신사·회사 네트워크(NAT)에서는
  안 되고, 그때는 중계 서버를 거칩니다.
- 브라우저 뷰어의 UDP(WebTransport) 전송은 아직 새 호스트에서 지원하지 않습니다(TCP로 자동 전환).
- 하드웨어 인코더: NVIDIA는 NVENC를 바로 쓰고, AMD·인텔은 각자의 Media Foundation 인코더를 씁니다(AMD 내장 그래픽에서 시험).
  하드웨어 인코더가 전혀 없으면(가상 머신 등) Windows에 들어 있는 H.264 소프트웨어 인코더로 보냅니다(더 느림).

## 라이선스

[MIT](LICENSE)
