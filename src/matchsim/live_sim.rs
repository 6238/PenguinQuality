//! Feed the real Live Watch subscriptions and diagnostic client over loopback.
use super::nt_server::{NtServer, Val};
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

const CONSOLE: &str = "/AdvantageKit/RealOutputs/Console";
const TIME: &str = "/AdvantageKit/Timestamp";
const LINK: &str = "/AdvantageKit/Drive/LeftMotorConnected";
const BROWN: &str = "/AdvantageKit/SystemStats/BrownedOut";
const OFF: &str = "/AdvantageKit/SystemStats/CANBus/OffCount";
const COMMS: &str = "/AdvantageKit/SystemStats/CommsDisableCount";
const ACTIONS: [&str; 8] = [
    "Never answered",
    "Device dropout",
    "Brownout",
    "CAN bus off",
    "Comms disable",
    "Code crash",
    "Robot program restarted",
    "Phoenix device firmware",
];

#[derive(Default)]
struct Diagnostic {
    mixed: AtomicBool,
    requests: AtomicUsize,
}

pub(super) struct LiveSim {
    diag: Arc<Diagnostic>,
    port: Option<u16>,
    counters: [i64; 2],
    time: i64,
}

impl LiveSim {
    pub(super) fn new(nt: &NtServer, port: u16) -> Self {
        let diag = Arc::new(Diagnostic::default());
        let port = TcpListener::bind(("127.0.0.1", port))
            .ok()
            .and_then(|listener| {
                let bound = listener.local_addr().ok()?.port();
                listener.set_nonblocking(true).ok()?;
                let weak = Arc::downgrade(&diag);
                std::thread::spawn(move || {
                    while let Some(state) = weak.upgrade() {
                        let Ok((mut socket, _)) = listener.accept() else {
                            std::thread::sleep(Duration::from_millis(50));
                            continue;
                        };
                        let _ = socket.set_read_timeout(Some(Duration::from_secs(1)));
                        let mut buf = [0; 1024];
                        let Ok(n) = socket.read(&mut buf) else {
                            continue;
                        };
                        if !buf[..n].starts_with(b"GET /?action=getdevices ") {
                            continue;
                        }
                        let mut body =
                            include_str!("../../tests/fixtures/phoenix_getdevices_sim.json")
                                .to_owned();
                        if state.mixed.load(Ordering::Relaxed) {
                            body = body.replacen("26.70.0.0", "26.70.1.0", 1);
                        }
                        state.requests.fetch_add(1, Ordering::Relaxed);
                        let _ = write!(
                            socket,
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                    }
                });
                Some(bound)
            });
        let mut sim = Self {
            diag,
            port,
            counters: [0, 0],
            time: 100_000_000,
        };
        sim.restore(nt);
        sim
    }
    fn restore(&mut self, nt: &NtServer) {
        nt.set(CONSOLE, Val::Str(String::new()));
        nt.set(LINK, Val::Bool(true));
        nt.set(BROWN, Val::Bool(false));
        nt.set(OFF, Val::Int(self.counters[0]));
        nt.set(COMMS, Val::Int(self.counters[1]));
        nt.set(TIME, Val::Int(self.time));
        self.diag.mixed.store(false, Ordering::Relaxed);
    }
    fn inject(&mut self, nt: &NtServer, index: usize) {
        match index {
            0 => nt.set(
                CONSOLE,
                Val::Str(
                    "Error at talon fx 55 (\"rio\"): Device firmware could not be retrieved.\n"
                        .into(),
                ),
            ),
            1 => nt.set(LINK, Val::Bool(false)),
            2 => nt.set(BROWN, Val::Bool(true)),
            3 | 4 => {
                self.counters[index - 3] += 1;
                nt.set([OFF, COMMS][index - 3], Val::Int(self.counters[index - 3]));
            }
            5 => nt.set(
                CONSOLE,
                Val::Str("Exception in thread \"main\" java.lang.IllegalStateException\n".into()),
            ),
            6 => {
                self.time /= 2;
                nt.set(TIME, Val::Int(self.time));
            }
            7 => self.diag.mixed.store(true, Ordering::Relaxed),
            _ => unreachable!(),
        }
    }
    pub(super) fn ui(&mut self, ui: &mut eframe::egui::Ui, nt: &NtServer) {
        ui.strong("Live Watch");
        ui.horizontal_wrapped(|ui| {
            for (index, label) in ACTIONS.iter().enumerate() {
                if ui.button(*label).clicked() {
                    self.inject(nt, index);
                }
            }
            if ui.button("Restore signals").clicked() {
                self.restore(nt);
            }
        });
        ui.weak("Firmware runs in the pit. Failures stay until FMS attaches or detaches.");
        if self.port.is_none() {
            ui.label("Diagnostic simulator unavailable. Port 1250 is in use.");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live_watch::{watch, Snapshot};
    use std::{sync::mpsc, time::Instant};

    #[test]
    fn live_sim_all_checks_and_field_isolation() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let nt = NtServer::start(addr.port());
        let mut sim = LiveSim::new(&nt, 0);
        let port = sim.port.unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || watch(&addr.to_string(), port, |s| tx.send(s.clone()).is_ok()));
        let wait = |predicate: &dyn Fn(&Snapshot) -> bool| {
            let start = Instant::now();
            loop {
                let s = rx.recv_timeout(Duration::from_secs(10)).unwrap();
                if predicate(&s) {
                    break s;
                }
                assert!(start.elapsed() < Duration::from_secs(15), "{s:?}");
            }
        };
        wait(&|s| s.observed.contains("Comms disable"));
        assert_eq!(sim.diag.requests.load(Ordering::Relaxed), 0);
        // Pit + enabled so a timestamp reset triggers "Robot program restarted".
        nt.set("/FMSInfo/FMSControlData", Val::Int(1));
        let clean = wait(&|s| s.observed.contains("Phoenix device firmware"));
        assert!(clean.failures.is_empty());
        for (i, label) in ACTIONS.iter().enumerate() {
            sim.inject(&nt, i);
            wait(&|s| s.failures.iter().any(|f| f.starts_with(label)));
        }
        sim.restore(&nt);
        // A disabled restart in the pit auto-clears failures.
        nt.set("/FMSInfo/FMSControlData", Val::Int(0));
        nt.set(
            "/AdvantageKit/RealMetadata/BuildDate",
            Val::Str("build-1".into()),
        );
        std::thread::sleep(Duration::from_millis(150));
        nt.set(
            "/AdvantageKit/RealMetadata/BuildDate",
            Val::Str("build-2".into()),
        );
        wait(&|s| s.fms == Some(false) && s.failures.is_empty());
        nt.set("/FMSInfo/FMSControlData", Val::Int(16));
        wait(&|s| s.fms == Some(true) && s.failures.is_empty());
        let requests = sim.diag.requests.load(Ordering::Relaxed);
        sim.inject(&nt, 5);
        wait(&|s| s.failures == ["Code crash"]);
        std::thread::sleep(Duration::from_millis(2300));
        assert_eq!(requests, sim.diag.requests.load(Ordering::Relaxed));
        assert!(nt.client_value("/PenguinQuality/Verdict").is_none());
        nt.set("/FMSInfo/FMSControlData", Val::Int(0));
        wait(&|s| s.fms == Some(false) && s.observed.contains("Phoenix device firmware"));
        nt.set_online(false);
    }

    #[test]
    fn live_sim_detects_nt4_firmware_and_version_mismatch_with_diag_port_zero() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let nt = NtServer::start(addr.port());
        nt.set("/FMSInfo/FMSControlData", Val::Int(0));
        nt.set(
            "/AdvantageKit/SystemStats/OS/Version",
            Val::Str("limelightosr-2027.0.0-beta15".into()),
        );
        nt.set(
            "/PenguinQuality/Versions/wpilib",
            Val::Str("2026.2.1".into()),
        );
        nt.set(
            "/PenguinQuality/Firmware/TalonFX-1",
            Val::Str("26.70.0.0".into()),
        );
        nt.set(
            "/PenguinQuality/Firmware/TalonFX-2",
            Val::Str("26.70.0.0".into()),
        );
        nt.set(
            "/PenguinQuality/Firmware/TalonFX-54",
            Val::Str("26.3.0.0".into()),
        );
        let (tx, rx) = mpsc::channel();
        // diag_port = 0: NEVER touches port 1250!
        std::thread::spawn(move || watch(&addr.to_string(), 0, |s| tx.send(s.clone()).is_ok()));
        let start = Instant::now();
        loop {
            let s = rx.recv_timeout(Duration::from_secs(10)).unwrap();
            let has_os = s
                .failures
                .iter()
                .any(|f| f.starts_with("Robot OS image version"));
            let has_fw = s
                .failures
                .iter()
                .any(|f| f.starts_with("Phoenix device firmware") && f.contains("TalonFX-54"));
            if has_os && has_fw {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(15), "{s:?}");
        }
        nt.set_online(false);
    }
}
