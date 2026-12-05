//! `penguin-quality migrate`: turn an old log folder (event / match folders, or one flat dump)
//! into the Library layout — one folder per Pacific Day plus `timeline.json` (ADR 0002).
//!
//! Log Files are copied (or, with `--move`, moved) unchanged under their own names (ADR 0005).
//! Anything that isn't a Log File (old HTML test reports, old `postmatch.json`) is kept under
//! `_legacy/<original path>` so nothing is lost. Without `--apply` it only prints the plan.

use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::UNIX_EPOCH;

use crate::report;
use crate::settings;
use crate::timeline;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const LEGACY: &str = "_legacy";

#[derive(Debug, Clone, PartialEq, Eq)]
enum Action {
    /// Copy/move into `<dest>/<day>/<name>`.
    Place { day: String, name: String },
    /// Same name and size already there.
    AlreadyThere { day: String },
    /// Keep under `_legacy/<relative path>`.
    Legacy { rel: PathBuf },
}

#[derive(Debug, Clone)]
struct Planned {
    src: PathBuf,
    size: u64,
    action: Action,
}

struct Args {
    src: PathBuf,
    dest: PathBuf,
    apply: bool,
    move_files: bool,
    reports: bool,
    deploy: Option<PathBuf>,
}

pub fn run_cli(args: &[String]) -> Result<ExitCode> {
    let Some(a) = parse(args)? else {
        return Ok(ExitCode::SUCCESS);
    };
    if !a.src.is_dir() {
        return Err(format!("{} is not a folder", a.src.display()).into());
    }
    if a.dest.starts_with(&a.src) && a.dest != a.src {
        return Err("destination can't be inside the source folder".into());
    }
    let plan = plan(&a.src, &a.dest);
    print_plan(&a, &plan);
    if !a.apply {
        println!(
            "\ndry run — nothing written. Add --apply to {}.",
            if a.move_files { "move" } else { "copy" }
        );
        return Ok(ExitCode::SUCCESS);
    }
    apply(&a, &plan)?;
    Ok(ExitCode::SUCCESS)
}

fn parse(args: &[String]) -> Result<Option<Args>> {
    let mut paths = Vec::new();
    let mut a = Args {
        src: PathBuf::new(),
        dest: PathBuf::new(),
        apply: false,
        move_files: false,
        reports: false,
        deploy: None,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--apply" => a.apply = true,
            "--move" => a.move_files = true,
            "--reports" => a.reports = true,
            "--deploy" => {
                i += 1;
                a.deploy = Some(report::clean_user_path(
                    args.get(i).ok_or("--deploy needs a path")?,
                ));
            }
            "-h" | "--help" => {
                eprintln!(
                    "usage: penguin-quality migrate <OLD_FOLDER> <NEW_SEASON_FOLDER> [--apply] [--move] [--reports [--deploy DIR]]\n\n\
                     Rebuilds an old event/match folder tree (or a flat dump) as Pacific-Time Day folders with timeline.json.\n\
                     Without --apply it prints the plan only. Copies by default; --move moves instead (instant on the same drive).\n\
                     Non-log files are kept under _legacy/<original path>. --reports writes Reports with the Deploy Directory's Rules."
                );
                return Ok(None);
            }
            f if f.starts_with('-') => return Err(format!("unknown flag {f}").into()),
            p => paths.push(report::clean_user_path(p)),
        }
        i += 1;
    }
    if paths.len() != 2 {
        return Err("expected <OLD_FOLDER> <NEW_SEASON_FOLDER> (see --help)".into());
    }
    a.dest = paths.pop().unwrap();
    a.src = paths.pop().unwrap();
    Ok(Some(a))
}

