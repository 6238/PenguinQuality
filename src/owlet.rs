//! CTRE's owlet converts hoot logs to wpilog. Each owlet build reads exactly one hoot
//! "compliancy" number: owlet 26.3 is C19 (2026 roboRIO logs), owlet 26.70 is C21
//! (SystemCore). So the right owlet is picked per hoot, and a hoot no owlet here can read
//! is an error that says which build is missing, never a quiet skip.
//!
//! Where owlet builds are found, first match wins for a given compliancy:
//! `PENGUIN_QUALITY_OWLET`, `%LOCALAPPDATA%\PenguinQuality\owlet\owlet-*-C<n>.exe`,
//! AdvantageScope's `%APPDATA%\AdvantageScope\owlet\owlet-*-C<n>.exe` (AdvantageScope
//! downloads the build a hoot needs the first time it opens one),
//! `%LOCALAPPDATA%\PenguinQuality\owlet.exe`, then `owlet` on `PATH`.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

/// Byte offset of the compliancy number in a hoot file's header. C19 and C21 files both
/// keep it here; anything implausible falls back to asking owlet.
const COMPLIANCY_OFFSET: usize = 0x46;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owlet {
    pub path: PathBuf,
    /// `26.70.0`, from the file name, when it says.
    pub version: Option<String>,
    /// The hoot compliancy this build reads. None until asked.
    pub compliancy: Option<u32>,
}

impl Owlet {
    fn describe(&self) -> String {
        let name = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        match (&self.version, self.compliancy) {
            (Some(v), Some(c)) => format!("owlet {v} (C{c})"),
            (None, Some(c)) => format!("{name} (C{c})"),
            _ => name,
        }
    }
}

/// `owlet-26.70.0-C21.exe` -> (`26.70.0`, 21).
pub fn parse_name(file_name: &str) -> Option<(String, u32)> {
    let stem = file_name
        .strip_suffix(".exe")
        .unwrap_or(file_name)
        .strip_prefix("owlet-")?;
    let (version, c) = stem.rsplit_once("-C")?;
    Some((version.to_string(), c.parse().ok()?))
}

/// The compliancy number in a hoot file's header, if it looks like one.
pub fn header_compliancy(header: &[u8]) -> Option<u32> {
    let c = *header.get(COMPLIANCY_OFFSET)? as u32;
    (5..=99).contains(&c).then_some(c)
}

fn read_header(hoot: &Path) -> Option<Vec<u8>> {
    let mut file = fs::File::open(hoot).ok()?;
    let mut buf = vec![0u8; 128];
    let n = file.read(&mut buf).ok()?;
    buf.truncate(n);
    Some(buf)
}

/// Pick the build that reads `hoot` (compliancy `want`) from `owlets`. Pure.
///
/// Builds whose compliancy is still unknown are only used when the hoot's own number is
/// unknown too; [`convert`] asks each unknown build first, so in practice every candidate
/// has a number by the time this runs.
pub fn pick<'a>(owlets: &'a [Owlet], want: Option<u32>, file: &str) -> Result<&'a Owlet, String> {
    if owlets.is_empty() {
        return Err(format!(
            "can't read {file}: no owlet found. Open any hoot log once in AdvantageScope \
             (it downloads owlet into %APPDATA%\\AdvantageScope\\owlet), or put \
             owlet-<version>-C<n>.exe in %LOCALAPPDATA%\\PenguinQuality\\owlet."
        ));
    }
    let Some(want) = want else {
        return Ok(&owlets[0]);
    };
    if let Some(o) = owlets.iter().find(|o| o.compliancy == Some(want)) {
        return Ok(o);
    }
    let found = owlets
        .iter()
        .map(Owlet::describe)
        .collect::<Vec<_>>()
        .join(", ");
    Err(format!(
        "can't read {file}: it is hoot compliancy {want}, and no owlet here reads C{want} \
         (found {found}). Open this hoot once in AdvantageScope so it downloads the C{want} \
         owlet, or put owlet-<version>-C{want}.exe in %LOCALAPPDATA%\\PenguinQuality\\owlet."
    ))
}

