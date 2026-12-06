//! Read-only Backtest of candidate Rules against past Matches in the Library
//! and Google Drive season folder. Never writes or rewrites Reports or Log Files.

use serde::Serialize;
use std::collections::{BTreeMap, HashSet};
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use crate::report::{self, FoundMatch, Names, Ruleset, Verdict};
use crate::settings;
use crate::sync;
use crate::timeline::{self, Timeline};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Debug, Clone)]
pub struct BacktestConfig {
    pub deploy: Option<PathBuf>,
    pub rule_file: Option<PathBuf>,
    pub rule_yaml: Option<String>,
    pub rule_id: Option<String>,
    pub library: Option<PathBuf>,
    pub seasons: Vec<PathBuf>,
    pub library_only: bool,
    pub season_only: bool,
    pub day: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub event: Option<String>,
    pub json: bool,
    pub show_all: bool,
    pub help: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct BacktestOutput {
    pub corpus_roots: Vec<String>,
    pub matches_evaluated: usize,
    pub elapsed_ms: u64,
    pub rules: Vec<RuleBacktestSummary>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RuleBacktestSummary {
    pub rule_id: String,
    pub title: String,
    pub total: usize,
    pub red: usize,
    pub green: usize,
    pub skip: usize,
    pub red_pct: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stats: Option<ValueStats>,
    pub red_matches: Vec<MatchOutcome>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub all_matches: Vec<MatchOutcome>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ValueStats {
    pub count: usize,
    pub min: f64,
    pub p50: f64,
    pub p90: f64,
    pub max: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct MatchOutcome {
    pub day: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    pub match_number: String,
    pub verdict: String,
    pub detail: String,
    pub measured: Vec<(String, f64)>,
    pub folder: String,
}

pub fn run(args: &[String]) -> Result<ExitCode> {
    let cfg = parse_args(args)?;
    if cfg.help {
        print_usage();
        return Ok(ExitCode::SUCCESS);
    }
    let output = execute(&cfg)?;
    if cfg.json {
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        print_human(&output, cfg.show_all);
    }
    Ok(ExitCode::SUCCESS)
}

fn parse_args(args: &[String]) -> Result<BacktestConfig> {
    let mut cfg = BacktestConfig {
        deploy: None,
        rule_file: None,
        rule_yaml: None,
        rule_id: None,
        library: None,
        seasons: Vec::new(),
        library_only: false,
        season_only: false,
        day: None,
        from: None,
        to: None,
        event: None,
        json: false,
        show_all: false,
        help: false,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => cfg.help = true,
            "--json" => cfg.json = true,
            "--all" => cfg.show_all = true,
            "--library-only" => cfg.library_only = true,
            "--season-only" => cfg.season_only = true,
            "--deploy" => {
                i += 1;
                cfg.deploy = Some(report::clean_user_path(
                    args.get(i).ok_or("--deploy needs a path")?,
                ));
            }
            "--rule-file" | "--rules" => {
                i += 1;
                cfg.rule_file = Some(report::clean_user_path(
                    args.get(i).ok_or("--rule-file needs a path")?,
                ));
            }
            "--rule-yaml" => {
                i += 1;
                cfg.rule_yaml = Some(args.get(i).ok_or("--rule-yaml needs YAML")?.clone());
            }
            "--rule-id" => {
                i += 1;
                cfg.rule_id = Some(args.get(i).ok_or("--rule-id needs an id")?.clone());
            }
            "--library" => {
                i += 1;
                cfg.library = Some(report::clean_user_path(
                    args.get(i).ok_or("--library needs a path")?,
                ));
            }
            "--season" | "--extra" | "--dir" => {
                i += 1;
                cfg.seasons.push(report::clean_user_path(
                    args.get(i).ok_or("--season needs a path")?,
                ));
            }
            "--day" => {
                i += 1;
                cfg.day = Some(args.get(i).ok_or("--day needs YYYY-MM-DD")?.clone());
            }
            "--from" => {
                i += 1;
                cfg.from = Some(args.get(i).ok_or("--from needs YYYY-MM-DD")?.clone());
            }
            "--to" => {
                i += 1;
                cfg.to = Some(args.get(i).ok_or("--to needs YYYY-MM-DD")?.clone());
            }
            "--event" => {
                i += 1;
                cfg.event = Some(args.get(i).ok_or("--event needs a name")?.clone());
            }
            flag if flag.starts_with('-') => {
                return Err(format!("unknown flag {flag}").into());
            }
            other => {
                return Err(format!("unexpected argument {other}").into());
            }
        }
        i += 1;
    }
    Ok(cfg)
}

fn print_usage() {
    eprintln!(
        "Penguin Quality — Backtest (read-only; never rewrites Reports)\n\n\
         usage: penguin-quality backtest [options]\n\n\
         options:\n\
           --rule-file FILE      Candidate Rules File or single-Rule YAML file\n\
           --rule-yaml YAML      Inline candidate Rule YAML snippet\n\
           --rule-id ID          Backtest only the Rule with this id\n\
           --deploy DIR          Deploy Directory (provides header, names.yaml, or live rules.yaml)\n\
           --season DIR          Google Drive season folder (repeatable; defaults to configured season/cloud folder)\n\
           --library DIR         Local Library folder (defaults to %LOCALAPPDATA%\\PenguinQuality\\sessions)\n\
           --library-only        Scan local Library only (skip Google Drive season folder)\n\
           --season-only         Scan Google Drive season folder only (skip local Library)\n\
           --day YYYY-MM-DD      Filter to one Pacific Day\n\
           --from YYYY-MM-DD     Filter Days >= date\n\
           --to YYYY-MM-DD       Filter Days <= date\n\
           --event NAME          Filter by event name (case-insensitive substring)\n\
           --all                 Include Green/Skip Matches in output\n\
           --json                Emit machine-readable JSON"
    );
}

fn load_candidate_and_names(cfg: &BacktestConfig) -> Result<(Ruleset, Names)> {
    let deploy = settings::resolve_deploy_dir(cfg.deploy.as_deref());
    let base_deploy = deploy
        .as_deref()
        .filter(|d| d.is_dir())
        .and_then(|d| report::load_deploy(d).ok());

    let (mut ruleset, names) = if let Some(yaml) = &cfg.rule_yaml {
        let base_rs = base_deploy.as_ref().map(|(r, _)| r);
        let rs = report::parse_candidate_ruleset(yaml, base_rs)?;
        let names = base_deploy.map(|(_, n)| n).unwrap_or_default();
        (rs, names)
    } else if let Some(file) = &cfg.rule_file {
        let text =
            fs::read_to_string(file).map_err(|e| format!("reading {}: {e}", file.display()))?;
        let base_rs = base_deploy.as_ref().map(|(r, _)| r);
        let rs = report::parse_candidate_ruleset(&text, base_rs)?;
        let names = report::load_names(file, &rs)
            .ok()
            .filter(|_| {
                file.parent()
                    .is_some_and(|p| p.join("names.yaml").is_file())
            })
            .or_else(|| base_deploy.map(|(_, n)| n))
            .unwrap_or_default();
        (rs, names)
    } else if let Some((rs, names)) = base_deploy {
        (rs, names)
    } else {
        return Err(
            "no candidate Rule or Deploy Directory — pass --rule-yaml, --rule-file, or --deploy"
                .into(),
        );
    };

    if let Some(id) = &cfg.rule_id {
        ruleset = report::filter_ruleset_by_id(ruleset, id)?;
    }
    Ok((ruleset, names))
}

fn resolve_corpus_roots(cfg: &BacktestConfig) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if !cfg.season_only {
        let lib = cfg.library.clone().unwrap_or_else(sync::library_dir);
        if lib.is_dir() {
            roots.push(lib);
        }
    }
    if !cfg.library_only {
        if !cfg.seasons.is_empty() {
            for p in &cfg.seasons {
                if p.is_dir() {
                    roots.push(p.clone());
                }
            }
        } else if let Ok(env_val) = std::env::var("PENGUIN_QUALITY_SEASON") {
            for part in env_val.split(';') {
                let p = PathBuf::from(part.trim());
                if p.is_dir() {
                    roots.push(p);
                }
            }
        } else if let Some(saved) = settings::load().season_directory {
            if saved.is_dir() {
                roots.push(saved);
            }
        } else {
            let cloud = sync::default_cloud_dir();
            if cloud.is_dir() {
                roots.push(cloud);
            }
        }
    }
    // Deduplicate identical root paths while preserving order (Library before Cloud).
    let mut seen = HashSet::new();
    roots.retain(|p| seen.insert(p.clone()));
    roots
}

struct DiscoveredMatch {
    dir: PathBuf,
    day: String,
    timeline: Timeline,
    found: FoundMatch,
}

fn collect_wpilog_dirs(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut has_wpilog = false;
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            subdirs.push(path);
        } else if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.to_ascii_lowercase().ends_with(".wpilog"))
        {
            has_wpilog = true;
        }
    }
    if has_wpilog {
        out.push(root.to_path_buf());
    }
    subdirs.sort();
    for sub in subdirs {
        collect_wpilog_dirs(&sub, out);
    }
}

