//! 构建脚本：把 `assets/icon.ico` 编译成资源并链进 exe，让资源管理器/任务栏显示
//! 自定义图标，而不是默认的「Rust 齿轮」占位图。
//!
//! 只用系统自带的 `rc.exe`（Windows SDK），不引入 `embed-resource`/`winres` 之类的
//! 构建依赖：图标是可选装饰，缺工具链时必须**降级而不是让整个构建失败**，因此这里
//! 全程只发 `cargo:warning`，不 panic。

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=build.rs");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let icon = manifest.join("assets").join("icon.ico");
    if !icon.is_file() {
        println!("cargo:warning=assets/icon.ico 不存在，exe 将使用默认图标");
        return;
    }

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));

    // rc.exe 对含反斜杠的绝对路径容易做转义误判：把 ico 复制到 OUT_DIR 并只写相对文件名
    let local_icon = out_dir.join("icon.ico");
    if let Err(error) = std::fs::copy(&icon, &local_icon) {
        println!("cargo:warning=复制图标失败（{error}），exe 将使用默认图标");
        return;
    }

    let rc_source = out_dir.join("icon.rc");
    if let Err(error) = std::fs::write(&rc_source, "1 ICON \"icon.ico\"\n") {
        println!("cargo:warning=写入 icon.rc 失败（{error}），exe 将使用默认图标");
        return;
    }

    let Some(rc_exe) = find_rc() else {
        println!(
            "cargo:warning=未找到 rc.exe（Windows SDK），exe 将使用默认图标；\
             安装 VS「使用 C++ 的桌面开发」或从开发者命令提示符构建即可"
        );
        return;
    };

    let status = Command::new(&rc_exe)
        .current_dir(&out_dir)
        .arg("/nologo")
        .arg("/fo")
        .arg("icon.res")
        .arg("icon.rc")
        .status();

    match status {
        Ok(status) if status.success() => {
            let res = out_dir.join("icon.res");
            println!("cargo:rustc-link-arg-bins={}", res.display());
        }
        Ok(status) => {
            println!("cargo:warning=rc.exe 退出码 {status}，exe 将使用默认图标（图标不影响功能）")
        }
        Err(error) => println!("cargo:warning=调用 rc.exe 失败（{error}），exe 将使用默认图标"),
    }
}

/// 定位资源编译器：先看 PATH（VS 开发者命令提示符已配好），再扫 Windows 10/11 SDK。
fn find_rc() -> Option<PathBuf> {
    if let Some(found) = find_in_path("rc.exe") {
        return Some(found);
    }

    let arch = match std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("x86_64") => "x64",
        Ok("aarch64") => "arm64",
        _ => "x86",
    };

    for root in [
        r"C:\Program Files (x86)\Windows Kits\10\bin",
        r"C:\Program Files\Windows Kits\10\bin",
    ] {
        let root = Path::new(root);
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        let mut versions: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            // 版本目录形如 10.0.26100.0；字典序对同级版本号恰好等价于数值序
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("10."))
            })
            .collect();
        versions.sort();
        for version in versions.iter().rev() {
            let candidate = version.join(arch).join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn find_in_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}
