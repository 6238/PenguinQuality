//! Penguin Quality — pit-crew UI. CLI `sync`, `rebuild`, `backtest`, `publish`, and `report` work directly.

use penguin_quality::report::{self, Result};
use penguin_quality::{
    backtest, diagnostics, migrate, nt, phoenix, settings, shortcut, sync, timeline, ui, update,
};
use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    report::enable_ansi();
    // macOS LaunchServices can pass `-psn_0_...` when launching a `.app` bundle from Finder;
    // strip it so double-clicking the app opens the GUI instead of routing to the CLI parser.
    let args: Vec<String> = env::args()
        .skip(1)
        .filter(|a| !a.starts_with("-psn_"))
        .collect();
    let role = match args.first().map(String::as_str) {
        Some("sync") => "sync",
        None => "gui",
        _ => "cli",
    };
    diagnostics::install_panic_hook(role);
    match args.first().map(String::as_str) {
        Some("sync") => match sync::run(&args[1..]) {
            Ok(code) => code,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::from(2)
            }
        },
        Some("backtest") => match backtest::run(&args[1..]) {
            Ok(code) => code,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::from(2)
            }
        },
        Some("publish") => match nt::run_cli(&args[1..]) {
            Ok(code) => code,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::from(2)
            }
        },
        Some("install") | Some("shortcut") => match shortcut::run_cli(&args[1..]) {
            Ok(code) => code,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::from(2)
            }
        },
        Some("names") => match phoenix::run_cli(&args[1..]) {
            Ok(code) => code,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::from(2)
            }
        },
        Some("migrate") => match migrate::run_cli(&args[1..]) {
            Ok(code) => code,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::from(2)
            }
        },
        Some("rebuild") => match rebuild_library() {
            Ok(code) => code,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::from(2)
            }
        },
        Some("--version") | Some("-V") => {
            println!("penguin-quality {}", update::VERSION);
            ExitCode::SUCCESS
        }
        Some("--export-ico") => {
            let Some(dest) = args.get(1) else {
                eprintln!("usage: penguin-quality --export-ico <path.ico> [--sim]");
                return ExitCode::from(2);
            };
            let variant = if args.iter().skip(2).any(|a| a == "--sim") {
                penguin_quality::icon::Variant::MatchSim
            } else {
                penguin_quality::icon::Variant::App
            };
            match std::fs::write(dest, penguin_quality::icon::ico_bytes(variant)) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::from(2)
                }
            }
        }
        Some("report") | Some("--help") | Some("-h") => match run_report(&args) {
            Ok(code) => code,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::from(2)
            }
        },
        Some(other) if other.starts_with('-') && other != "--help" => match run_report(&args) {
            Ok(code) => code,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::from(2)
            }
        },
        None => {
            if shortcut::maybe_auto_install_on_launch() {
                return ExitCode::SUCCESS;
            }
            match ui::run() {
                // The app may have closed itself to restart into an update.
                Ok(()) => update::after_ui(),
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::from(2)
                }
            }
        }
        Some(_) => match run_report(&args) {
            Ok(code) => code,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::from(2)
            }
        },
    }
}

fn rebuild_library() -> Result<ExitCode> {
    let lib = sync::library_dir();
    let days = timeline::rebuild_library(&lib)?;
    if days.is_empty() {
        println!("no Day folders in {}", lib.display());
    } else {
        println!("rebuilt {} Day(s) in {}", days.len(), lib.display());
        for day in days {
            println!("  {day}");
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn run_report(args: &[String]) -> Result<ExitCode> {
    if matches!(
        args.first().map(String::as_str),
        Some("-h") | Some("--help")
    ) {
        print_usage();
        return Ok(ExitCode::SUCCESS);
    }
    let parsed = parse_args(args)?;
    let (ruleset, names) = if let Some(rules_path) = parsed.rules {
        let ruleset = report::load_ruleset(&rules_path)?;
        let names = report::load_names(&rules_path, &ruleset)?;
        (ruleset, names)
    } else if let Some(deploy) = settings::resolve_deploy_dir(parsed.deploy.as_deref()) {
        report::load_deploy(&deploy)?
    } else {
        return Err(
            "no Deploy Directory configured — pass --deploy <robot/src/main/deploy>, \
             set PENGUIN_QUALITY_DEPLOY, pick one in the app, or pass --rules <file>"
                .into(),
        );
    };
    let logs = report::discover_wpilogs(&parsed.path)?;
    if logs.is_empty() {
        return Err(format!("no .wpilog files under {}", parsed.path.display()).into());
    }
    let mut any_fail = false;
    for (i, log) in logs.iter().enumerate() {
        if i > 0 {
            println!();
        }
        let evaluated = report::evaluate_log(log, &ruleset, &names)?;
        report::print_report(&evaluated);
        if evaluated.red() {
            any_fail = true;
        }
    }
    Ok(if any_fail {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    })
}

struct ReportArgs {
    path: PathBuf,
    deploy: Option<PathBuf>,
    rules: Option<PathBuf>,
}

fn parse_args(args: &[String]) -> Result<ReportArgs> {
    let mut path: Option<PathBuf> = None;
    let mut deploy: Option<PathBuf> = None;
    let mut rules: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "report" => {}
            "--deploy" => {
                i += 1;
                deploy = Some(report::clean_user_path(
                    args.get(i).ok_or("--deploy needs a path")?,
                ));
            }
            "--rules" => {
                i += 1;
                rules = Some(report::clean_user_path(
                    args.get(i).ok_or("--rules needs a path")?,
                ));
            }
            "-h" | "--help" => {
                print_usage();
                std::process::exit(0);
            }
            flag if flag.starts_with('-') => {
                return Err(format!("unknown flag {flag}").into());
            }
            other => {
                if path.is_some() {
                    return Err("expected a single match path".into());
                }
                path = Some(report::clean_user_path(other));
            }
        }
        i += 1;
    }
    let path = path.ok_or_else(|| {
        print_usage();
        "missing path to a .wpilog or match folder"
    })?;
    Ok(ReportArgs {
        path,
        deploy,
        rules,
    })
}

fn print_usage() {
    eprintln!(
        "Penguin Quality\n\n\
         usage:\n\
         penguin-quality\n\
         penguin-quality sync [--robot HOST] [--photon HOST]... [--no-photon] [--deploy DIR] [--from DIR] [--photon-from DIR] [--ds DIR] [--out DIR] [--cloud DIR] [--no-cloud] [--once] [--dry-run]\n\
         penguin-quality backtest [--rule-file FILE | --rule-yaml YAML] [--rule-id ID] [--deploy DIR] [--season DIR] [--day YYYY-MM-DD] [--from YYYY-MM-DD] [--to YYYY-MM-DD] [--event NAME] [--json]\n\
         penguin-quality publish [--robot HOST] [--verdict green|red] [--kind prematch|postmatch] [--label TEXT] [--summary TEXT]\n\
         penguin-quality rebuild\n\
         penguin-quality install [--no-copy] [--sim]\n\
         penguin-quality migrate <OLD_FOLDER> <NEW_SEASON_FOLDER> [--apply] [--move] [--reports [--deploy DIR]]\n\
         penguin-quality [report] <wpilog-or-folder> [--deploy DIR] [--rules FILE]\n\n\
         No args opens the app. sync pulls rio + DS + PhotonVision Log Files into Day folders. backtest evaluates candidate Rules read-only. report prints a Match or .wpilog. install puts a Penguin Quality shortcut on the Desktop."
    );
}
