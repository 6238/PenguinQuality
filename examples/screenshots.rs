//! Screenshot driver for design work: walks Penguin Quality (and the Match Simulator) through
//! every view against a fake robot on NT4 port 5811, capturing each window with
//! `tools/screenshots/pq-ui.ps1` (UI Automation clicks + PrintWindow). Windows only.
//!
//! ```powershell
//! cargo build --release; cargo build --release --example screenshots
//! .\target\release\examples\screenshots.exe <OUT_DIR> <DEPLOY_DIR> <SEASON> <SCRATCH_SANDBOX> [sim]
//! ```
//! - `OUT_DIR` gets `out\NN-view.png` (`out-sim\` with `sim`, which only captures the simulator).
//! - `DEPLOY_DIR` holds rules.yaml / names.yaml / checklist.yaml: a Names File with `buses:` for
//!   the Wiring Map, and a `wiring` Rule with `when: postmatch` for wiring Failures.
//! - `SEASON` is a Day-layout season folder (uses its 2026-04-10 and 2026-04-11 Days).
//! - `SCRATCH_SANDBOX` is wiped; keep it short, since its path shows in the screenshots.
//!
//! It drives the mouse and keyboard; don't touch them while it runs (~10 min).
//! `tools/screenshots/sheet.ps1 -Dir out -Out sheet.png -From 1 -To 9` makes a contact sheet.
use penguin_quality::matchsim::corpus::{self, DropDirs, Entry, EntryKind};
use penguin_quality::matchsim::nt_server::{NtServer, Val};
use penguin_quality::matchsim::synth;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::AtomicUsize;
use std::time::{Duration, Instant};

const PORT: u16 = 5811;

struct Ctx {
    ps1: PathBuf,
    out: PathBuf,
    n: usize,
}

impl Ctx {
    fn ps(&self, pid: u32, action: &str, extra: &[&str]) -> String {
        let mut c = Command::new("powershell.exe");
        c.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&self.ps1)
            .args(["-Action", action, "-ProcessId", &pid.to_string()])
            .args(extra);
        let o = c.output().unwrap();
        let s = format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        s.trim().to_string()
    }
    fn click(&self, pid: u32, name: &str) -> bool {
        let r = self.ps(pid, "click", &["-Name", name]);
        let ok = r.starts_with("clicked");
        if !ok {
            println!(
                "   (click '{name}' failed: {})",
                r.lines().next().unwrap_or("")
            );
        }
        sleep(0.8);
        ok
    }
    fn shot(&mut self, pid: u32, name: &str) {
        self.n += 1;
        let file = self.out.join(format!("{:02}-{name}.png", self.n));
        self.ps(pid, "shot", &["-Out", &file.display().to_string()]);
        println!("shot {}", file.file_name().unwrap().to_string_lossy());
    }
    fn scroll(&self, pid: u32, clicks: i32) {
        self.ps(pid, "scroll", &["-Text", &clicks.to_string()]);
        sleep(0.8);
    }
    fn list(&self, pid: u32) -> String {
        self.ps(pid, "list", &[])
    }
}

fn sleep(s: f64) {
    std::thread::sleep(Duration::from_secs_f64(s));
}

struct Sandbox {
    home: PathBuf,
    logs: PathBuf,
    ds: PathBuf,
    photon: PathBuf,
}

fn launch_pq(sb: &Sandbox, extra_env: &[(&str, &str)]) -> Child {
    let exe = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("penguin-quality.exe");
    let mut c = Command::new(exe);
    c.env("PENGUIN_QUALITY_HOME", &sb.home)
        .env("PENGUIN_QUALITY_ROBOT", format!("127.0.0.1:{PORT}"))
        .env("PENGUIN_QUALITY_ROBOT_LOCAL_LOGS", &sb.logs)
        .env("PENGUIN_QUALITY_DS", &sb.ds)
        .env("PENGUIN_QUALITY_PHOTON_FROM", &sb.photon)
        .env("PENGUIN_QUALITY_CLOUD", "off")
        .env_remove("PENGUIN_QUALITY_SANDBOX")
        .env_remove("PENGUIN_QUALITY_DEPLOY")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (k, v) in extra_env {
        c.env(k, v);
    }
    c.spawn().unwrap()
}

