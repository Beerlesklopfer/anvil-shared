// SPDX-FileCopyrightText: 2025-2026 Jörg Bernau <blacksmith@forgeiec.io>
// SPDX-License-Identifier: Apache-2.0
//! Rechnet CMake dasselbe wie wir?
//!
//! Die Kennung entsteht an vier Stellen, und CMake kann diese Rechnung nicht
//! teilen — dort gibt es kein Rust. Also wird sie dort nachgebaut, und dieser
//! Nachweis misst, dass beide Nachbauten uebereinstimmen. Ohne ihn faellt ein
//! Auseinanderlaufen erst auf, wenn ein Anwender eine ABI-Warnung sieht, die
//! keine ist.
//!
//! Uebersprungen, wenn kein cmake vorhanden ist — der Nachweis soll einen Bau
//! ohne cmake nicht scheitern lassen.
use std::process::Command;

#[test]
fn cmake_rechnet_dasselbe() {
    if Command::new("cmake").arg("--version").output().is_err() {
        eprintln!("cmake missing — congruence check skipped");
        return;
    }
    let dir = std::env::temp_dir().join("anvil-abi-kongruenz");
    std::fs::create_dir_all(&dir).unwrap();

    // Ein Header mit allem, was die Normalisierung treffen muss.
    let hdr = dir.join("probe.h");
    std::fs::write(
        &hdr,
        concat!(
            "/* Blockkommentar\n   ueber Zeilen */\n",
            "int  anvil_publish( unsigned int  id );  // Zeilenkommentar\n",
            "\t/*noch einer*/  int anvil_take(void);\n",
        ),
    )
    .unwrap();

    let script = dir.join("abi.cmake");
    std::fs::write(
        &script,
        r#"
file(READ "${HDR}" src)
string(REGEX REPLACE "/\\*([^*]|\\*[^/])*\\*/" "" src "${src}")
string(REGEX REPLACE "//[^\n]*" "" src "${src}")
string(REGEX REPLACE "[ \t\r\n]" "" src "${src}")
string(SHA256 h "${src}")
string(SUBSTRING "${h}" 0 16 h16)
message("${h16}")
"#,
    )
    .unwrap();

    let out = Command::new("cmake")
        .arg(format!("-DHDR={}", hdr.display()))
        .arg("-P")
        .arg(&script)
        .output()
        .expect("cmake -P");
    let von_cmake = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let von_uns = anvil_abi::abi_id(&std::fs::read(&hdr).unwrap());

    assert_eq!(
        von_cmake, von_uns,
        "CMake and Rust compute different ABI ids — \
         exactly that must not happen"
    );
}
