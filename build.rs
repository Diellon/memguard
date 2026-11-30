//! Embeds the icons, the version info and the application manifest (asInvoker, Windows
//! 10/11, per-monitor DPI, common controls v6) for both the MSVC and GNU toolchains.

use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=assets");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let root = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    // Forward slashes: RC string escapes would eat Windows backslashes.
    let asset = |f: &str| {
        Path::new(&root)
            .join("assets")
            .join(f)
            .display()
            .to_string()
            .replace('\\', "/")
    };
    let version = std::env::var("CARGO_PKG_VERSION").unwrap();
    let mut nums = version
        .split(['.', '-'])
        .map(|n| n.parse::<u16>().unwrap_or(0));
    let [major, minor, patch] = [(); 3].map(|_| nums.next().unwrap_or(0));
    let rc = format!(
        r#"
1 ICON "{app}"
2 ICON "{ok}"
3 ICON "{moderate}"
4 ICON "{low}"
5 ICON "{critical}"
1 24 "{manifest}"
1 VERSIONINFO
FILEVERSION {major},{minor},{patch},0
PRODUCTVERSION {major},{minor},{patch},0
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "CompanyName", "Diellon"
      VALUE "FileDescription", "MemGuard"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "memguard"
      VALUE "LegalCopyright", "MIT License"
      VALUE "OriginalFilename", "memguard.exe"
      VALUE "ProductName", "MemGuard"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#,
        app = asset("memguard.ico"),
        ok = asset("tray-ok.ico"),
        moderate = asset("tray-moderate.ico"),
        low = asset("tray-low.ico"),
        critical = asset("tray-critical.ico"),
        manifest = asset("memguard.manifest"),
    );
    let out = Path::new(&std::env::var("OUT_DIR").unwrap()).join("memguard.rc");
    std::fs::write(&out, rc).unwrap();
    embed_resource::compile(&out, embed_resource::NONE)
        .manifest_required()
        .unwrap();
}
