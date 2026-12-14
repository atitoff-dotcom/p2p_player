fn main() {
    slint_build::compile("ui/app.slint").unwrap();
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "android" {
        println!("cargo:rustc-cdylib-link-arg=-lc++_shared");
    } else if target_os == "windows" {
        println!("cargo:rerun-if-changed=pics/app.ico");
        println!("cargo:rerun-if-changed=pics/app.rc");
        let out_dir = std::env::var("OUT_DIR").unwrap();
        let res_obj = format!("{}/app_icon.res", out_dir);
        let ok = std::process::Command::new("rc.exe")
            .args(["/nologo", "/fo", &res_obj, "pics/app.rc"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
            || std::process::Command::new("llvm-rc")
                .args(["/fo", &res_obj, "pics/app.rc"])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
        if ok {
            println!("cargo:rustc-link-arg-bin=audiobook-gui={}", res_obj);
        }
    }
}