/// Every owlet on this computer, in search order, with compliancy from the file name.
pub fn candidates() -> Vec<Owlet> {
    let mut out: Vec<Owlet> = Vec::new();
    let mut push = |path: PathBuf| {
        if !path.is_file() || out.iter().any(|o| o.path == path) {
            return;
        }
        let parsed = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(parse_name);
        out.push(Owlet {
            version: parsed.as_ref().map(|p| p.0.clone()),
            compliancy: parsed.map(|p| p.1),
            path,
        });
    };
    if let Some(p) = env::var_os("PENGUIN_QUALITY_OWLET") {
        push(PathBuf::from(p));
    }
    let local = Some(crate::settings::app_data_dir());
    let advantage = if cfg!(windows) {
        env::var_os("APPDATA").map(|b| PathBuf::from(b).join("AdvantageScope"))
    } else if cfg!(target_os = "macos") {
        env::var_os("HOME").map(|h| {
            PathBuf::from(h)
                .join("Library")
                .join("Application Support")
                .join("AdvantageScope")
        })
    } else {
        env::var_os("HOME").map(|h| PathBuf::from(h).join(".config").join("AdvantageScope"))
    };
    let beside_exe = env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("owlet")));
    for dir in [
        local.as_ref().map(|l| l.join("owlet")),
        beside_exe,
        advantage.as_ref().map(|a| a.join("owlet")),
    ]
    .into_iter()
    .flatten()
    {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut found: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| parse_name(n).is_some())
            })
            .collect();
        // Newest first, so a patch build wins over an older one of the same compliancy.
        found.sort_by_key(|p| {
            std::cmp::Reverse(
                p.file_name()
                    .and_then(|n| n.to_str())
                    .and_then(parse_name)
                    .map(|(v, _)| version_key(&v))
                    .unwrap_or_default(),
            )
        });
        for p in found {
            push(p);
        }
    }
    if let Some(l) = &local {
        push(l.join("owlet.exe"));
        push(l.join("owlet"));
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            push(dir.join("owlet.exe"));
            push(dir.join("owlet"));
        }
    }
    if let Ok(path) = env::var("PATH") {
        for dir in env::split_paths(&path) {
            push(dir.join("owlet.exe"));
            push(dir.join("owlet"));
        }
    }
    push(PathBuf::from(if cfg!(windows) {
        "owlet.exe"
    } else {
        "owlet"
    }));
    out
}

fn version_key(v: &str) -> Vec<u32> {
    v.split('.').filter_map(|p| p.parse().ok()).collect()
}

/// `owlet <hoot> --compliancy` prints `owlet: 19` and `hoot log: 21`.
pub fn parse_compliancy_output(text: &str) -> (Option<u32>, Option<u32>) {
    let mut owlet = None;
    let mut hoot = None;
    for line in text.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let v = v.trim().parse().ok();
        match k.trim().to_ascii_lowercase().as_str() {
            "owlet" => owlet = v,
            "hoot log" => hoot = v,
            _ => {}
        }
    }
    (owlet, hoot)
}

fn ask_compliancy(owlet: &Path, hoot: &Path, known_header: bool) -> (Option<u32>, Option<u32>) {
    static ASKED: OnceLock<Mutex<HashMap<PathBuf, u32>>> = OnceLock::new();
    let asked = ASKED.get_or_init(Default::default);
    if known_header {
        if let Some(c) = asked.lock().unwrap().get(owlet).copied() {
            return (Some(c), None);
        }
    }
    let output = Command::new(owlet)
        .arg(hoot)
        .arg("--compliancy")
        .stdin(Stdio::null())
        .output();
    let Ok(output) = output else {
        return (None, None);
    };
    let (o, h) = parse_compliancy_output(&String::from_utf8_lossy(&output.stdout));
    if let Some(o) = o {
        asked.lock().unwrap().insert(owlet.to_path_buf(), o);
    }
    (o.or_else(|| asked.lock().unwrap().get(owlet).copied()), h)
}

fn for_hoot(hoot: &Path) -> Result<Owlet, String> {
    let file = hoot.display().to_string();
    let mut owlets = candidates();
    let mut want = read_header(hoot).and_then(|h| header_compliancy(&h));
    for o in &mut owlets {
        if want.is_some() && o.compliancy == want {
            return Ok(o.clone());
        }
        if o.compliancy.is_some() {
            continue;
        }
        let (oc, hc) = ask_compliancy(&o.path, hoot, want.is_some());
        o.compliancy = oc;
        want = want.or(hc);
        if want.is_some() && oc == want {
            return Ok(o.clone());
        }
    }
    if want.is_none() {
        if let Some(o) = owlets.first() {
            want = ask_compliancy(&o.path, hoot, false).1;
        }
    }
    pick(&owlets, want, &file).cloned()
}