fn place(ctx: &Ctx, pid: u32) {
    // wait for the window
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(20) {
        if ctx.list(pid).contains("Penguin Quality") || ctx.list(pid).contains("PQ Match") {
            break;
        }
        sleep(0.5);
    }
    ctx.ps(pid, "place", &["-Text", "40,40,2400,1700"]);
    sleep(1.0);
}

fn fms(nt: &NtServer, on: bool, enabled: bool) {
    let mut w = 32;
    if on {
        w |= 16;
    }
    if enabled {
        w |= 1;
    }
    nt.set("/FMSInfo/FMSControlData", Val::Int(w));
    nt.set("/DriverStation/FMSAttached", Val::Bool(on));
    nt.set("/DriverStation/Enabled", Val::Bool(enabled));
}

fn wait_led(nt: &NtServer, secs: u64) -> Option<String> {
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(secs) {
        if let Some(v) = nt.client_value("/PenguinQuality/Verdict") {
            return Some(v);
        }
        sleep(0.3);
    }
    None
}

fn play(nt: &NtServer, sb: &Sandbox, e: &Entry, clock: &mut i64) -> Option<String> {
    fms(nt, true, true);
    sleep(5.0);
    let (start, anchor) = corpus::place(e, chrono::Utc::now().timestamp(), *clock);
    *clock = start + e.duration_s;
    corpus::drop_entry(
        e,
        &DropDirs {
            robot_logs: &sb.logs,
            ds: &sb.ds,
            photon: &sb.photon,
        },
        anchor,
    )
    .unwrap();
    nt.clear_client_values();
    fms(nt, false, false);
    let v = wait_led(nt, 180);
    sleep(2.5);
    v
}

