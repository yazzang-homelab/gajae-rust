use std::{env, path::PathBuf, process::Command};

fn main() {
    if env::var_os("CARGO_FEATURE_ZIG").is_none() {
        return;
    }
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let src = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap()).join("zig/hot.zig");
    println!("cargo:rerun-if-changed={}", src.display());
    println!("cargo:rerun-if-env-changed=ZIG");
    let zig = env::var("ZIG").unwrap_or_else(|_| "zig".into());
    // 안정성 우선: 디버그·릴리스 모두 경계 검사를 유지하는 ReleaseSafe로 빌드한다.
    let lib = out.join("libgjchot.a");
    let status = Command::new(&zig)
        .arg("build-lib")
        .arg(&src)
        .args(["-O", "ReleaseSafe", "-fPIC", "-lc", "-fcompiler-rt", "-mcpu", "x86_64_v3", "--name", "gjchot"])
        .arg(format!("-femit-bin={}", lib.display()))
        .arg("--cache-dir")
        .arg(out.join("zig-cache"))
        .arg("--global-cache-dir")
        .arg(out.join("zig-global-cache"))
        .status()
        .unwrap_or_else(|e| panic!("zig 실행 실패({zig}): {e}. ZIG 환경변수로 zig 경로를 지정하세요"));
    assert!(status.success(), "zig build-lib 실패");
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=gjchot");
}