/// Inventory does not require timing data or an enabled robot.
pub fn signals(hoot: &Path) -> Result<String, String> {
    let owlet = for_hoot(hoot)?;
    let result = Command::new(&owlet.path)
        .arg(hoot)
        .arg("--scan")
        .output()
        .map_err(|e| format!("{} on {}: {e}", owlet.describe(), hoot.display()))?;
    if !result.status.success() || result.stdout.is_empty() {
        return Err(format!(
            "{} could not scan {}: {}",
            owlet.describe(),
            hoot.display(),
            String::from_utf8_lossy(&result.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&result.stdout).into_owned())
}

/// Convert `hoot` to a wpilog in the hoot cache with the owlet that reads it. The converted
/// file is a derived read, kept out of the Day folder.
pub fn convert(hoot: &Path) -> Result<PathBuf, String> {
    let file = hoot
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| hoot.display().to_string());
    let cache = crate::settings::app_data_dir().join("hoot-cache");
    fs::create_dir_all(&cache).map_err(|e| format!("making {}: {e}", cache.display()))?;
    let stamp = hoot
        .metadata()
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let stem = hoot.file_stem().and_then(|s| s.to_str()).unwrap_or("hoot");
    let out = cache.join(format!("{stem}-{stamp}.wpilog"));
    if out.is_file() {
        return Ok(out);
    }

    let owlet = for_hoot(hoot)?;
    eprintln!("converting {file} with {}...", owlet.describe());
    let tmp = out.with_extension(format!("{}.tmp.wpilog", std::process::id()));
    let result = Command::new(&owlet.path)
        .arg(hoot)
        .arg(&tmp)
        .args(["-f", "wpilog", "--unlicensed", "--enable-only", "2"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("can't read {file}: running {}: {e}", owlet.describe()))?;
    if !result.status.success() || !tmp.is_file() {
        let _ = fs::remove_file(&tmp);
        let said = String::from_utf8_lossy(&result.stdout).to_string()
            + &String::from_utf8_lossy(&result.stderr);
        let said = said
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("");
        return Err(if said.is_empty() {
            format!("can't read {file}: {} produced no output", owlet.describe())
        } else {
            format!("can't read {file}: {} said \"{said}\"", owlet.describe())
        });
    }
    fs::rename(&tmp, &out).map_err(|e| format!("saving {}: {e}", out.display()))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owlet(c: u32, v: &str) -> Owlet {
        Owlet {
            path: PathBuf::from(format!("owlet-{v}-C{c}.exe")),
            version: Some(v.into()),
            compliancy: Some(c),
        }
    }

    #[test]
    fn names_carry_version_and_compliancy() {
        assert_eq!(
            parse_name("owlet-26.70.0-C21.exe"),
            Some(("26.70.0".into(), 21))
        );
        assert_eq!(
            parse_name("owlet-1.0.1.1-C6.exe"),
            Some(("1.0.1.1".into(), 6))
        );
        assert_eq!(parse_name("owlet.exe"), None);
    }

    #[test]
    fn header_holds_the_compliancy() {
        // 2026 roboRIO hoot (C19) and SystemCore hoot (C21) headers, bytes 0x40..0x48.
        let mut c19 = vec![0u8; 0x40];
        c19.extend([0, 0, 0, 0, 0, 0, 0x13, 0x01]);
        let mut c21 = vec![0u8; 0x40];
        c21.extend(b"26.70.");
        c21.extend([0x15, 0x02]);
        assert_eq!(header_compliancy(&c19), Some(19));
        assert_eq!(header_compliancy(&c21), Some(21));
        assert_eq!(header_compliancy(&[0u8; 0x50]), None);
        assert_eq!(header_compliancy(&[0u8; 4]), None);
    }

    #[test]
    fn picks_the_build_for_the_hoot() {
        let all = [owlet(19, "26.3.0"), owlet(21, "26.70.0")];
        assert_eq!(pick(&all, Some(21), "x.hoot").unwrap().compliancy, Some(21));
        assert_eq!(pick(&all, Some(19), "x.hoot").unwrap().compliancy, Some(19));
    }

    #[test]
    fn missing_build_says_which_one() {
        let err = pick(&[owlet(19, "26.3.0")], Some(21), "a.hoot").unwrap_err();
        assert!(err.contains("compliancy 21"), "{err}");
        assert!(err.contains("owlet 26.3.0 (C19)"), "{err}");
        assert!(err.contains("C21"), "{err}");
        let none = pick(&[], Some(21), "a.hoot").unwrap_err();
        assert!(none.contains("no owlet found"), "{none}");
    }

    #[test]
    fn reads_compliancy_output() {
        assert_eq!(
            parse_compliancy_output("owlet: 19\r\nhoot log: 21\r\n"),
            (Some(19), Some(21))
        );
    }
}