fn infer_day_label(dir: &Path, timeline: &Timeline) -> String {
    if let Some(name) = dir.file_name().and_then(|n| n.to_str()) {
        if timeline::is_day_name(name) {
            return name.to_string();
        }
    }
    if let Some(f) = timeline.files.iter().find(|f| f.start > 0) {
        return timeline::pacific_day(f.start);
    }
    "unknown".into()
}

fn passes_day_filter(day: &str, cfg: &BacktestConfig) -> bool {
    if let Some(want) = &cfg.day {
        if day != want {
            return false;
        }
    }
    if let Some(from) = &cfg.from {
        if day < from.as_str() {
            return false;
        }
    }
    if let Some(to) = &cfg.to {
        if day > to.as_str() {
            return false;
        }
    }
    true
}

fn passes_event_filter(event: Option<&str>, dir: &Path, cfg: &BacktestConfig) -> bool {
    let Some(want) = &cfg.event else {
        return true;
    };
    let want_l = want.to_ascii_lowercase();
    if let Some(e) = event {
        if e.to_ascii_lowercase().contains(&want_l) {
            return true;
        }
    }
    dir.to_string_lossy().to_ascii_lowercase().contains(&want_l)
}

pub fn execute(cfg: &BacktestConfig) -> Result<BacktestOutput> {
    let started = Instant::now();
    let (ruleset, names) = load_candidate_and_names(cfg)?;
    let roots = resolve_corpus_roots(cfg);

    let mut discovered: Vec<DiscoveredMatch> = Vec::new();
    let mut seen_keys: HashSet<(String, String, String)> = HashSet::new();

    for root in &roots {
        let mut dirs = Vec::new();
        collect_wpilog_dirs(root, &mut dirs);
        for dir in dirs {
            // Fast skip when folder name is a Pacific Day outside --day/--from/--to.
            if let Some(name) = dir.file_name().and_then(|n| n.to_str()) {
                if timeline::is_day_name(name) && !passes_day_filter(name, cfg) {
                    continue;
                }
            }
            let Ok((timeline, matches)) = report::discover_dir_matches(&dir, &ruleset) else {
                continue;
            };
            if matches.is_empty() {
                continue;
            }
            let day = infer_day_label(&dir, &timeline);
            if !passes_day_filter(&day, cfg) {
                continue;
            }
            for found in matches {
                if !passes_event_filter(found.event.as_deref(), &dir, cfg) {
                    continue;
                }
                let key = (
                    day.clone(),
                    found.event.as_deref().unwrap_or("").to_ascii_lowercase(),
                    found.match_number.to_ascii_lowercase(),
                );
                if !seen_keys.insert(key) {
                    continue;
                }
                discovered.push(DiscoveredMatch {
                    dir: dir.clone(),
                    day: day.clone(),
                    timeline: timeline.clone(),
                    found,
                });
            }
        }
    }

    // Preserve rule ordering from the Ruleset.
    let mut per_rule: BTreeMap<usize, RuleAccum> = BTreeMap::new();
    let rule_index: BTreeMap<String, usize> = report::ruleset_rules(&ruleset)
        .iter()
        .enumerate()
        .map(|(idx, r)| {
            per_rule.insert(
                idx,
                RuleAccum {
                    rule_id: r.id.clone(),
                    title: r.title.clone(),
                    total: 0,
                    red: 0,
                    green: 0,
                    skip: 0,
                    values: Vec::new(),
                    red_matches: Vec::new(),
                    all_matches: Vec::new(),
                },
            );
            (r.id.clone(), idx)
        })
        .collect();

    let mut matches_evaluated = 0usize;
    for item in &discovered {
        let Ok((rep, _, _)) =
            report::evaluate_match_pieces(&item.found, &item.timeline, &ruleset, &names)
        else {
            continue;
        };
        matches_evaluated += 1;
        for res in rep.results {
            let Some(&idx) = rule_index.get(&res.rule_id) else {
                continue;
            };
            let acc = per_rule.get_mut(&idx).unwrap();
            acc.total += 1;
            let verdict_str = match res.verdict {
                Verdict::Fail => {
                    acc.red += 1;
                    "red"
                }
                Verdict::Pass => {
                    acc.green += 1;
                    "green"
                }
                Verdict::Skip => {
                    acc.skip += 1;
                    "skip"
                }
            };
            for (_, v) in &res.measured {
                if v.is_finite() {
                    acc.values.push(*v);
                }
            }
            let outcome = MatchOutcome {
                day: item.day.clone(),
                event: item.found.event.clone(),
                match_number: item.found.match_number.clone(),
                verdict: verdict_str.into(),
                detail: match &res.cause {
                    Some(c) => format!("{} — {}", res.detail, c.replace('\n', " ")),
                    None => res.detail,
                },
                measured: res.measured,
                folder: item.dir.display().to_string(),
            };
            if res.verdict == Verdict::Fail {
                acc.red_matches.push(outcome.clone());
            }
            if cfg.show_all || cfg.json {
                acc.all_matches.push(outcome);
            }
        }
    }

    let rules = per_rule
        .into_values()
        .map(|mut acc| {
            let denom = acc.red + acc.green;
            let red_pct = if denom > 0 {
                (acc.red as f64 / denom as f64) * 100.0
            } else {
                0.0
            };
            let stats = compute_value_stats(&mut acc.values);
            RuleBacktestSummary {
                rule_id: acc.rule_id,
                title: acc.title,
                total: acc.total,
                red: acc.red,
                green: acc.green,
                skip: acc.skip,
                red_pct,
                stats,
                red_matches: acc.red_matches,
                all_matches: acc.all_matches,
            }
        })
        .collect();

    Ok(BacktestOutput {
        corpus_roots: roots.iter().map(|p| p.display().to_string()).collect(),
        matches_evaluated,
        elapsed_ms: started.elapsed().as_millis() as u64,
        rules,
    })
}