fn plan(src: &Path, dest: &Path) -> Vec<Planned> {
    let mut files = Vec::new();
    walk(src, &mut files);
    files.sort();
    // name -> size already claimed in this plan per day, to spot same-name different files
    let mut claimed: BTreeMap<(String, String), u64> = BTreeMap::new();
    let mut out = Vec::new();
    for path in files {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        if name.eq_ignore_ascii_case("desktop.ini") || name.starts_with('.') {
            continue;
        }
        let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let rel = path.strip_prefix(src).unwrap_or(&path).to_path_buf();
        // Converting in place: files already in a Day folder or in _legacy stay where they are,
        // so a re-run (or a run after an interruption) only picks up what's left.
        let top = rel
            .components()
            .next()
            .and_then(|c| c.as_os_str().to_str())
            .unwrap_or("");
        if src == dest && (timeline::is_day_name(top) || top == LEGACY) {
            continue;
        }
        if timeline::log_kind(&name).is_none() || size == 0 {
            out.push(Planned {
                src: path,
                size,
                action: Action::Legacy { rel },
            });
            continue;
        }
        let day = timeline::pacific_day(log_start(&path));
        let mut final_name = name.clone();
        let mut n = 2;
        loop {
            let key = (day.clone(), final_name.clone());
            let on_disk = dest.join(&day).join(&final_name);
            let disk_size = fs::metadata(&on_disk).ok().map(|m| m.len());
            match (claimed.get(&key), disk_size) {
                (Some(&s), _) | (None, Some(s)) if s == size => {
                    // identical file already planned or present
                    if claimed.contains_key(&key) {
                        break;
                    }
                    out.push(Planned {
                        src: path.clone(),
                        size,
                        action: Action::AlreadyThere { day: day.clone() },
                    });
                    claimed.insert(key, size);
                    break;
                }
                (None, None) => {
                    claimed.insert(key, size);
                    out.push(Planned {
                        src: path.clone(),
                        size,
                        action: Action::Place {
                            day: day.clone(),
                            name: final_name.clone(),
                        },
                    });
                    break;
                }
                _ => {
                    // same name, different contents: keep both
                    final_name = suffixed(&name, n);
                    n += 1;
                }
            }
        }
    }
    out
}

fn suffixed(name: &str, n: usize) -> String {
    match name.rfind('.') {
        Some(dot) => format!("{}-{n}{}", &name[..dot], &name[dot..]),
        None => format!("{name}-{n}"),
    }
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(read) = fs::read_dir(dir) else { return };
    for e in read.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(&p, out);
        } else if p.is_file() {
            out.push(p);
        }
    }
}

