use std::env;
use std::path::PathBuf;
use std::process::Command;

fn parse_numeric_version(ver: &str) -> (u16, u16, u16, u16) {
    let core = ver.split(['-', '+']).next().unwrap_or("0.0.0");
    let mut parts = core.split('.').map(|s| s.parse::<u16>().unwrap_or(0));
    let major = parts.next().unwrap_or(0);
    let minor = parts.next().unwrap_or(0);
    let patch = parts.next().unwrap_or(0);
    let build = parts.next().unwrap_or(0);
    (major, minor, patch, build)
}

fn rc_escape(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('"', "\"\"")
}

fn main() {
    println!("cargo:rerun-if-changed=assets/parley.ico");
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");

    // Not in the repository (see .gitignore), so a build must do without it: an empty file means
    // "not included".
    let fonts = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap()).join("assets").join("fonts");
    println!("cargo:rerun-if-changed={}", fonts.display());
    let misans = std::fs::read(fonts.join("MiSans.lz")).unwrap_or_default();
    std::fs::write(PathBuf::from(env::var("OUT_DIR").unwrap()).join("MiSans.lz"), misans).expect("write MiSans.lz");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let ico_file = manifest_dir.join("assets").join("parley.ico");
    if !ico_file.is_file() {
        return;
    }

    let Some(rc_exe) = find_rc_exe() else {
        println!("cargo:warning=rc.exe not found; Parley.exe will be built without embedded icon resource");
        return;
    };

    let version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".to_string());
    let (v1, v2, v3, v4) = parse_numeric_version(&version);
    let ico_escaped = rc_escape(&ico_file.to_string_lossy());
    let ver_escaped = rc_escape(&version);

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let rc_file = out_dir.join("parley.rc");
    let res_file = out_dir.join("parley.res");

    let rc_content = format!(
        "#pragma code_page(65001)\r\n\
         \r\n\
         1 ICON \"{ico_escaped}\"\r\n\
         \r\n\
         1 VERSIONINFO\r\n\
         FILEVERSION {v1},{v2},{v3},{v4}\r\n\
         PRODUCTVERSION {v1},{v2},{v3},{v4}\r\n\
         FILEOS 0x40004\r\n\
         FILETYPE 0x1\r\n\
         BEGIN\r\n\
           BLOCK \"StringFileInfo\"\r\n\
           BEGIN\r\n\
             BLOCK \"040904B0\"\r\n\
             BEGIN\r\n\
               VALUE \"CompanyName\", \"Parley\"\r\n\
               VALUE \"FileDescription\", \"Parley - Native Multi-AI Group Chat Coding Workbench\"\r\n\
               VALUE \"FileVersion\", \"{ver_escaped}\"\r\n\
               VALUE \"InternalName\", \"Parley\"\r\n\
               VALUE \"OriginalFilename\", \"Parley.exe\"\r\n\
               VALUE \"ProductName\", \"Parley\"\r\n\
               VALUE \"ProductVersion\", \"{ver_escaped}\"\r\n\
             END\r\n\
           END\r\n\
           BLOCK \"VarFileInfo\"\r\n\
           BEGIN\r\n\
             VALUE \"Translation\", 0x0409, 1200\r\n\
           END\r\n\
         END\r\n"
    );

    if let Err(e) = std::fs::write(&rc_file, rc_content) {
        println!("cargo:warning=failed to write generated parley.rc ({e}); continuing without embedded icon");
        return;
    }

    let status = Command::new(&rc_exe)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_file)
        .arg(&rc_file)
        .status();

    match status {
        Ok(s) if s.success() && res_file.is_file() => {
            println!("cargo:rustc-link-arg-bin=Parley={}", res_file.display());
        }
        Ok(s) => {
            println!("cargo:warning=rc.exe exited with status {s}; continuing without embedded icon");
        }
        Err(e) => {
            println!("cargo:warning=failed to run rc.exe ({e}); continuing without embedded icon");
        }
    }
}

fn find_rc_exe() -> Option<PathBuf> {
    if let Ok(path_var) = env::var("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86") => "x86",
        _ => "x64",
    };
    let kits_bin = PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let Ok(entries) = std::fs::read_dir(&kits_bin) else {
        return None;
    };
    let mut versions: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    versions.sort();
    for ver in versions.into_iter().rev() {
        let candidate = ver.join(arch).join("rc.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
