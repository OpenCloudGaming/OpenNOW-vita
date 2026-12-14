use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=vita-stubs/SceVideodecLowDelayUser.S");
    println!("cargo:rerun-if-changed=bubble/main.c");
    let target = env::var("TARGET").unwrap_or_default();
    if !target.contains("vita") {
        return;
    }

    // sceAvcdecSetLowDelayModeNongameapp lives in SceVideodecLowDelayUser (NID 0x6354EEFF),
    // not the SceVideodecUser library the SDK stub imports from. Assemble a correct import
    // stub (as/ar only; the SDK's C compiler is broken on this host).
    let vitasdk = PathBuf::from(env::var("VITASDK").expect("VITASDK env var is not set"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let stub_src = manifest_dir.join("vita-stubs/SceVideodecLowDelayUser.S");
    let obj = out_dir.join("SceVideodecLowDelayUser.o");
    let lib = out_dir.join("libSceVideodecLowDelay_stub.a");

    let status = Command::new(vitasdk.join("bin/arm-vita-eabi-as"))
        .arg("--defsym")
        .arg("GEN_WEAK_EXPORTS=0")
        .arg(&stub_src)
        .arg("-o")
        .arg(&obj)
        .status()
        .expect("failed to run arm-vita-eabi-as");
    assert!(
        status.success(),
        "arm-vita-eabi-as failed for low-delay stub"
    );

    let status = Command::new(vitasdk.join("bin/arm-vita-eabi-ar"))
        .arg("crus")
        .arg(&lib)
        .arg(&obj)
        .status()
        .expect("failed to run arm-vita-eabi-ar");
    assert!(
        status.success(),
        "arm-vita-eabi-ar failed for low-delay stub"
    );

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=SceVideodecLowDelay_stub");

    build_bubble_forwarder(&vitasdk, &out_dir, &manifest_dir);
}

/// Compiles the LiveArea bubble forwarder into `static/bubble/eboot.bin`, so `cargo vita build
/// vpk` ships it inside the main VPK for src/bubble.rs to copy into each new bubble.
fn build_bubble_forwarder(
    vitasdk: &std::path::Path,
    out_dir: &std::path::Path,
    manifest_dir: &std::path::Path,
) {
    let bin = vitasdk.join("bin");
    let elf = out_dir.join("bubble.elf");
    let velf = out_dir.join("bubble.velf");
    let dest_dir = manifest_dir.join("static/bubble");
    std::fs::create_dir_all(&dest_dir).expect("failed to create static/bubble");
    let run = |cmd: &str, args: &[&std::ffi::OsStr]| {
        let status = Command::new(bin.join(cmd))
            .args(args)
            .status()
            .unwrap_or_else(|e| panic!("failed to run {cmd}: {e}"));
        assert!(
            status.success(),
            "{cmd} failed building the bubble forwarder"
        );
    };
    let src = manifest_dir.join("bubble/main.c");
    run(
        "arm-vita-eabi-gcc",
        &[
            "-Os".as_ref(),
            "-Wl,-q".as_ref(),
            src.as_os_str(),
            "-lSceAppMgr_stub".as_ref(),
            "-lSceLibKernel_stub".as_ref(),
            "-lSceIofilemgr_stub".as_ref(),
            "-o".as_ref(),
            elf.as_os_str(),
        ],
    );
    run("vita-elf-create", &[elf.as_os_str(), velf.as_os_str()]);
    let eboot = dest_dir.join("eboot.bin");
    run(
        "vita-make-fself",
        &["-s".as_ref(), velf.as_os_str(), eboot.as_os_str()],
    );
}
