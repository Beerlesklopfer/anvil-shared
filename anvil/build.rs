// Die ABI-Kennung des anvil_wrapper — abgeleitet aus der DEKLARATION selbst.
//
// ── Warum nicht aus git ─────────────────────────────────────────────────────
//
// Bis zum 30.08.2026 stand hier `git rev-parse --short HEAD`. Das ist der Stand
// des REPOS, nicht der der Schnittstelle, und daraus folgen beide Fehler:
//
//   * Ein Commit anderswo im Repo verschiebt den Wert, obwohl der Wrapper
//     unveraendert ist → FALSCHER ALARM. Genau so gemessen: zwei Programme aus
//     identischem Wrapper trugen `d74135d` und `ac24b39`, nur weil sie zu
//     verschiedenen Zeitpunkten gebaut wurden.
//   * Wer den Wrapper aendert, ohne zu committen, behaelt den alten Wert →
//     FALSCHES SCHWEIGEN. Und das ist der Fall, fuer den die Pruefung da ist.
//
// Und praktisch: ein Maintainer, der morgen EINE Bruecke baut, bekaeme
// zwangslaeufig einen anderen Wert als das anvild von letzter Woche.
//
// ── Woraus stattdessen ──────────────────────────────────────────────────────
//
// Aus `anvil_iox_wrapper.h` — der C-ABI-Deklaration. Gleicher Header, gleicher
// Wert, egal wer wann wo baut. Geaenderter Header, anderer Wert, auch ohne
// Commit.
//
// NORMALISIERT: Kommentare und Leerraum fallen vorher weg. Sonst loeste ein
// berichtigter Tippfehler im Kommentar einen ABI-Alarm aus — und eine Warnung,
// die grundlos kommt, wird nicht mehr gelesen.
//
// Die `.cpp` bleibt aussen vor: eine Aenderung an der Umsetzung bricht keine
// ABI, und sie mitzuzaehlen erzeugte wieder Alarm ohne Anlass.
//
// ── Woher der Header kommt ──────────────────────────────────────────────────
//
// Im Entwicklungsbaum aus `../anvil_wrapper/`. Wer ausserhalb baut, findet ihn
// unter /usr/include/forgeiec/ — ein Symlink, den das Paket-Postinst und
// deploy.* auf `core/anvil_wrapper/` legen (die Fassung, gegen die der erzeugte
// PLC-Makefile wirklich uebersetzt).
use std::path::PathBuf;

/// Kommentare und Leerraum entfernen — der Rest IST die Schnittstelle.
///
/// Bewusst kein C-Parser: der koennte sich vertun und dann an der falschen
/// Stelle schweigen. Diese Normalisierung kann im schlimmsten Fall zu viel
/// stehen lassen (ein Alarm zu viel), nie zu wenig.
fn normalize(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len());
    let mut i = 0usize;
    while i < src.len() {
        // /* … */
        if src[i] == b'/' && i + 1 < src.len() && src[i + 1] == b'*' {
            i += 2;
            while i + 1 < src.len() && !(src[i] == b'*' && src[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(src.len());
            continue;
        }
        // // … bis Zeilenende
        if src[i] == b'/' && i + 1 < src.len() && src[i + 1] == b'/' {
            while i < src.len() && src[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Jeder Leerraum faellt weg — auch der zwischen Bezeichnern. Fuer den
        // VERGLEICH genuegt das: es geht um Gleichheit, nicht um Lesbarkeit.
        if !src[i].is_ascii_whitespace() {
            out.push(src[i]);
        }
        i += 1;
    }
    out
}

/// FNV-1a, 64 Bit. Kein Kryptohash noetig — es geht um Gleichheit, nicht um
/// Faelschungssicherheit. Ohne Abhaengigkeit und in jeder Sprache in zehn
/// Zeilen nachbaubar; genau das brauchen wir, weil CMake und die tongs-build.rs
/// denselben Wert rechnen muessen.
fn fnv1a64(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in data {
        h ^= *b as u64;
        // FNV-Prime = 0x100000001b3. Die Gruppierung ist heikel: ein
        // `0x1000_0000_01b3` hat EINE NULL ZU VIEL und ergibt einen anderen,
        // aber voellig plausibel aussehenden Hash. Genau daran ist die erste
        // Fassung gescheitert — aufgefallen nur, weil eine zweite Umsetzung
        // danebengerechnet hat.
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());

    // Baum zuerst, dann die installierte Schnittstelle.
    let candidates = [
        manifest.parent().map(|p| p.join("anvil_wrapper/anvil_iox_wrapper.h")),
        Some(PathBuf::from("/usr/include/forgeiec/anvil_iox_wrapper.h")),
    ];
    let header = candidates.into_iter().flatten().find(|p| p.is_file());

    let abi = match header {
        Some(ref h) => match std::fs::read(h) {
            Ok(bytes) => format!("{:016x}", fnv1a64(&normalize(&bytes))),
            Err(_) => "unknown".to_string(),
        },
        None => "unknown".to_string(),
    };
    println!("cargo:rustc-env=ANVIL_WRAPPER_GIT_SHA={abi}");

    // EINE Datei — das beachtet cargo zuverlaessig. Die frueheren
    // rerun-if-changed auf Verzeichnisse und git-Ref-Dateien taten es nicht:
    // eine Aenderung an dieser build.rs loeste keinen Neubau aus, und die alte
    // Kennung blieb still eingebacken.
    if let Some(h) = header {
        println!("cargo:rerun-if-changed={}", h.display());
    }
    println!("cargo:rerun-if-changed=build.rs");
}