/// When a Log File started: the stamp in its name, else a Day folder it sits in, else its
/// modified time (same order Sync uses).
fn log_start(path: &Path) -> i64 {
    if let Some(t) = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(timeline::parse_stamp)
    {
        return t;
    }
    for anc in path.ancestors().skip(1).take(2) {
        if let Some(noon) = anc
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(timeline::day_noon)
        {
            return noon;
        }
    }
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn print_plan(a: &Args, plan: &[Planned]) {
    let mut days: BTreeMap<&str, (usize, u64)> = BTreeMap::new();
    let (mut legacy, mut there, mut renamed) = (0usize, 0usize, 0usize);
    for p in plan {
        match &p.action {
            Action::Place { day, name } => {
                let e = days.entry(day.as_str()).or_default();
                e.0 += 1;
                e.1 += p.size;
                if p.src.file_name().and_then(|n| n.to_str()) != Some(name.as_str()) {
                    renamed += 1;
                }
            }
            Action::AlreadyThere { .. } => there += 1,
            Action::Legacy { .. } => legacy += 1,
        }
    }
    println!("{} → {}", a.src.display(), a.dest.display());
    for (day, (n, bytes)) in &days {
        println!(
            "  {day}  {n:>3} Log File(s)  {:>8.1} MB",
            *bytes as f64 / 1e6
        );
    }
    let total: u64 = days.values().map(|d| d.1).sum();
    println!(
        "{} Day(s), {} Log File(s), {:.1} MB to {}; {there} already there; {legacy} other file(s) kept in {LEGACY}/",
        days.len(),
        days.values().map(|d| d.0).sum::<usize>(),
        total as f64 / 1e6,
        if a.move_files { "move" } else { "copy" },
    );
    if renamed > 0 {
        println!("{renamed} file(s) share a name with a different file and get a -2/-3 suffix");
    }
    for p in plan
        .iter()
        .filter(|p| matches!(p.action, Action::Legacy { .. }))
        .take(8)
    {
        if let Action::Legacy { rel } = &p.action {
            println!("  {LEGACY}/{}", rel.display());
        }
    }
}

fn apply(a: &Args, plan: &[Planned]) -> Result<()> {
    let mut touched: Vec<String> = Vec::new();
    let total = plan
        .iter()
        .filter(|p| !matches!(p.action, Action::AlreadyThere { .. }))
        .count();
    let mut done = 0usize;
    for p in plan {
        let dest = match &p.action {
            Action::Place { day, name } => {
                if !touched.contains(day) {
                    touched.push(day.clone());
                }
                a.dest.join(day).join(name)
            }
            Action::Legacy { rel } => a.dest.join(LEGACY).join(rel),
            Action::AlreadyThere { day } => {
                if !touched.contains(day) {
                    touched.push(day.clone());
                }
                continue;
            }
        };
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        done += 1;
        println!(
            "[{done}/{total}] {}",
            dest.strip_prefix(&a.dest).unwrap_or(&dest).display()
        );
        transfer(&p.src, &dest, a.move_files)
            .map_err(|e| format!("{} → {}: {e}", p.src.display(), dest.display()))?;
    }
    let deploy = if a.reports {
        Some(
            settings::resolve_deploy_dir(a.deploy.as_deref())
                .ok_or("--reports needs a Deploy Directory (--deploy DIR)")?,
        )
    } else {
        None
    };
    // Days come from filenames above; the robot clock has the last word.
    let mut i = 0;
    touched.sort();
    while i < touched.len() {
        if let Ok(more) = timeline::settle_day(&a.dest.join(&touched[i])) {
            for d in more {
                let name = d
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                if !touched.contains(&name) {
                    touched.push(name);
                }
            }
        }
        i += 1;
    }
    touched.sort();
    for day in &touched {
        let dir = a.dest.join(day);
        match timeline::Timeline::load(&dir) {
            Some(tl) => println!("timeline {day}: {} Log File(s)", tl.files.len()),
            None => println!("timeline {day}: not built"),
        }
        if let Some(deploy) = &deploy {
            match report::maybe_write_day_reports(&dir, deploy) {
                Ok(_) => {}
                Err(e) => println!("reports {day}: {e}"),
            }
        }
    }
    if a.move_files {
        remove_empty_dirs(&a.src);
    }
    println!("done: {} Day(s) in {}", touched.len(), a.dest.display());
    Ok(())
}

/// Copy (keeping the modified time) or move, via a temp name so a cut-off run leaves no
/// half-written Log File under its real name.
fn transfer(src: &Path, dest: &Path, move_files: bool) -> std::io::Result<()> {
    if move_files && fs::rename(src, dest).is_ok() {
        return Ok(());
    }
    let tmp = dest.with_file_name(format!(
        ".{}.part",
        dest.file_name().and_then(|n| n.to_str()).unwrap_or("file")
    ));
    fs::copy(src, &tmp)?;
    if let Ok(mtime) = fs::metadata(src).and_then(|m| m.modified()) {
        if let Ok(f) = fs::OpenOptions::new().write(true).open(&tmp) {
            let _ = f.set_modified(mtime);
        }
    }
    fs::rename(&tmp, dest)?;
    if move_files {
        fs::remove_file(src)?;
    }
    Ok(())
}

fn remove_empty_dirs(dir: &Path) {
    let Ok(read) = fs::read_dir(dir) else { return };
    for e in read.flatten() {
        let p = e.path();
        if p.is_dir() {
            remove_empty_dirs(&p);
            let _ = fs::remove_dir(&p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("pq-migrate-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn event_folders_become_day_folders_and_extras_go_to_legacy() {
        let root = tmp("plan");
        let src = root.join("old");
        let q17 = src.join("DCMP").join("CANCMP_Q17");
        fs::create_dir_all(&q17).unwrap();
        fs::write(q17.join("akit_26-04-10_21-58-05_cancmp_q17.wpilog"), b"a").unwrap();
        fs::write(q17.join("akit_26-04-10_22-00-43_cancmp_q17.wpilog"), b"bb").unwrap();
        fs::write(q17.join("CANCMP_Q17_rio_2026-04-10_21-58-02.hoot"), b"c").unwrap();
        fs::write(q17.join("test-report.html"), b"<html>").unwrap();
        let dest = root.join("new");
        let p = plan(&src, &dest);
        let places: Vec<_> = p
            .iter()
            .filter_map(|x| match &x.action {
                Action::Place { day, .. } => Some(day.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(places, vec!["2026-04-10"; 3]);
        assert!(p.iter().any(|x| x.action
            == Action::Legacy {
                rel: PathBuf::from("DCMP")
                    .join("CANCMP_Q17")
                    .join("test-report.html")
            }));

        let a = Args {
            src: src.clone(),
            dest: dest.clone(),
            apply: true,
            move_files: false,
            reports: false,
            deploy: None,
        };
        apply(&a, &p).unwrap();
        let day = dest.join("2026-04-10");
        assert!(day.join("timeline.json").is_file());
        assert!(day
            .join("akit_26-04-10_22-00-43_cancmp_q17.wpilog")
            .is_file());
        assert!(
            q17.join("akit_26-04-10_21-58-05_cancmp_q17.wpilog")
                .is_file(),
            "copy keeps source"
        );

        // Re-running finds everything already there.
        let again = plan(&src, &dest);
        assert!(again
            .iter()
            .all(|x| !matches!(x.action, Action::Place { .. })));
    }

    #[test]
    fn same_name_different_file_gets_a_suffix() {
        let root = tmp("dup");
        let src = root.join("old");
        fs::create_dir_all(src.join("a")).unwrap();
        fs::create_dir_all(src.join("b")).unwrap();
        fs::write(src.join("a").join("rio_2026-04-10_21-58-02.hoot"), b"one").unwrap();
        fs::write(src.join("b").join("rio_2026-04-10_21-58-02.hoot"), b"two!").unwrap();
        let p = plan(&src, &root.join("new"));
        let names: Vec<_> = p
            .iter()
            .filter_map(|x| match &x.action {
                Action::Place { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            names,
            vec![
                "rio_2026-04-10_21-58-02.hoot",
                "rio_2026-04-10_21-58-02-2.hoot"
            ]
        );
    }
}

#[cfg(test)]
mod in_place_tests {
    use super::*;

    #[test]
    fn in_place_move_then_rerun_is_a_no_op() {
        let root = std::env::temp_dir().join(format!("pq-migrate-inplace-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let q = root.join("ChezyChamps").join("cc_Q12");
        fs::create_dir_all(&q).unwrap();
        fs::write(q.join("akit_26-09-19_18-48-24_cc_q12.wpilog"), b"a").unwrap();
        fs::write(q.join("postmatch.json"), b"{}").unwrap();
        let a = Args {
            src: root.clone(),
            dest: root.clone(),
            apply: true,
            move_files: true,
            reports: false,
            deploy: None,
        };
        apply(&a, &plan(&root, &root)).unwrap();
        assert!(root
            .join("2026-09-19")
            .join("akit_26-09-19_18-48-24_cc_q12.wpilog")
            .is_file());
        assert!(root
            .join(LEGACY)
            .join("ChezyChamps")
            .join("cc_Q12")
            .join("postmatch.json")
            .is_file());
        assert!(
            !root.join("ChezyChamps").exists(),
            "emptied event folders are removed"
        );
        assert!(plan(&root, &root).is_empty());
    }
}
