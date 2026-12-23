// SPDX-FileCopyrightText: 2025-2026 Jörg Bernau <blacksmith@forgeiec.io>
// SPDX-License-Identifier: Apache-2.0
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

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());

    // Baum zuerst, dann die installierte Schnittstelle. Der Symlink unter
    // /usr/include/forgeiec zeigt auf core/anvil_wrapper/ — die Fassung, gegen
    // die der erzeugte PLC-Makefile wirklich uebersetzt.
    let candidates = [
        manifest
            .parent()
            .map(|p| p.join("anvil_wrapper/anvil_iox_wrapper.h")),
        Some(PathBuf::from("/usr/include/forgeiec/anvil_iox_wrapper.h")),
    ];
    let header = candidates.into_iter().flatten().find(|p| p.is_file());

    let abi = header
        .as_deref()
        .and_then(anvil_abi::abi_id_of_file)
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=ANVIL_WRAPPER_GIT_SHA={abi}");

    // EINE Datei — das beachtet cargo zuverlaessig. Die frueheren
    // rerun-if-changed auf Verzeichnisse und git-Ref-Dateien taten es nicht.
    if let Some(h) = header {
        println!("cargo:rerun-if-changed={}", h.display());
    }
    println!("cargo:rerun-if-changed=build.rs");
}
