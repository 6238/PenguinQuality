//! `penguin-quality install`: copy the app into `%LOCALAPPDATA%\PenguinQuality\bin` and put a
//! Penguin Quality shortcut on the Desktop (and optionally one for the Match Simulator).
//!
//! The copy means a later `cargo build` never fights a running pit-laptop app for the exe.
//! Re-run `install` after building to update the installed copy; it closes a running installed
//! copy for the copy and reopens it afterwards.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use crate::icon::{self, Variant};
use crate::settings;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub const SIM_EXE: &str = if cfg!(windows) {
    "pq-matchsim.exe"
} else {
    "pq-matchsim"
};

pub fn run_cli(args: &[String]) -> Result<ExitCode> {
    let mut copy = true;
    let mut sim = false;
    for arg in args {
        match arg.as_str() {
            "--no-copy" => copy = false,
            "--sim" => sim = true,
            "-h" | "--help" => {
                eprintln!(
                    "usage: penguin-quality install [--no-copy] [--sim]\n\n\
                     Copies Penguin Quality into %LOCALAPPDATA%\\PenguinQuality\\bin and puts a shortcut on the Desktop.\n\
                     --no-copy  point the shortcut at this exe instead of an installed copy\n\
                     --sim      also install the Match Simulator (pq-matchsim) and its shortcut"
                );
                return Ok(ExitCode::SUCCESS);
            }
            other => return Err(format!("unknown argument {other}").into()),
        }
    }
    let installed = install(copy, sim)?;
    for (name, lnk) in installed {
        println!("{name} → {}", lnk.display());
    }
    Ok(ExitCode::SUCCESS)
}

/// Install and return (shortcut name, .lnk path) for each shortcut made.
pub fn install(copy: bool, sim: bool) -> Result<Vec<(String, PathBuf)>> {
    install_inner(copy, sim, false)
}

fn install_inner(copy: bool, sim: bool, launch_app: bool) -> Result<Vec<(String, PathBuf)>> {
    if !cfg!(windows) {
        return Err("Desktop shortcuts are only supported on Windows".into());
    }
    let exe = std::env::current_exe()?;
    let src_dir = exe.parent().ok_or("exe has no folder")?.to_path_buf();
    let bin = settings::install_dir();
    fs::create_dir_all(&bin)?;

    // Keep the GUI from respawning Sync while its installed executable is replaced.
    let pause = if copy {
        Some(crate::background::pause_for_update(
            std::time::Duration::from_secs(60),
        )?)
    } else {
        None
    };
    // Installed copies that were open get closed for the copy and reopened after it.
    let mut reopen: Vec<PathBuf> = Vec::new();
    let app_target = if copy {
        copy_exe(&exe, &bin, &mut reopen)?
    } else {
        exe.clone()
    };
    let app_ico = bin.join("penguin-quality.ico");
    fs::write(&app_ico, icon::ico_bytes(Variant::App))?;
    let mut made: Vec<(String, PathBuf)> = create_shortcut(
        "Penguin Quality",
        &app_target,
        &app_ico,
        "Red/Green Prematch and Postmatch checker",
    )?
    .into_iter()
    .map(|lnk| ("Penguin Quality".to_string(), lnk))
    .collect();

    if sim {
        let sim_src = src_dir.join(SIM_EXE);
        if !sim_src.is_file() {
            return Err(format!(
                "{} not found next to {} — build it with `cargo build --release` first",
                SIM_EXE,
                exe.display()
            )
            .into());
        }
        let sim_target = if copy {
            copy_exe(&sim_src, &bin, &mut reopen)?
        } else {
            sim_src
        };
        let sim_ico = bin.join("pq-matchsim.ico");
        fs::write(&sim_ico, icon::ico_bytes(Variant::MatchSim))?;
        made.extend(
            create_shortcut(
                "PQ Match Simulator",
                &sim_target,
                &sim_ico,
                "Fake SystemCore that plays past Matches into Penguin Quality",
            )?
            .into_iter()
            .map(|lnk| ("PQ Match Simulator".to_string(), lnk)),
        );
    }
    drop(pause);
    if copy {
        crate::background::install(&app_target)?;
    }
    if launch_app && !reopen.iter().any(|p| p == &app_target) {
        reopen.push(app_target);
    }
    reopen_all(&bin, &reopen);
    Ok(made)
}

/// Start each exe that `copy_exe` closed again.
pub(crate) fn reopen_all(bin: &Path, reopen: &[PathBuf]) {
    for exe in reopen {
        // Start-Process, not Command::spawn: a spawned child inherits this process's handles
        // and would hold a piped stdout open until it exits.
        let script = format!(
            "Start-Process -FilePath {} -WorkingDirectory {} -WindowStyle Hidden",
            ps_quote(&exe.display().to_string()),
            ps_quote(&bin.display().to_string()),
        );
        let ok = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .stdin(Stdio::null())
            .output()
            .is_ok_and(|o| o.status.success());
        if ok {
            println!("reopened {}", exe.display());
        } else {
            eprintln!("couldn't reopen {}", exe.display());
        }
    }
}

