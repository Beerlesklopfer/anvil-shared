// Baut die Revision des anvil_wrapper in die Bibliothek ein.
//
// ── Warum es diese Datei gibt ───────────────────────────────────────────────
//
// `lib.rs` meldet die eigene Herkunft ueber
//
//     option_env!("ANVIL_WRAPPER_GIT_SHA").unwrap_or("unknown")
//
// Der Editor vergleicht diese Angabe mit seiner eigenen und warnt bei
// Abweichung — anvild, die Bruecken und das erzeugte forgeiec_plc muessen aus
// demselben Wrapper-Stand kommen, sonst werden Werte auf den Anvil-Topics
// falsch gelesen oder fehlen ganz.
//
// NUR: die Variable hat nie jemand fuer die RUST-Seite gesetzt. Die drei
// tongs-build.rs setzen sie als C-Define fuer den Wrapper
// (`.define("ANVIL_WRAPPER_GIT_SHA", …)`), was den C++-Teil versorgt, aber
// nicht `option_env!`. Es gab also keine build.rs, die
// `cargo:rustc-env=ANVIL_WRAPPER_GIT_SHA` ausgibt — und damit stand dort
// IMMER "unknown".
//
// Gemessen am 30.08.2026: anvild meldete `anvil-rs 0.9.0 git:unknown`, und der
// Editor warnte auf vier Bellows-Topics ueber eine ABI-Abweichung, die er gar
// nicht pruefen konnte. Eine Warnung, die immer kommt, wird nicht mehr
// gelesen — und die echte Abweichung faellt dann mit ihr durch.
//
// Dieselbe Berechnung wie in den tongs-build.rs: kurzer HEAD des
// Wrapper-Verzeichnisses, mit `-dirty`, wenn dort Unfestgeschriebenes liegt.
use std::path::{Path, PathBuf};
use std::process::Command;

fn wrapper_git_sha(wrapper_dir: &Path) -> String {
    let head = Command::new("git")
        .arg("-C").arg(wrapper_dir)
        .args(["rev-parse", "--short", "HEAD"])
        .output();
    let sha = match head {
        Ok(out) if out.status.success() =>
            String::from_utf8_lossy(&out.stdout).trim().to_string(),
        _ => return "unknown".to_string(),
    };
    let dirty = Command::new("git")
        .arg("-C").arg(wrapper_dir)
        .args(["status", "--porcelain", "--", "."])
        .output()
        .map(|o| !o.stdout.is_empty())
        .unwrap_or(false);
    if dirty { format!("{}-dirty", sha) } else { sha }
}

fn main() {
    // anvil/ und anvil_wrapper/ liegen nebeneinander im selben Repo.
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let wrapper = manifest.parent().map(|p| p.join("anvil_wrapper"));

    let sha = match wrapper {
        Some(ref w) if w.is_dir() => wrapper_git_sha(w),
        _ => "unknown".to_string(),
    };
    println!("cargo:rustc-env=ANVIL_WRAPPER_GIT_SHA={sha}");

    // Neu laufen, wenn sich der Wrapper aendert — sonst bliebe eine einmal
    // eingebackene Revision stehen, waehrend der Quelltext weiterwandert.
    if let Some(w) = wrapper {
        println!("cargo:rerun-if-changed={}", w.display());
    }
    println!("cargo:rerun-if-changed=build.rs");
}