struct RuleAccum {
    rule_id: String,
    title: String,
    total: usize,
    red: usize,
    green: usize,
    skip: usize,
    values: Vec<f64>,
    red_matches: Vec<MatchOutcome>,
    all_matches: Vec<MatchOutcome>,
}

fn compute_value_stats(values: &mut [f64]) -> Option<ValueStats> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = values.len();
    let pct = |p: f64| -> f64 {
        let idx = ((n - 1) as f64 * p).round() as usize;
        values[idx.min(n - 1)]
    };
    Some(ValueStats {
        count: n,
        min: values[0],
        p50: pct(0.50),
        p90: pct(0.90),
        max: values[n - 1],
    })
}

fn print_human(out: &BacktestOutput, show_all: bool) {
    println!("Penguin Quality — Backtest (read-only)");
    if out.corpus_roots.is_empty() {
        println!("Corpus:  (no existing directories)");
    } else {
        println!("Corpus:  {}", out.corpus_roots.join(" ; "));
    }
    println!(
        "Matches: {} evaluated in {} ms",
        out.matches_evaluated, out.elapsed_ms
    );
    if out.matches_evaluated == 0 {
        println!("\nNo FMS Matches found in corpus (pass --season <Google Drive season folder> if needed).");
        return;
    }
    for r in &out.rules {
        println!();
        println!(
            "{} ({}): {}/{} Red ({:.1}%), {} Green, {} Skip",
            r.title, r.rule_id, r.red, r.total, r.red_pct, r.green, r.skip
        );
        if let Some(st) = &r.stats {
            println!(
                "  measured (n={}): min={:.3}  p50={:.3}  p90={:.3}  max={:.3}",
                st.count, st.min, st.p50, st.p90, st.max
            );
        }
        let list = if show_all {
            &r.all_matches
        } else {
            &r.red_matches
        };
        if !list.is_empty() {
            for m in list {
                let label = match &m.event {
                    Some(e) => format!("{e} {}", m.match_number),
                    None => m.match_number.clone(),
                };
                println!(
                    "  [{}] {} {} — {}",
                    m.verdict.to_ascii_uppercase(),
                    m.day,
                    label,
                    m.detail
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_test_match_wpilog(path: &Path, event: &str, match_num: &str, min_volts: f64) {
        let mut buf = b"WPILOG".to_vec();
        buf.extend_from_slice(&0x0100u16.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());

        let push_rec = |buf: &mut Vec<u8>, id: u32, ts: u64, payload: &[u8]| {
            buf.push(0x3F | (3 << 4)); // entry=4, size=4, ts=8 -> wait: (3)|(3<<2)|(7<<4)=0x7F
            let _ = (id, ts, payload);
        };
        let _ = push_rec;

        fn rec(buf: &mut Vec<u8>, id: u32, ts: u64, payload: &[u8]) {
            let header = 3u8 | (3u8 << 2) | (7u8 << 4);
            buf.push(header);
            buf.extend_from_slice(&id.to_le_bytes());
            buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            buf.extend_from_slice(&ts.to_le_bytes());
            buf.extend_from_slice(payload);
        }

        fn start(buf: &mut Vec<u8>, id: u32, name: &str, ty: &str) {
            let mut p = vec![0u8];
            p.extend_from_slice(&id.to_le_bytes());
            p.extend_from_slice(&(name.len() as u32).to_le_bytes());
            p.extend_from_slice(name.as_bytes());
            p.extend_from_slice(&(ty.len() as u32).to_le_bytes());
            p.extend_from_slice(ty.as_bytes());
            p.extend_from_slice(&0u32.to_le_bytes());
            rec(buf, 0, 0, &p);
        }

        start(&mut buf, 1, "/DriverStation/FMSAttached", "boolean");
        start(&mut buf, 2, "/DriverStation/Enabled", "boolean");
        start(&mut buf, 3, "/DriverStation/EventName", "string");
        start(&mut buf, 4, "/DriverStation/MatchNumber", "string");
        start(&mut buf, 5, "/SystemStats/BatteryVoltage", "double");

        rec(&mut buf, 1, 100_000, &[1]);
        rec(&mut buf, 2, 100_000, &[1]);
        rec(&mut buf, 3, 100_000, event.as_bytes());
        rec(&mut buf, 4, 100_000, match_num.as_bytes());
        rec(&mut buf, 5, 100_000, &12.2f64.to_le_bytes());
        rec(&mut buf, 5, 500_000, &min_volts.to_le_bytes());
        rec(&mut buf, 2, 1_000_000, &[0]);
        rec(&mut buf, 1, 1_000_000, &[0]);

        fs::write(path, buf).unwrap();
    }

    #[test]
    fn backtest_scans_library_and_season_without_writing_reports() {
        let root = std::env::temp_dir().join("pq-backtest-readonly");
        let _ = fs::remove_dir_all(&root);
        let lib_day = root.join("lib").join("2026-10-20");
        let season_match1 = root.join("season").join("ChezyChamps").join("cc_Q1");
        let season_match2 = root.join("season").join("ChezyChamps").join("cc_Q2");
        fs::create_dir_all(&lib_day).unwrap();
        fs::create_dir_all(&season_match1).unwrap();
        fs::create_dir_all(&season_match2).unwrap();

        // Q1 exists in both Library and Season (should be deduplicated!).
        write_test_match_wpilog(
            &lib_day.join("akit_2026-10-20_10-00-00.wpilog"),
            "cc",
            "Q1",
            10.5,
        );
        write_test_match_wpilog(
            &season_match1.join("akit_2026-10-20_10-00-00.wpilog"),
            "cc",
            "Q1",
            10.5,
        );
        // Q2 exists only in Season and dips below 9.0V.
        write_test_match_wpilog(
            &season_match2.join("akit_2026-10-20_11-00-00.wpilog"),
            "cc",
            "Q2",
            7.8,
        );

        let cfg = BacktestConfig {
            deploy: None,
            rule_file: None,
            rule_yaml: Some(
                "id: batt_min\ntitle: Battery Min\nfield: /SystemStats/BatteryVoltage\ncheck: min\nexpr: \"value >= 9.0\"\n"
                    .into(),
            ),
            rule_id: None,
            library: Some(root.join("lib")),
            seasons: vec![root.join("season")],
            library_only: false,
            season_only: false,
            day: None,
            from: None,
            to: None,
            event: None,
            json: false,
            show_all: true,
            help: false,
        };

        let out = execute(&cfg).unwrap();
        assert_eq!(out.matches_evaluated, 2);
        assert_eq!(out.rules.len(), 1);
        let r = &out.rules[0];
        assert_eq!(r.red, 1);
        assert_eq!(r.green, 1);
        assert_eq!(r.red_matches.len(), 1);
        assert_eq!(r.red_matches[0].match_number, "Q2");
        let st = r.stats.as_ref().unwrap();
        assert!((st.min - 7.8).abs() < 1e-6);
        assert!((st.max - 10.5).abs() < 1e-6);

        // Strictly read-only: NO timeline.json or postmatch-*.json written anywhere!
        assert!(!lib_day.join("timeline.json").exists());
        assert!(!season_match1.join("timeline.json").exists());
        assert!(!season_match2.join("postmatch-cc-Q2.json").exists());

        let _ = fs::remove_dir_all(&root);
    }
}
