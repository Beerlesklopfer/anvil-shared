// SPDX-FileCopyrightText: 2025-2026 Jörg Bernau <blacksmith@forgeiec.io>
// SPDX-License-Identifier: Apache-2.0
//! Die ABI-Kennung des anvil_wrapper.
//!
//! ── Warum es dieses Crate gibt ──────────────────────────────────────────────
//!
//! Die Kennung wird an VIER Stellen gebraucht: von `shared/anvil` (anvild,
//! tongs-modbustcp), von den drei `tongs-*/build.rs` und von
//! `cmake/GenerateVersion.cmake` (Editor). Vier Nachbauten derselben Rechnung
//! sind vier Gelegenheiten, sich zu vertun — und ein Vertun faellt hier nicht
//! auf: der Hash sieht immer plausibel aus.
//!
//! Genau das ist am 30.08.2026 passiert. Die erste Fassung schrieb das
//! FNV-Prime als `0x1000_0000_01b3` statt `0x100_0000_01b3` — eine Null zu
//! viel. Bemerkt wurde es nur, weil eine zweite Umsetzung danebengerechnet
//! hat.
//!
//! Die Rust-Seite teilt sich deshalb DIESE eine Rechnung. CMake muss sie
//! nachbauen (dort geht kein Rust), aber nur EINMAL — und
//! `tests/kongruenz.rs` misst, dass beide dasselbe liefern.
//!
//! ── Warum SHA-256 ───────────────────────────────────────────────────────────
//!
//! Nicht wegen Faelschungssicherheit — es geht um Gleichheit. Sondern weil
//! JEDE beteiligte Sprache es von Haus aus kann: CMake per `string(SHA256)`,
//! Rust per `sha2` (liegt ohnehin im Abhaengigkeitsbaum). FNV-1a waere in Rust
//! bequemer, verlangte in CMake aber 64-Bit-Multiplikation mit Ueberlauf.

use sha2::{Digest, Sha256};

/// Kommentare und Leerraum entfernen — der Rest IST die Schnittstelle.
///
/// BEWUSST KEIN C-PARSER. Der koennte sich vertun und dann an der falschen
/// Stelle schweigen. Diese Normalisierung laesst im Zweifel zu VIEL stehen:
/// ein Alarm zu viel, nie einer zu wenig.
pub fn normalize(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len());
    let mut i = 0usize;
    while i < src.len() {
        if src[i] == b'/' && i + 1 < src.len() && src[i + 1] == b'*' {
            i += 2;
            while i + 1 < src.len() && !(src[i] == b'*' && src[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(src.len());
            continue;
        }
        if src[i] == b'/' && i + 1 < src.len() && src[i + 1] == b'/' {
            while i < src.len() && src[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nur ASCII-Leerraum, exakt wie das CMake-Muster "[ \t\r\n]".
        if !matches!(src[i], b' ' | b'\t' | b'\r' | b'\n') {
            out.push(src[i]);
        }
        i += 1;
    }
    out
}

/// Die Kennung: 16 Hexstellen, also die ersten 64 Bit des SHA-256.
///
/// Gekuerzt, weil sie in Logzeilen und Fehlermeldungen lesbar bleiben soll —
/// 64 Bit reichen bei weitem, um zwei Staende derselben Datei zu unterscheiden.
pub fn abi_id(src: &[u8]) -> String {
    let digest = Sha256::digest(normalize(src));
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// Die Kennung einer Headerdatei. `None`, wenn sie nicht lesbar ist — der
/// Aufrufer entscheidet, ob das ein Fehler ist oder "unknown".
pub fn abi_id_of_file(path: &std::path::Path) -> Option<String> {
    std::fs::read(path).ok().map(|b| abi_id(&b))
}
