//! `penguin-quality install`: copy the app into `%LOCALAPPDATA%\PenguinQuality\bin` and put a
//! Penguin Quality shortcut on the Desktop (and optionally one for the Match Simulator).
//!
//! The copy means a later `cargo build` never fights a running pit-laptop app for the exe.
//! Re-run `install` after building to update the installed copy.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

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
    if !cfg!(windows) {
        return Err("Desktop shortcuts are only supported on Windows".into());
    }
    let exe = std::env::current_exe()?;
    let src_dir = exe.parent().ok_or("exe has no folder")?.to_path_buf();
    let bin = settings::install_dir();
    fs::create_dir_all(&bin)?;

    let app_target = if copy {
        copy_exe(&exe, &bin)?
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
            copy_exe(&sim_src, &bin)?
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
    Ok(made)
}

fn copy_exe(src: &Path, bin: &Path) -> Result<PathBuf> {
    let name = src.file_name().ok_or("exe has no name")?;
    let dest = bin.join(name);
    if same_file(src, &dest) {
        return Ok(dest);
    }
    fs::copy(src, &dest).map_err(|e| {
        format!(
            "copying {} → {}: {e} (close the installed Penguin Quality and try again)",
            src.display(),
            dest.display()
        )
    })?;
    Ok(dest)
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
}
