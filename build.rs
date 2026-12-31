// Embeds the application icon and Windows VERSIONINFO metadata (res/core.rc)
// into ArgentinaRP-Launcher.exe, automatically synchronized with Cargo.toml.
// Supports both MSVC (rc.exe, used by GitHub Actions windows-latest) and MinGW (windres.exe).
use std::{env, path::PathBuf, process::Command};

fn main() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let res = manifest_dir.join("res");
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    for f in ["core.rc", "version_common.rc", "arp.ico"] {
        println!("cargo:rerun-if-changed={}", res.join(f).display());
    }
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-env-changed=WINDRES");
    println!("cargo:rerun-if-env-changed=RC");

    let ver = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "1.5.5".into());
    let parts: Vec<&str> = ver.split('.').collect();
    let maj = parts.first().copied().unwrap_or("1");
    let min = parts.get(1).copied().unwrap_or("5");
    let pat = parts.get(2).copied().unwrap_or("5");

    let ver_hdr = out_dir.join("ver_gen.h");
    std::fs::write(
        &ver_hdr,
        format!(
            "#define ARP_VER_BIN {maj},{min},{pat},0\n#define ARP_VER_STR \"{maj}.{min}.{pat}.0\"\n"
        ),
    )
    .expect("failed to write ver_gen.h");

    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_env == "msvc" {
        let out = out_dir.join("arp_launcher.res");
        let rc = env::var("RC").unwrap_or_else(|_| "rc.exe".into());
        let st = Command::new(&rc)
            .current_dir(&res)
            .arg("/nologo")
            .arg("/I")
            .arg(".")
            .arg("/I")
            .arg(&out_dir)
            .arg("/fo")
            .arg(&out)
            .arg("core.rc")
            .status()
            .unwrap_or_else(|e| panic!("failed to run rc.exe ({rc}): {e}"));
        assert!(st.success(), "rc.exe failed compiling res/core.rc");
        println!("cargo:rustc-link-arg-bins={}", out.display());
    } else {
        let out = out_dir.join("arp_launcher_res.o");
        let windres = env::var("WINDRES").unwrap_or_else(|_| "windres.exe".into());
        let st = Command::new(&windres)
            .current_dir(&res)
            .args(["--include-dir", "."])
            .arg("--include-dir")
            .arg(&out_dir)
            .args(["core.rc", "-O", "coff", "-o"])
            .arg(&out)
            .status()
            .unwrap_or_else(|e| panic!("failed to run windres ({windres}): {e}"));
        assert!(st.success(), "windres failed compiling res/core.rc");
        println!("cargo:rustc-link-arg-bins={}", out.display());
    }
}