/// Copy `src` into `bin`. If the installed copy is running, close it first (Windows locks a
/// running exe) and add it to `reopen`. The updater uses this for the Match Simulator.
pub(crate) fn copy_exe(src: &Path, bin: &Path, reopen: &mut Vec<PathBuf>) -> Result<PathBuf> {
    let name = src.file_name().ok_or("exe has no name")?;
    let dest = bin.join(name);
    if same_file(src, &dest) {
        return Ok(dest);
    }
    if dest.is_file() && close_running(&dest) {
        println!("closed running {}", dest.display());
        reopen.push(dest.clone());
    }
    // The lock can outlive the process by a moment.
    let mut tries = 0;
    loop {
        match fs::copy(src, &dest) {
            Ok(_) => return Ok(dest),
            Err(_) if tries < 20 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            Err(e) => {
                return Err(format!(
                    "copying {} → {}: {e} (close it and try again)",
                    src.display(),
                    dest.display()
                )
                .into())
            }
        }
    }
}

/// Close every process running `exe`: ask its window to close, then force it after 5 s.
/// Returns whether a window needs reopening. A headless Sync restarts separately.
fn close_running(exe: &Path) -> bool {
    let script = format!(
        "$p = @(Get-Process | Where-Object {{ $_.Path -eq {exe} }})
         if ($p.Count -eq 0) {{ exit 0 }}
         $hadWindow = @($p | Where-Object {{ $_.MainWindowHandle -ne 0 }}).Count -gt 0
         $p | ForEach-Object {{ [void]$_.CloseMainWindow() }}
         $p | Wait-Process -Timeout 5 -ErrorAction SilentlyContinue
         $p | Where-Object {{ -not $_.HasExited }} | Stop-Process -Force
         $p | Wait-Process -Timeout 5 -ErrorAction SilentlyContinue
         if ($hadWindow) {{ Write-Output stopped }}
",
        exe = ps_quote(&exe.display().to_string()),
    );
    Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("stopped"))
        .unwrap_or(false)
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Write `<name>.lnk` on the Desktop and in the Start Menu (so Start search finds it) with
/// WScript.Shell. Returns the .lnk paths.
fn create_shortcut(
    name: &str,
    target: &Path,
    icon: &Path,
    description: &str,
) -> Result<Vec<PathBuf>> {
    let workdir = target.parent().unwrap_or(Path::new("."));
    let script = format!(
        "$ErrorActionPreference = 'Stop'\n\
         $shell = New-Object -ComObject WScript.Shell\n\
         foreach ($dir in @([Environment]::GetFolderPath('Desktop'), [Environment]::GetFolderPath('Programs'))) {{\n\
           $lnk = Join-Path $dir {name}\n\
           $s = $shell.CreateShortcut($lnk)\n\
           $s.TargetPath = {target}\n\
           $s.WorkingDirectory = {workdir}\n\
           $s.IconLocation = {icon}\n\
           $s.Description = {desc}\n\
           $s.Save()\n\
           Write-Output $lnk\n\
         }}\n",
        name = ps_quote(&format!("{name}.lnk")),
        target = ps_quote(&target.display().to_string()),
        workdir = ps_quote(&workdir.display().to_string()),
        icon = ps_quote(&format!("{},0", icon.display())),
        desc = ps_quote(description),
    );
    let out = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ])
        .output()
        .map_err(|e| format!("running powershell: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "creating shortcut failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )
        .into());
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(PathBuf::from)
        .collect())
}

/// When a teammate downloads `penguin-quality.exe` (e.g. into `Downloads`) and double-clicks it,
/// copy it into `%LOCALAPPDATA%\PenguinQuality\bin`, create Desktop + Start Menu shortcuts,
/// register background Sync at login, launch the installed copy, and return `true` so the
/// downloaded copy can exit cleanly.
///
/// Skipped for installed runs, Cargo `target\` dev builds, sandbox runs, and non-Windows.
pub fn maybe_auto_install_on_launch() -> bool {
    if !cfg!(windows)
        || settings::is_sandboxed()
        || std::env::var_os("PENGUIN_QUALITY_NO_AUTO_INSTALL")
            .is_some_and(|v| v == "1" || v == "true")
    {
        return false;
    }
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let bin = settings::install_dir();
    if exe.parent().is_some_and(|p| {
        p.to_string_lossy()
            .eq_ignore_ascii_case(&bin.to_string_lossy())
    }) {
        return false;
    }
    if is_cargo_dev_build(&exe) {
        return false;
    }
    match install_inner(true, false, true) {
        Ok(_) => true,
        Err(err) => {
            eprintln!("first-run install skipped ({err})");
            false
        }
    }
}

fn is_cargo_dev_build(exe: &Path) -> bool {
    let lower = exe.to_string_lossy().to_ascii_lowercase();
    lower.contains(r"\target\debug\")
        || lower.contains(r"\target\release\")
        || lower.contains("/target/debug/")
        || lower.contains("/target/release/")
        || (exe.is_absolute()
            && exe
                .ancestors()
                .take(4)
                .any(|dir| !dir.as_os_str().is_empty() && dir.join("Cargo.toml").is_file()))
}

/// Single-quoted PowerShell literal.
fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ps_quote_escapes_single_quotes() {
        assert_eq!(ps_quote("Ryan's PC"), "'Ryan''s PC'");
    }

    #[test]
    fn cargo_dev_builds_do_not_auto_install() {
        assert!(is_cargo_dev_build(Path::new(
            r"C:\Users\ryan\Dev\PenguinQuality\target\release\penguin-quality.exe"
        )));
        assert!(is_cargo_dev_build(Path::new(
            "/Users/ryan/Dev/PenguinQuality/target/release/penguin-quality"
        )));
        assert!(!is_cargo_dev_build(Path::new(
            r"C:\Users\ryan\Downloads\penguin-quality.exe"
        )));
        assert!(!is_cargo_dev_build(Path::new(
            "/Users/ryan/Downloads/penguin-quality"
        )));
    }
}
