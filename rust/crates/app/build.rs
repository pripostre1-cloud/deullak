//! Deullak.exe / Deullak-Viewer.exe에 아이콘과 버전 정보를 넣는다 (탐색기·작업 관리자·시작 메뉴에 보임).
//! 아이콘은 installer\deullak.ico (installer\make_icon.py가 deullak-icon.png로 만든 것).

use std::path::PathBuf;

fn main() {
    let ico_src = PathBuf::from("../../../installer/deullak.ico");
    println!("cargo:rerun-if-changed={}", ico_src.display());
    println!("cargo:rerun-if-changed=build.rs");
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    // (rc.exe가 한글 경로를 못 읽을 수 있어서 빌드 폴더로 복사해서 쓴다)
    let ico = out.join("deullak.ico");
    std::fs::copy(&ico_src, &ico).expect("installer/deullak.ico");
    let ver = std::env::var("CARGO_PKG_VERSION").expect("version");
    let n: Vec<u32> = ver.split('.').map(|x| x.parse().unwrap_or(0)).chain(std::iter::repeat(0)).take(4).collect();
    let nums = format!("{},{},{},{}", n[0], n[1], n[2], n[3]);
    for (bin, desc) in [("Deullak", "들락"), ("Deullak-Viewer", "들락 (접속 전용)")] {
        let rc = out.join(format!("{bin}.rc"));
        let text = format!(
            r#"#pragma code_page(65001)
1 ICON "{ico}"
1 VERSIONINFO
FILEVERSION {nums}
PRODUCTVERSION {nums}
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "041204b0"
    BEGIN
      VALUE "FileDescription", "{desc}"
      VALUE "FileVersion", "{ver}"
      VALUE "InternalName", "{bin}"
      VALUE "OriginalFilename", "{bin}.exe"
      VALUE "ProductName", "Deullak"
      VALUE "ProductVersion", "{ver}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x412, 1200
  END
END
"#,
            ico = ico.display().to_string().replace('\\', "/"),
        );
        std::fs::write(&rc, text).expect("rc");
        embed_resource::compile_for(&rc, [bin], embed_resource::NONE).manifest_optional().expect("리소스 컴파일");
    }
}
