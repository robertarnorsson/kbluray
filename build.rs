//! Links the static C libraries in native/windows (scripts/build-deps.sh) into the exe, and
//! gives it its icon (assets/kbluray.ico) and version info, as a .res file written here
//! (MSVC's linker takes one as it is), so no resource compiler is needed.
use std::path::Path;

fn main() {
    let root = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let native = Path::new(&root).join("native").join("windows");
    println!("cargo:rustc-link-search=native={}", native.display());
    for lib in ["kbdec", "avformat", "avcodec", "avfilter", "swresample", "avutil", "bluray", "freetype"] {
        println!("cargo:rustc-link-lib=static={lib}");
    }
    // What they call in Windows (FFmpeg's and libbluray's pkg-config Libs.private).
    for lib in ["bcrypt", "ole32", "user32", "gdi32", "advapi32", "shell32"] {
        println!("cargo:rustc-link-lib=dylib={lib}");
    }
    println!("cargo:rerun-if-changed=native/windows");

    let ico = std::fs::read(Path::new(&root).join("assets").join("kbluray.ico")).expect("assets/kbluray.ico");
    let res = Path::new(&std::env::var("OUT_DIR").unwrap()).join("kbluray.res");
    std::fs::write(&res, resources(&ico, env!("CARGO_PKG_VERSION"))).unwrap();
    println!("cargo:rustc-link-arg-bins={}", res.display());
    println!("cargo:rerun-if-changed=assets/kbluray.ico");
}

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_VERSION: u16 = 16;
const RT_MANIFEST: u16 = 24;

/// A console program, so that a terminal waits for it and shows --help, but one that gets
/// no console of its own when started from Explorer (Windows 11 24H2 on; before that, one
/// shows until main's leave_console).
const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <consoleAllocationPolicy xmlns="http://schemas.microsoft.com/SMI/2024/WindowsSettings">detached</consoleAllocationPolicy>
    </windowsSettings>
  </application>
</assembly>"#;

/// A .res file: the icon's images, its group (resource 1, which window.rs loads), and the
/// version info Explorer's Details and Task Manager show.
fn resources(ico: &[u8], version: &str) -> Vec<u8> {
    let mut res = resource(0, 0, &[]); // the empty first entry that marks a 32-bit .res
    let u16_at = |at: usize| u16::from_le_bytes([ico[at], ico[at + 1]]);
    let u32_at = |at: usize| u32::from_le_bytes(ico[at..at + 4].try_into().unwrap());
    let count = u16_at(4);
    let mut group = vec![0, 0, 1, 0];
    group.extend(count.to_le_bytes());
    for i in 0..count {
        let entry = 6 + 16 * i as usize;
        let (size, offset) = (u32_at(entry + 8) as usize, u32_at(entry + 12) as usize);
        res.extend(resource(RT_ICON, i + 1, &ico[offset..offset + size]));
        group.extend(&ico[entry..entry + 12]); // as in the .ico, then the image's resource id
        group.extend((i + 1).to_le_bytes());
    }
    res.extend(resource(RT_GROUP_ICON, 1, &group));
    res.extend(resource(RT_VERSION, 1, &version_info(version)));
    res.extend(resource(RT_MANIFEST, 1, MANIFEST.as_bytes()));
    res
}

/// One resource: its header (numeric type and name, neutral language) and data, padded.
fn resource(kind: u16, name: u16, data: &[u8]) -> Vec<u8> {
    let mut r = Vec::new();
    r.extend((data.len() as u32).to_le_bytes());
    r.extend(32u32.to_le_bytes()); // the header's size
    for id in [kind, name] {
        r.extend(0xFFFFu16.to_le_bytes());
        r.extend(id.to_le_bytes());
    }
    r.extend([0; 16]); // data version, memory flags, language, version, characteristics
    r.extend(data);
    pad(&mut r);
    r
}

fn pad(bytes: &mut Vec<u8>) {
    bytes.resize(bytes.len().next_multiple_of(4), 0);
}

fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()
}

/// A VS_VERSIONINFO node: length, value length (in characters for text), type, key, value,
/// children, each part 4-byte aligned.
fn node(key: &str, value: &[u8], text: bool, children: &[Vec<u8>]) -> Vec<u8> {
    let value_length = if text { value.len() / 2 } else { value.len() };
    let mut n = vec![0, 0];
    n.extend((value_length as u16).to_le_bytes());
    n.extend((text as u16).to_le_bytes());
    n.extend(utf16(key));
    pad(&mut n);
    n.extend(value);
    for child in children {
        pad(&mut n);
        n.extend(child);
    }
    let length = n.len() as u16;
    n[..2].copy_from_slice(&length.to_le_bytes());
    n
}

fn version_info(version: &str) -> Vec<u8> {
    let parts: Vec<u32> = version.split('.').map(|n| n.parse().unwrap()).collect();
    let (ms, ls) = ((parts[0] << 16) | parts[1], parts[2] << 16);
    // VS_FIXEDFILEINFO: signature, structure version, file and product version, flags mask,
    // flags, OS (Windows NT), type (an app), subtype, date.
    let fixed: Vec<u8> = [0xFEEF04BD, 0x10000, ms, ls, ms, ls, 0x3F, 0, 0x40004, 1, 0, 0, 0].iter().flat_map(|n: &u32| n.to_le_bytes()).collect();
    let strings = [
        ("FileDescription", "KBluRay"),
        ("ProductName", "KBluRay"),
        ("FileVersion", version),
        ("ProductVersion", version),
        ("InternalName", "kbluray"),
        ("OriginalFilename", "kbluray.exe"),
        ("LegalCopyright", "Copyright (c) 2026 robertarnorsson, MIT licence"),
    ];
    let strings: Vec<Vec<u8>> = strings.iter().map(|(key, value)| node(key, &utf16(value), true, &[])).collect();
    let table = node("040904b0", &[], true, &strings); // US English, Unicode
    let translation = node("Translation", &[0x09, 0x04, 0xB0, 0x04], false, &[]);
    node("VS_VERSION_INFO", &fixed, false, &[node("StringFileInfo", &[], true, &[table]), node("VarFileInfo", &[], true, &[translation])])
}