fn sim_shots(ctx: &mut Ctx, base: &Path, season: &Path, design_deploy: &Path) {
    // ---------- Match Simulator ----------
    let simhome = base.join("SimHome");
    let simdir = simhome.join("matchsim");
    std::fs::create_dir_all(&simdir).unwrap();
    let cfg = serde_json::json!({
        "corpus": season.join("2026-04-10"), "deploy": design_deploy,
        "queue_s": 4, "auto_s": 4, "teleop_s": 6, "post_s": 3, "utility_s": 6,
        "pit_gap_s": 30, "auto_advance": false, "matches_only": true
    });
    std::fs::write(simdir.join("matchsim.json"), cfg.to_string()).unwrap();
    let sim_exe = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("pq-matchsim.exe");
    let mut sim = Command::new(sim_exe)
        .env("PENGUIN_QUALITY_HOME", &simhome)
        .spawn()
        .unwrap();
    let spid = sim.id();
    place(&ctx, spid);
    sleep(12.0);
    ctx.shot(spid, "sim-ready");
    ctx.click(spid, "Launch Penguin Quality");
    sleep(9.0);
    ctx.shot(spid, "sim-pq-launched");
    ctx.click(spid, "▶ Play next*");
    sleep(1.5);
    ctx.shot(spid, "sim-queued");
    sleep(4.0);
    ctx.shot(spid, "sim-auto");
    sleep(4.5);
    ctx.shot(spid, "sim-teleop");
    sleep(2.8);
    ctx.shot(spid, "sim-match-over-fms-attached");
    sleep(10.7);
    ctx.shot(spid, "sim-after-match-led");
    ctx.click(spid, "Run Utility Mode");
    sleep(2.0);
    ctx.shot(spid, "sim-utility-mode-running");
    sleep(10.0);
    // a normal (non-sandbox) Penguin Quality pointed at the simulator
    let mut outside = launch_pq(
        &Sandbox {
            home: base.join("Outside"),
            logs: base.join("Outside/logs"),
            ds: base.join("Outside/ds"),
            photon: base.join("Outside/photon"),
        },
        &[("PENGUIN_QUALITY_ROBOT", "127.0.0.1")],
    );
    sleep(10.0);
    ctx.shot(spid, "sim-outside-pq-warning");
    ctx.scroll(spid, -40);
    ctx.shot(spid, "sim-log");
    let _ = outside.kill();
    let _ = sim.kill();
    let _ = Command::new("taskkill")
        .args(["/IM", "penguin-quality.exe", "/F"])
        .output();
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let root = PathBuf::from(&a[1]);
    let design_deploy = PathBuf::from(&a[2]);
    let season = PathBuf::from(&a[3]);
    if a.get(5).map(String::as_str) == Some("sim") {
        let base = PathBuf::from(&a[4]);
        let _ = std::fs::remove_dir_all(base.join("SimHome"));
        let mut ctx = Ctx {
            ps1: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tools/screenshots/pq-ui.ps1"),
            out: root.join("out-sim"),
            n: 39,
        };
        let _ = std::fs::remove_dir_all(&ctx.out);
        std::fs::create_dir_all(&ctx.out).unwrap();
        sim_shots(&mut ctx, &base, &season, &design_deploy);
        return;
    }
    let out = root.join("out");
    let _ = std::fs::remove_dir_all(root.join("sb"));
    let _ = std::fs::remove_dir_all(&out);
    std::fs::create_dir_all(&out).unwrap();
    let base = PathBuf::from(&a[4]);
    let _ = std::fs::remove_dir_all(&base);
    let sb = Sandbox {
        home: base.join("PenguinQuality"),
        logs: base.join("robot/logs"),
        ds: base.join("ds"),
        photon: base.join("photon"),
    };
    let rdep = base.join("robot/src/main/deploy");
    for d in [&sb.home, &sb.logs, &rdep, &sb.ds, &sb.photon] {
        std::fs::create_dir_all(d).unwrap();
    }
    for e in std::fs::read_dir(&design_deploy).unwrap().flatten() {
        std::fs::copy(e.path(), rdep.join(e.file_name())).unwrap();
    }
    let rs = penguin_quality::report::load_ruleset(&rdep.join("rules.yaml")).unwrap();
    let (_, names) = penguin_quality::report::load_deploy(&rdep).unwrap();
    let ufield = penguin_quality::report::ruleset_utility_mode_field(&rs).to_string();

    println!("scanning matches …");
    let mut entries: Vec<Entry> = Vec::new();
    for day in ["2026-04-10", "2026-04-11"] {
        entries.extend(
            corpus::scan(
                &season.join(day),
                Some(&rs),
                &root.join("scan.json"),
                &AtomicUsize::new(0),
            )
            .into_iter()
            .filter(|e| e.kind == EntryKind::Match),
        );
    }
    for e in &entries {
        println!("  {}", e.label);
    }
    let find = |s: &str| {
        entries
            .iter()
            .find(|e| e.label.starts_with(s))
            .cloned()
            .unwrap()
    };

    let mut ctx = Ctx {
        ps1: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tools/screenshots/pq-ui.ps1"),
        out: out.clone(),
        n: 0,
    };
    let nt = NtServer::start(PORT);
    nt.set_online(false);
    fms(&nt, false, false);
    nt.set(&ufield, Val::Str(String::new()));

    // ---------- no robot, no deploy ----------
    let mut pq = launch_pq(&sb, &[]);
    let pid = pq.id();
    place(&ctx, pid);
    sleep(2.0);
    ctx.shot(pid, "postmatch-empty-no-robot");
    ctx.click(pid, "Prematch");
    ctx.shot(pid, "prematch-waiting-no-deploy");
    ctx.click(pid, "Wiring");
    ctx.shot(pid, "wiring-no-deploy");

    // ---------- robot connected ----------
    nt.set_online(true);
    sleep(9.0);
    ctx.click(pid, "Postmatch");
    ctx.shot(pid, "postmatch-ready-connected");
    ctx.click(pid, "Prematch");
    ctx.shot(pid, "prematch-checklist-shop-day");
    ctx.ps(pid, "keys", &["-Text", "Q18"]);
    sleep(1.2);
    ctx.shot(pid, "prematch-checklist-fresh");
    for label in [
        "Fresh charged battery installed & strapped",
        "Bumpers bolted & correct alliance color",
    ] {
        ctx.click(pid, label);
    }
    ctx.shot(pid, "prematch-checklist-partial");
    for label in [
        "Swerve module & wheel fasteners checked",
        "Camera lenses clean & mounts tight",
        "Intake, hopper & shooter fasteners checked",
    ] {
        ctx.click(pid, label);
    }
    ctx.shot(pid, "prematch-checklist-complete");

    // ---------- wiring: no report, then live ----------
    ctx.click(pid, "Wiring");
    ctx.shot(pid, "wiring-no-report");
    if let Some(layout) = &names.wiring {
        let mut i = 0;
        for bus in &layout.buses {
            for d in &bus.chain {
                let key = format!(
                    "/PenguinQuality/Wiring/{}/{}-{}",
                    bus.name,
                    d.kind.key_name(),
                    d.id
                );
                // a couple of flaky / dropped devices so the live map has something to say
                let connected = !(i == 7 || i == 8);
                nt.set(&format!("{key}/Connected"), Val::Bool(connected));
                i += 1;
            }
        }
    }
    ctx.click(pid, "Live");
    ctx.shot(pid, "wiring-live-not-connected");
    ctx.click(pid, "Connect");
    sleep(2.0);
    // flip a device mid-watch so it shows as flaky
    if let Some(layout) = &names.wiring {
        if let Some(d) = layout
            .buses
            .first()
            .and_then(|b| b.chain.get(3).map(|d| (b.name.clone(), d.clone())))
        {
            let key = format!(
                "/PenguinQuality/Wiring/{}/{}-{}/Connected",
                d.0,
                d.1.kind.key_name(),
                d.1.id
            );
            nt.set(&key, Val::Bool(false));
            sleep(1.2);
            nt.set(&key, Val::Bool(true));
        }
    }
    sleep(2.0);
    ctx.shot(pid, "wiring-live");
    ctx.scroll(pid, -15);
    ctx.shot(pid, "wiring-live-scrolled");
    ctx.click(pid, "From Report");

    // ---------- Utility Mode with no Prematch in the logs ----------
    ctx.click(pid, "Prematch");
    ctx.ps(pid, "keys", &["-Text", ""]);
    nt.set(&ufield, Val::Str("PitCheck".into()));
    fms(&nt, false, true);
    sleep(4.0);
    ctx.shot(pid, "prematch-utility-running");
    fms(&nt, false, false);
    nt.set(&ufield, Val::Str(String::new()));
    sleep(6.0);
    ctx.shot(pid, "prematch-no-report-note");

    // ---------- Prematch green, analyzing, red ----------
    let mut clock = 0i64;
    for (healthy, name) in [(true, "prematch-green"), (false, "prematch-red")] {
        nt.set(&ufield, Val::Str("PitCheck".into()));
        fms(&nt, false, true);
        sleep(4.0);
        let start = (chrono::Utc::now().timestamp() - 7).max(clock + 10);
        synth::write_prematch_log(&sb.logs, &rs, "PitCheck", start, 5, healthy).unwrap();
        clock = start + synth::log_len_s(5);
        nt.clear_client_values();
        fms(&nt, false, false);
        nt.set(&ufield, Val::Str(String::new()));
        if healthy {
            sleep(0.15);
            ctx.shot(pid, "prematch-analyzing");
        }
        wait_led(&nt, 60);
        sleep(2.5);
        ctx.shot(pid, name);
        ctx.scroll(pid, -15);
        ctx.shot(pid, &format!("{name}-scrolled"));
        ctx.scroll(pid, 30);
    }
    if ctx.click(pid, "Silence") {
        ctx.shot(pid, "prematch-red-after-silencing");
        nt.set(&ufield, Val::Str("PitCheck".into()));
        fms(&nt, false, true);
        sleep(4.0);
        let start = (chrono::Utc::now().timestamp() - 7).max(clock + 10);
        synth::write_prematch_log(&sb.logs, &rs, "PitCheck", start, 5, false).unwrap();
        clock = start + synth::log_len_s(5);
        nt.clear_client_values();
        fms(&nt, false, false);
        nt.set(&ufield, Val::Str(String::new()));
        wait_led(&nt, 60);
        sleep(2.5);
        ctx.shot(pid, "prematch-green-with-silenced-failure");
        ctx.scroll(pid, -40);
        ctx.shot(pid, "prematch-green-with-silenced-failure-bottom");
        ctx.scroll(pid, 40);
    }

    // ---------- Matches ----------
    ctx.click(pid, "Postmatch");
    fms(&nt, true, false);
    sleep(6.0);
    ctx.shot(pid, "header-in-match-fms");
    fms(&nt, false, false);
    let q25 = find("CANCMP 25");
    let v = play(&nt, &sb, &q25, &mut clock);
    println!("Q25 → {v:?}");
    ctx.shot(
        pid,
        &format!("postmatch-{}", v.clone().unwrap_or("none".into())),
    );
    ctx.scroll(pid, -15);
    ctx.shot(
        pid,
        &format!("postmatch-{}-scrolled", v.unwrap_or("none".into())),
    );
    ctx.scroll(pid, 30);

    let q17 = find("CANCMP 17");
    let v = play(&nt, &sb, &q17, &mut clock);
    println!("Q17 → {v:?}");
    ctx.shot(pid, "postmatch-red-failures");
    ctx.scroll(pid, -10);
    ctx.shot(pid, "postmatch-red-failures-scrolled");
    ctx.scroll(pid, -20);
    ctx.shot(pid, "postmatch-red-failures-bottom");
    if ctx.click(pid, "Wiring map") {
        ctx.shot(pid, "postmatch-wiring-map-expanded");
        ctx.scroll(pid, -20);
        ctx.shot(pid, "postmatch-wiring-map-expanded-bottom");
    }
    if ctx.click(pid, "Open in Wiring tab →") {
        ctx.shot(pid, "wiring-from-red-report");
        ctx.scroll(pid, -15);
        ctx.shot(pid, "wiring-from-red-report-scrolled");
    }
    ctx.click(pid, "Postmatch");
    ctx.scroll(pid, 40);

    // ---------- Silence ----------
    if ctx.click(pid, "Silence") {
        ctx.shot(pid, "postmatch-after-silencing");
        ctx.scroll(pid, -40);
        ctx.shot(pid, "postmatch-silenced-rules-card");
        ctx.scroll(pid, 40);
    }
    // Wiring tab from a green Report
    ctx.click(pid, "Postmatch");
    let q25b = find("CANCMP 55");
    let v = play(&nt, &sb, &q25b, &mut clock);
    println!("Q55 → {v:?}");
    ctx.shot(pid, "postmatch-another-match");
    if ctx.click(pid, "Open in Wiring tab →") {
        ctx.shot(pid, "wiring-from-report");
    }

    // robot unplugged
    ctx.click(pid, "Postmatch");
    nt.set_online(false);
    sleep(7.0);
    ctx.shot(pid, "header-robot-unplugged");
    let _ = pq.kill();
    nt.set_online(true);

    // ---------- opened folder + Deploy override ----------
    let day = std::fs::read_dir(sb.home.join("sessions"))
        .unwrap()
        .flatten()
        .next()
        .unwrap()
        .path();
    let settings = serde_json::json!({
        "deploy_directory": rdep, "opened_folder": day, "photon_hosts": [],
        "season_directory": null, "robot_host": null, "local_robot_logs": null
    });
    std::fs::write(sb.home.join("settings.json"), settings.to_string()).unwrap();
    let mut pq = launch_pq(&sb, &[]);
    let pid = pq.id();
    place(&ctx, pid);
    sleep(6.0);
    ctx.shot(pid, "postmatch-opened-folder-deploy-override");
    let _ = pq.kill();
    std::fs::write(sb.home.join("settings.json"), "{}").unwrap();

    // ---------- the sandbox badge ----------
    let mut pq = launch_pq(&sb, &[("PENGUIN_QUALITY_SANDBOX", "1")]);
    let pid = pq.id();
    place(&ctx, pid);
    sleep(6.0);
    ctx.shot(pid, "sandbox-badge");
    let _ = pq.kill();
    sim_shots(&mut ctx, &base, &season, &design_deploy);
    println!("done → {}", out.display());
    let _ = Path::new("");
}
