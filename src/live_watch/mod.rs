//! Read-only live checks driven directly by `rules.yaml` (with built-in default rules fallback).
//!
//! No dependency on Sync, the UI, or a Names File. Never polls Phoenix Diagnostics `:1250`
//! unless the caller explicitly passes a non-zero `diag_port` (opt-in only via
//! `settings.live_watch_diag`). Default live version & firmware checks rely strictly on safe
//! NT4 topics, robot console streams, and local deploy metadata (`pq-versions.json` /
//! `vendordeps/` / `build.gradle`).

mod sources;
pub use sources::{watch, watch_with_clear, watch_with_rules, ClearHandle};

use crate::{
    can_presence::{self, DeviceRef, Problem},
    phoenix::PhoenixDevice,
    report::{self, CheckKind, OnMissing, Op, Ruleset},
    versions::{
        self, ConsoleVersionAlert, DeviceFirmware, FirmwarePartsAccumulator, VersionExpect,
        VersionInventory, VersionVerdict,
    },
    wiring::DeviceType,
};
use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

/// One Live Watch check rule's live evaluation state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveCheck {
    pub rule_id: String,
    pub title: String,
    pub note: String,
    pub observed: bool,
    pub failures: Vec<String>,
}

/// One latched failure with its originating `rule_id` (so it can be inspected or silenced).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveFailure {
    pub rule_id: String,
    pub title: String,
    pub detail: String,
}

impl LiveFailure {
    pub fn display_line(&self) -> String {
        if self.detail.is_empty() {
            self.title.clone()
        } else {
            format!("{} — {}", self.title, self.detail)
        }
    }
}

#[derive(Clone, Default, Debug, PartialEq)]
pub struct Snapshot {
    pub connected: bool,
    pub fms: Option<bool>,
    /// Flat failure lines (`"<title>"` or `"<title> — <detail>"`).
    pub failures: Vec<String>,
    /// Structured failures carrying `rule_id` for silencing and inspection.
    pub failure_items: Vec<LiveFailure>,
    /// Titles of checks that have received data this run.
    pub observed: HashSet<String>,
    /// Every configured Live Watch rule from `rules.yaml`, in file order.
    pub checks: Vec<LiveCheck>,
    /// True when built-in default rules (or built-in live rule fallback) are active.
    pub using_builtin_rules: bool,
    pub utility_mode: Option<String>,
    pub utility_step: Option<String>,
    pub game_piece_prompt: Option<String>,
}

/// Comparison operator for custom numeric `when: live` rules in `rules.yaml`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveOp {
    Gte,
    Lte,
    Gt,
    Lt,
    Eq,
}

impl LiveOp {
    fn from_report(op: Op) -> Self {
        match op {
            Op::Gte => Self::Gte,
            Op::Lte => Self::Lte,
            Op::Gt => Self::Gt,
            Op::Lt => Self::Lt,
            Op::Eq => Self::Eq,
        }
    }

    fn compare(self, measured: f64, threshold: f64) -> bool {
        const EPS: f64 = 1e-9;
        match self {
            Self::Gte => measured + EPS >= threshold,
            Self::Lte => measured <= threshold + EPS,
            Self::Gt => measured > threshold,
            Self::Lt => measured < threshold,
            Self::Eq => (measured - threshold).abs() <= EPS,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Gte => ">=",
            Self::Lte => "<=",
            Self::Gt => ">",
            Self::Lt => "<",
            Self::Eq => "==",
        }
    }
}

/// What a Live Watch rule checks (compiled from `rules.yaml`).
#[derive(Clone, Debug, PartialEq)]
pub enum LiveRuleKind {
    NeverAnswered {
        timeout_s: f64,
    },
    DeviceDropout {
        timeout_s: f64,
        missing_scans: u8,
    },
    Brownout,
    CanBusOff,
    CommsDisable {
        grace_ms: u64,
    },
    CodeCrash,
    Reboot,
    Versions {
        components: Vec<String>,
        expect: VersionExpect,
        on_missing_fail: bool,
    },
    AlwaysTrue {
        fields: Vec<String>,
    },
    NeverTrue {
        fields: Vec<String>,
    },
    Numeric {
        fields: Vec<String>,
        op: LiveOp,
        value: f64,
    },
}

/// One Live Watch rule from `rules.yaml`.
#[derive(Clone, Debug, PartialEq)]
pub struct LiveRule {
    pub id: String,
    pub title: String,
    pub note: String,
    pub kind: LiveRuleKind,
    pub ignore_patterns: Vec<String>,
}

impl LiveRule {
    fn ignores(&self, subject: &str) -> bool {
        if self.ignore_patterns.is_empty() || subject.is_empty() {
            return false;
        }
        let lower = subject.to_ascii_lowercase();
        self.ignore_patterns
            .iter()
            .any(|p| !p.is_empty() && lower.contains(&p.to_ascii_lowercase()))
    }
}

/// Live Watch configuration compiled from a [`Ruleset`].
#[derive(Clone, Debug, PartialEq)]
pub struct LiveRulesConfig {
    pub rules: Vec<LiveRule>,
    pub using_builtin_rules: bool,
    pub deploy_versions: VersionInventory,
}

impl Default for LiveRulesConfig {
    fn default() -> Self {
        Self::builtin()
    }
}

impl LiveRulesConfig {
    /// Live Watch rules from the embedded built-in default ruleset.
    pub fn builtin() -> Self {
        let rs = report::builtin_ruleset();
        Self::from_ruleset(&rs)
    }

    /// Build Live Watch configuration from `ruleset`.
    ///
    /// If `ruleset` defines any rule whose `when:` includes `live`, strictly those live rules
    /// are used (no hidden rules). If an older `rules.yaml` defines no live rules and has not
    /// set `live_defaults: false`, built-in live rules are used as a fallback and
    /// `using_builtin_rules` is marked `true`.
    pub fn from_ruleset(ruleset: &Ruleset) -> Self {
        let deploy_versions = versions::collect_from_deploy(ruleset.dir(), None);
        if ruleset.uses_builtin_live_fallback() {
            let builtin = report::builtin_ruleset();
            return Self {
                rules: extract_live_rules(&builtin),
                using_builtin_rules: true,
                deploy_versions,
            };
        }
        Self {
            rules: extract_live_rules(ruleset),
            using_builtin_rules: ruleset.using_builtin,
            deploy_versions,
        }
    }

    /// Extra NT4 topic names requested by custom `when: live` telemetry rules in `rules.yaml`.
    pub fn extra_topics(&self) -> HashSet<String> {
        let mut out = HashSet::new();
        for rule in &self.rules {
            match &rule.kind {
                LiveRuleKind::AlwaysTrue { fields }
                | LiveRuleKind::NeverTrue { fields }
                | LiveRuleKind::Numeric { fields, .. } => {
                    for f in fields {
                        out.insert(f.clone());
                        if !f.starts_with("/AdvantageKit/") && f.starts_with('/') {
                            out.insert(format!("/AdvantageKit{f}"));
                        }
                    }
                }
                _ => {}
            }
        }
        out
    }

    /// True if any configured Live Watch rule evaluates versions or firmware.
    pub fn needs_versions(&self) -> bool {
        self.rules
            .iter()
            .any(|r| matches!(r.kind, LiveRuleKind::Versions { .. }))
    }
}

fn default_note(kind: &LiveRuleKind) -> &'static str {
    match kind {
        LiveRuleKind::NeverAnswered { .. } => "Devices the robot code addresses that never reply",
        LiveRuleKind::DeviceDropout { .. } => "Devices that were answering and stopped mid-run",
        LiveRuleKind::Brownout => "Controller voltage brownout or brownout fault count rose",
        LiveRuleKind::CanBusOff => "CAN bus went bus-off or fault count rose",
        LiveRuleKind::CommsDisable { .. } => "Driver Station comms lost while enabled",
        LiveRuleKind::CodeCrash => "Unhandled exception or robot program quit unexpectedly",
        LiveRuleKind::Reboot => "Robot program started again while connected",
        LiveRuleKind::Versions { components, .. } => {
            if components.iter().any(|c| c == "phoenix_firmware") {
                "Phoenix device firmware consistency and API compatibility"
            } else if components.iter().any(|c| c == "photonvision") {
                "Coprocessor PhotonVision version matches robot PhotonLib"
            } else if components.iter().any(|c| c == "os_image") {
                "SystemCore / roboRIO OS image matches WPILib season"
            } else if components.iter().any(|c| c == "java") {
                "Java runtime meets Gradle build target"
            } else {
                "Software and firmware version check"
            }
        }
        LiveRuleKind::AlwaysTrue { .. }
        | LiveRuleKind::NeverTrue { .. }
        | LiveRuleKind::Numeric { .. } => "Custom telemetry rule from rules.yaml",
    }
}

fn extract_live_rules(ruleset: &Ruleset) -> Vec<LiveRule> {
    let mut out = Vec::new();
    for rule in report::ruleset_rules(ruleset) {
        if !rule.applies.runs_live() {
            continue;
        }
        let kind = match rule.check {
            CheckKind::NeverAnswered => LiveRuleKind::NeverAnswered {
                timeout_s: rule.timeout_s.unwrap_or(5.0).max(0.1),
            },
            CheckKind::DeviceDropout => LiveRuleKind::DeviceDropout {
                timeout_s: rule.timeout_s.unwrap_or(1.0).max(0.1),
                missing_scans: rule.missing_scans.unwrap_or(2).max(1),
            },
            CheckKind::Brownout => LiveRuleKind::Brownout,
            CheckKind::CanBusOff => LiveRuleKind::CanBusOff,
            CheckKind::CommsDisable => LiveRuleKind::CommsDisable {
                grace_ms: rule.grace_ms.unwrap_or(500),
            },
            CheckKind::CodeCrash => LiveRuleKind::CodeCrash,
            CheckKind::Reboot => LiveRuleKind::Reboot,
            CheckKind::Versions => LiveRuleKind::Versions {
                components: rule.version_components(),
                expect: rule.expect.clone(),
                on_missing_fail: rule.on_missing == OnMissing::Fail,
            },
            CheckKind::PhotonVersion => LiveRuleKind::Versions {
                components: vec!["photonvision".into()],
                expect: VersionExpect {
                    match_component: Some("photonlib".into()),
                    same_across: true,
                    ..Default::default()
                },
                on_missing_fail: rule.on_missing == OnMissing::Fail,
            },
            CheckKind::AlwaysTrue => LiveRuleKind::AlwaysTrue {
                fields: rule.field_names().into_iter().map(str::to_string).collect(),
            },
            CheckKind::NeverTrue => LiveRuleKind::NeverTrue {
                fields: rule.field_names().into_iter().map(str::to_string).collect(),
            },
            CheckKind::Min | CheckKind::Max | CheckKind::Last => {
                let (Some(op), Some(value)) = (rule.op, rule.value) else {
                    continue;
                };
                LiveRuleKind::Numeric {
                    fields: rule.field_names().into_iter().map(str::to_string).collect(),
                    op: LiveOp::from_report(op),
                    value,
                }
            }
            _ => continue,
        };
        let note = rule
            .note
            .clone()
            .unwrap_or_else(|| default_note(&kind).to_string());
        out.push(LiveRule {
            id: rule.id.clone(),
            title: rule.title.clone(),
            note,
            kind,
            ignore_patterns: rule.ignore_patterns.clone(),
        });
    }
    out
}

struct Link {
    answered: bool,
    down: Option<Instant>,
}

struct Detector {
    config: LiveRulesConfig,
    state: Snapshot,
    last_fms: Option<bool>,
    enabled: bool,
    last_enabled_at: Option<Instant>,
    ds_attached: Option<bool>,
    reported: HashSet<(String, String)>,
    counters: HashMap<String, f64>,
    links: HashMap<String, Link>,
    last_time: Option<f64>,
    last_build: Option<String>,
    last_crash_at: Option<Instant>,
    started: [bool; 3],
    console_tail: [String; 3],
    devices: HashMap<DeviceRef, u8>,
    utility_modes: HashMap<String, Option<String>>,
    utility_steps: HashMap<String, Option<String>>,
    /// Live version & firmware facts gathered safely from NT4, console, deploy metadata, and
    /// opt-in `:1250` inventory (only when explicitly enabled).
    live_versions: VersionInventory,
    fw_parts: FirmwarePartsAccumulator,
}

impl Default for Detector {
    fn default() -> Self {
        Self::new(LiveRulesConfig::builtin())
    }
}

impl Detector {
    fn new(config: LiveRulesConfig) -> Self {
        let mut live_versions = VersionInventory::default();
        live_versions.merge_fallback(&config.deploy_versions);
        let checks = config
            .rules
            .iter()
            .map(|r| LiveCheck {
                rule_id: r.id.clone(),
                title: r.title.clone(),
                note: r.note.clone(),
                observed: false,
                failures: Vec::new(),
            })
            .collect();
        let state = Snapshot {
            using_builtin_rules: config.using_builtin_rules,
            checks,
            ..Default::default()
        };
        Self {
            config,
            state,
            last_fms: None,
            enabled: false,
            last_enabled_at: None,
            ds_attached: None,
            reported: HashSet::new(),
            counters: HashMap::new(),
            links: HashMap::new(),
            last_time: None,
            last_build: None,
            last_crash_at: None,
            started: [false; 3],
            console_tail: Default::default(),
            devices: HashMap::new(),
            utility_modes: HashMap::new(),
            utility_steps: HashMap::new(),
            live_versions,
            fw_parts: FirmwarePartsAccumulator::default(),
        }
    }

    fn mark_observed_idx(&mut self, idx: usize) {
        if let Some(check) = self.state.checks.get_mut(idx) {
            check.observed = true;
            self.state.observed.insert(check.title.clone());
        }
    }

    fn unmark_observed_idx(&mut self, idx: usize) {
        if let Some(check) = self.state.checks.get_mut(idx) {
            check.observed = false;
            self.state.observed.remove(&check.title);
        }
    }

    fn fail_rule_idx(&mut self, idx: usize, subject: &str) {
        let Some(rule) = self.config.rules.get(idx) else {
            return;
        };
        if rule.ignores(subject) {
            return;
        }
        let rule_id = rule.id.clone();
        let title = rule.title.clone();
        self.mark_observed_idx(idx);
        if self.reported.insert((rule_id.clone(), subject.to_owned())) {
            let item = LiveFailure {
                rule_id,
                title,
                detail: subject.to_owned(),
            };
            self.state.failures.push(item.display_line());
            self.state.failure_items.push(item);
            if let Some(check) = self.state.checks.get_mut(idx) {
                check.failures.push(subject.to_owned());
            }
        }
    }

    fn rule_indices(&self, pred: impl Fn(&LiveRuleKind) -> bool) -> Vec<usize> {
        self.config
            .rules
            .iter()
            .enumerate()
            .filter(|(_, r)| pred(&r.kind))
            .map(|(i, _)| i)
            .collect()
    }

    fn mark_observed_where(&mut self, pred: impl Fn(&LiveRuleKind) -> bool) {
        for idx in self.rule_indices(pred) {
            self.mark_observed_idx(idx);
        }
    }

    fn fail_where(&mut self, pred: impl Fn(&LiveRuleKind) -> bool, subject: &str) {
        for idx in self.rule_indices(pred) {
            self.fail_rule_idx(idx, subject);
        }
    }

    fn reset_live_versions(&mut self) {
        self.live_versions = VersionInventory::default();
        self.live_versions
            .merge_fallback(&self.config.deploy_versions);
        self.fw_parts = FirmwarePartsAccumulator::default();
    }

    fn disconnect(&mut self) {
        self.state.connected = false;
        self.state.fms = None;
        self.state.observed.clear();
        for c in &mut self.state.checks {
            c.observed = false;
        }
        self.state.utility_mode = None;
        self.state.utility_step = None;
        self.state.game_piece_prompt = None;
        self.last_enabled_at = None;
        self.ds_attached = None;
        self.links.clear();
        self.devices.clear();
        self.counters.clear();
        self.utility_modes.clear();
        self.utility_steps.clear();
        self.started = [false; 3];
        self.console_tail = Default::default();
        self.reset_live_versions();
    }

    fn set_utility_mode(&mut self, topic: &str, raw: &str) -> bool {
        let trimmed = raw.trim();
        let cleaned = if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("none")
            || trimmed.eq_ignore_ascii_case("false")
        {
            None
        } else {
            Some(trimmed.to_owned())
        };
        self.utility_modes.insert(topic.to_owned(), cleaned);
        self.recompute_utility_mode()
    }

    fn set_utility_step(&mut self, topic: &str, raw: &str) -> bool {
        let trimmed = raw.trim();
        let cleaned = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        self.utility_steps.insert(topic.to_owned(), cleaned);
        self.recompute_utility_step()
    }

    fn set_game_piece_prompt(&mut self, raw: &str) -> bool {
        let trimmed = raw.trim();
        let next = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        if self.state.game_piece_prompt != next {
            self.state.game_piece_prompt = next;
            true
        } else {
            false
        }
    }

    fn unannounce_utility_topic(&mut self, topic: &str) -> bool {
        let mut changed = false;
        if self.utility_modes.remove(topic).is_some() {
            changed |= self.recompute_utility_mode();
        }
        if self.utility_steps.remove(topic).is_some() {
            changed |= self.recompute_utility_step();
        }
        if topic == crate::nt::GAME_PIECE_PROMPT_FIELD && self.state.game_piece_prompt.is_some() {
            self.state.game_piece_prompt = None;
            changed = true;
        }
        changed
    }

    fn recompute_utility_mode(&mut self) -> bool {
        let next = self
            .utility_modes
            .get(crate::report::UTILITY_MODE_FIELD)
            .cloned()
            .unwrap_or_else(|| self.utility_modes.values().flatten().next().cloned());
        if self.state.utility_mode != next {
            self.state.utility_mode = next;
            true
        } else {
            false
        }
    }

    fn recompute_utility_step(&mut self) -> bool {
        let next = self
            .utility_steps
            .get("/PenguinQuality/Step")
            .cloned()
            .unwrap_or_else(|| self.utility_steps.values().flatten().next().cloned());
        if self.state.utility_step != next {
            self.state.utility_step = next;
            true
        } else {
            false
        }
    }

    fn clear_failures(&mut self) {
        self.reported.clear();
        self.state.failures.clear();
        self.state.failure_items.clear();
        for c in &mut self.state.checks {
            c.failures.clear();
        }
    }

    fn clear(&mut self, now: Instant) {
        self.clear_failures();
        self.last_time = None;
        self.last_enabled_at = None;
        self.counters.clear();
        self.devices.clear();
        self.last_crash_at = None;
        self.live_versions.phoenix_firmware.clear();
        self.live_versions.phoenix_firmware_alerts.clear();
        self.live_versions.photon_version_alerts.clear();
        self.fw_parts = FirmwarePartsAccumulator::default();
        self.clear_phoenix_firmware_observed();
        for link in self.links.values_mut() {
            if link.down.is_some() {
                link.down = Some(now);
            }
        }
        self.evaluate_version_rules();
    }

    fn clear_phoenix_firmware_observed(&mut self) {
        for idx in self.rule_indices(|k| {
            matches!(k, LiveRuleKind::Versions { components, .. } if components.iter().any(|c| c == "phoenix_firmware"))
        }) {
            self.unmark_observed_idx(idx);
        }
    }

    fn enabled(&mut self, enabled: bool, now: Instant) {
        if enabled || self.enabled {
            self.last_enabled_at = Some(now);
        }
        self.enabled = enabled;
    }

    fn ds_attached(&mut self, attached: bool, now: Instant) {
        self.mark_observed_where(|k| matches!(k, LiveRuleKind::CommsDisable { .. }));
        let was_attached = self.ds_attached.replace(attached);
        if was_attached == Some(true) && !attached {
            for idx in self.rule_indices(|k| matches!(k, LiveRuleKind::CommsDisable { .. })) {
                let grace_ms = match self.config.rules[idx].kind {
                    LiveRuleKind::CommsDisable { grace_ms } => grace_ms,
                    _ => 500,
                };
                let enabled_recently = self.enabled
                    || self
                        .last_enabled_at
                        .is_some_and(|t| now.duration_since(t) <= Duration::from_millis(grace_ms));
                if enabled_recently {
                    self.fail_rule_idx(idx, "");
                }
            }
        }
    }

    fn build_date(&mut self, build: &str, now: Instant) {
        if build.is_empty() {
            return;
        }
        let changed = self
            .last_build
            .replace(build.to_owned())
            .is_some_and(|old| old != build);
        if changed && self.last_fms == Some(false) {
            self.clear(now);
        }
    }

    fn handle_restart(&mut self, now: Instant) {
        let pit_disabled = self.last_fms == Some(false) && !self.enabled;
        let recent_crash = self
            .last_crash_at
            .is_some_and(|t| now.duration_since(t) < Duration::from_secs(5));
        if pit_disabled && !recent_crash {
            self.clear(now);
        } else {
            self.fail_where(|k| matches!(k, LiveRuleKind::Reboot), "");
            self.links.clear();
            self.counters.clear();
            self.devices.clear();
        }
    }

    fn fms(&mut self, attached: bool) {
        let previous = self.last_fms.replace(attached);
        if previous.is_some_and(|old| old != attached) || (previous.is_none() && attached) {
            self.clear_failures();
            self.devices.clear();
            self.last_crash_at = None;
            self.last_enabled_at = None;
            self.live_versions.phoenix_firmware.clear();
            self.live_versions.phoenix_firmware_alerts.clear();
            self.live_versions.photon_version_alerts.clear();
            self.fw_parts = FirmwarePartsAccumulator::default();
            self.clear_phoenix_firmware_observed();
            self.evaluate_version_rules();
        }
        self.state.fms = Some(attached);
    }

    fn field_matches(rule_fields: &[String], topic: &str) -> bool {
        let stripped = topic.strip_prefix("/AdvantageKit").unwrap_or(topic);
        rule_fields
            .iter()
            .any(|f| f == topic || f == stripped)
    }

    fn text(&mut self, name: &str, value: &str) {
        if versions::is_photonvision_version_topic(name) {
            self.live_versions
                .add_photonvision(name.to_string(), value.to_string());
            self.evaluate_version_rules();
            return;
        }
        if let Some(comp) = versions::parse_version_topic(name) {
            self.live_versions.set_component(comp, value.to_string());
            self.evaluate_version_rules();
            return;
        }
        if let Some((model, id, key)) = versions::parse_firmware_topic(name) {
            self.live_versions.add_device_firmware(DeviceFirmware {
                model,
                id,
                bus: None,
                key,
                version: value.trim().to_string(),
            });
            self.evaluate_version_rules();
        }
    }

    fn number(&mut self, name: &str, n: f64, now: Instant) {
        if name == "/AdvantageKit/Timestamp" {
            self.mark_observed_where(|k| matches!(k, LiveRuleKind::Reboot));
            if self.last_time.replace(n).is_some_and(|old| n < old) {
                self.handle_restart(now);
                self.last_time = Some(n);
            }
            return;
        }

        // Safe NT4 Phoenix firmware signals (`*/VersionMajor|Minor|Bugfix|Build`).
        if let Some((model, id, part)) = versions::parse_phoenix_version_signal(name) {
            let key = match id {
                Some(can) => format!("{model}-{can}"),
                None => model.clone(),
            };
            self.fw_parts.record(None, model, id, key, part, n);
            let complete = self.fw_parts.complete_devices();
            if !complete.is_empty() {
                for dev in complete {
                    self.live_versions.add_device_firmware(dev);
                }
                self.evaluate_version_rules();
            }
        }

        // Custom numeric rules from `rules.yaml` with `when: live`.
        for idx in self.rule_indices(|k| matches!(k, LiveRuleKind::Numeric { .. })) {
            let (matched, op, threshold) = match &self.config.rules[idx].kind {
                LiveRuleKind::Numeric { fields, op, value } => {
                    (Self::field_matches(fields, name), *op, *value)
                }
                _ => continue,
            };
            if matched {
                self.mark_observed_idx(idx);
                if !op.compare(n, threshold) {
                    let short = name.trim_start_matches("/AdvantageKit/");
                    self.fail_rule_idx(
                        idx,
                        &format!("{short}={n:.2} (need {} {threshold})", op.label()),
                    );
                }
            }
        }

        let Some((_, field)) = name.rsplit_once("/SystemStats/") else {
            return;
        };
        let kind_tag = match field {
            "FaultCounts/Brownout" => 0,
            "FaultCounts/CANBusDown" | "CANBus/OffCount" => 1,
            "CommsDisableCount" => 2,
            _ => return,
        };
        match kind_tag {
            0 => self.mark_observed_where(|k| matches!(k, LiveRuleKind::Brownout)),
            1 => self.mark_observed_where(|k| matches!(k, LiveRuleKind::CanBusOff)),
            2 => self.mark_observed_where(|k| matches!(k, LiveRuleKind::CommsDisable { .. })),
            _ => {}
        }
        if self
            .counters
            .insert(name.to_owned(), n)
            .is_some_and(|old| n > old)
        {
            match kind_tag {
                0 => {
                    self.last_crash_at = Some(now);
                    self.fail_where(|k| matches!(k, LiveRuleKind::Brownout), "");
                }
                1 => self.fail_where(|k| matches!(k, LiveRuleKind::CanBusOff), ""),
                2 => self.fail_where(|k| matches!(k, LiveRuleKind::CommsDisable { .. }), ""),
                _ => {}
            }
        }
    }

    fn boolean(&mut self, name: &str, value: bool, now: Instant) {
        // Custom boolean rules from `rules.yaml` with `when: live`.
        for idx in self.rule_indices(|k| {
            matches!(
                k,
                LiveRuleKind::AlwaysTrue { .. } | LiveRuleKind::NeverTrue { .. }
            )
        }) {
            let (matched, bad) = match &self.config.rules[idx].kind {
                LiveRuleKind::AlwaysTrue { fields } => (Self::field_matches(fields, name), !value),
                LiveRuleKind::NeverTrue { fields } => (Self::field_matches(fields, name), value),
                _ => continue,
            };
            if matched {
                self.mark_observed_idx(idx);
                if bad {
                    let short = name.trim_start_matches("/AdvantageKit/");
                    self.fail_rule_idx(idx, short);
                }
            }
        }

        if name.ends_with("/SystemStats/BrownedOut") {
            self.mark_observed_where(|k| matches!(k, LiveRuleKind::Brownout));
            if value {
                self.last_crash_at = Some(now);
                self.fail_where(|k| matches!(k, LiveRuleKind::Brownout), "");
            }
        } else if name.ends_with("Connected") {
            let link = self.links.entry(name.to_owned()).or_insert(Link {
                answered: false,
                down: None,
            });
            if value {
                link.answered = true;
                link.down = None;
                self.mark_observed_where(|k| {
                    matches!(
                        k,
                        LiveRuleKind::NeverAnswered { .. } | LiveRuleKind::DeviceDropout { .. }
                    )
                });
            } else {
                link.down.get_or_insert(now);
            }
        }
    }

    fn tick(&mut self, now: Instant) {
        let mut to_fail: Vec<(usize, String)> = Vec::new();
        for (name, link) in &self.links {
            let Some(since) = link.down else { continue };
            let elapsed = now.duration_since(since);
            let short = name.trim_start_matches("/AdvantageKit/");
            for (idx, rule) in self.config.rules.iter().enumerate() {
                match rule.kind {
                    LiveRuleKind::DeviceDropout { timeout_s, .. }
                        if link.answered && elapsed >= Duration::from_secs_f64(timeout_s) =>
                    {
                        to_fail.push((idx, short.to_string()));
                    }
                    LiveRuleKind::NeverAnswered { timeout_s }
                        if !link.answered && elapsed >= Duration::from_secs_f64(timeout_s) =>
                    {
                        to_fail.push((idx, short.to_string()));
                    }
                    _ => {}
                }
            }
        }
        for (idx, subject) in to_fail {
            self.fail_rule_idx(idx, &subject);
        }
    }

    fn console(&mut self, text: &str, source: usize, now: Instant) {
        self.mark_observed_where(|k| matches!(k, LiveRuleKind::CodeCrash));
        self.console_tail[source].push_str(text);
        // Console chunks can split one line over several NT updates or TCP
        // frames. Bound an unterminated line so broken output can't grow forever.
        let pending = std::mem::take(&mut self.console_tail[source]);
        let end = pending.rfind('\n').map_or(0, |i| i + 1);
        if pending.len() - end < 64 * 1024 {
            self.console_tail[source].push_str(&pending[end..]);
        }
        let mut version_alert_added = false;
        for line in pending[..end].lines() {
            let lower = line.to_ascii_lowercase();
            if lower.contains("robot program starting")
                && std::mem::replace(&mut self.started[source], true)
            {
                self.handle_restart(now);
            }
            if [
                "exception in thread ",
                "unhandled exception",
                "uncaught exception",
                "robot program quit unexpectedly",
                "robot program has quit unexpectedly",
                "terminate called after throwing",
                "traceback (most recent call last)",
            ]
            .iter()
            .any(|s| lower.contains(s))
            {
                self.last_crash_at = Some(now);
                self.fail_where(|k| matches!(k, LiveRuleKind::CodeCrash), "");
            }
            if let Some(bus) = can_presence::bus_disconnected(line) {
                self.fail_where(|k| matches!(k, LiveRuleKind::DeviceDropout { .. }), &bus);
            }
            if let Some(r) = can_presence::classify_console_line(line) {
                let subject = r.device.label();
                let answered = self.devices.contains_key(&r.device);
                // A stale signal at startup can belong to a device that never
                // answered. Require observed presence before calling it a dropout.
                if r.problem == Problem::Stale && !answered {
                    continue;
                }
                let never_ids =
                    self.rule_indices(|k| matches!(k, LiveRuleKind::NeverAnswered { .. }));
                let already_never = never_ids.iter().any(|&i| {
                    self.reported
                        .contains(&(self.config.rules[i].id.clone(), subject.clone()))
                });
                if !already_never {
                    if answered {
                        self.fail_where(
                            |k| matches!(k, LiveRuleKind::DeviceDropout { .. }),
                            &subject,
                        );
                    } else {
                        self.fail_where(
                            |k| matches!(k, LiveRuleKind::NeverAnswered { .. }),
                            &subject,
                        );
                    }
                }
            }
            // Safe console detection for Phoenix firmware-too-old / PhotonVision mismatch!
            if let Some(alert) = versions::classify_version_error_text("", line) {
                match alert {
                    ConsoleVersionAlert::PhoenixFirmware(msg) => {
                        self.live_versions.add_phoenix_alert(msg);
                        version_alert_added = true;
                    }
                    ConsoleVersionAlert::PhotonVision(msg) => {
                        self.live_versions.add_photon_alert(msg);
                        version_alert_added = true;
                    }
                }
            }
        }
        if version_alert_added {
            self.evaluate_version_rules();
        }
    }

    /// Handle opt-in Phoenix Diagnostic Server (`:1250`) inventory scan.
    /// Never called unless the user explicitly opted into `settings.live_watch_diag` (or sim).
    fn inventory(&mut self, devices: Vec<PhoenixDevice>) {
        let mut seen = HashSet::new();
        self.live_versions.phoenix_firmware.clear();
        self.clear_phoenix_firmware_observed();
        for d in &devices {
            if d.kind == DeviceType::Other {
                continue;
            }
            let key = DeviceRef {
                kind: d.kind,
                bus: d.bus.clone().unwrap_or_default(),
                id: d.id,
            };
            if !seen.insert(key.clone()) {
                continue;
            }
            self.devices.insert(key, 0);
        }
        self.live_versions.add_phoenix_devices(&devices);
        self.evaluate_version_rules();

        // An empty/failed scan isn't evidence that the entire bus disappeared.
        if seen.is_empty() {
            self.devices.clear();
            return;
        }
        self.mark_observed_where(|k| matches!(k, LiveRuleKind::DeviceDropout { .. }));
        let threshold = self
            .config
            .rules
            .iter()
            .find_map(|r| match r.kind {
                LiveRuleKind::DeviceDropout { missing_scans, .. } => Some(missing_scans),
                _ => None,
            })
            .unwrap_or(2);
        let mut missing = Vec::new();
        self.devices.retain(|key, misses| {
            if !seen.contains(key) {
                *misses += 1;
            }
            if *misses >= threshold {
                missing.push(key.label());
                false
            } else {
                true
            }
        });
        for label in missing {
            self.fail_where(|k| matches!(k, LiveRuleKind::DeviceDropout { .. }), &label);
        }
    }

    fn evaluate_version_rules(&mut self) {
        let indices = self.rule_indices(|k| matches!(k, LiveRuleKind::Versions { .. }));
        for idx in indices {
            let (components, expect, on_missing_fail) = match &self.config.rules[idx].kind {
                LiveRuleKind::Versions {
                    components,
                    expect,
                    on_missing_fail,
                } => (components.clone(), expect.clone(), *on_missing_fail),
                _ => continue,
            };
            let (verdict, detail) =
                versions::evaluate(&components, &expect, on_missing_fail, &self.live_versions);
            match verdict {
                VersionVerdict::Pass => self.mark_observed_idx(idx),
                VersionVerdict::Fail => self.fail_rule_idx(idx, &detail),
                VersionVerdict::Skip => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NEVER: &str = "Never answered";
    const DROP: &str = "Device dropout";
    const COMMS: &str = "Comms disable";
    const CRASH: &str = "Code crash";
    const REBOOT: &str = "Robot program restarted";
    const FW: &str = "Phoenix device firmware";
    const PV: &str = "PhotonVision version";
    const OS: &str = "Robot OS image version";

    #[test]
    fn console_chunks_and_startup_staleness_do_not_create_false_dropouts() {
        let mut d = Detector::default();
        let now = Instant::now();
        d.console(
            "Error at talon fx 55 (\"rio\"): CAN frame not received/too-stale.\n",
            0,
            now,
        );
        assert!(d.state.failures.is_empty());
        d.console(
            "Error at talon fx 55 (\"rio\"): Device firmware could ",
            0,
            now,
        );
        assert!(d.state.failures.is_empty());
        d.console("not be retrieved.\n", 0, now);
        assert!(d.state.failures[0].starts_with(NEVER));
        d.console("Robot program starting\n", 0, now);
        d.console("Robot program starting\n", 1, now);
        assert_eq!(d.state.failures.len(), 1);
        d.console("Robot program starting\n", 0, now);
        assert_eq!(d.state.failures.len(), 2);
        d.fms(true);
        d.disconnect();
        assert_eq!(d.state.fms, None);
        d.console("Robot program starting\n", 0, now);
        assert!(d.state.failures.is_empty());
    }

    #[test]
    fn inventory_requires_two_missing_scans_and_compares_patch_versions() {
        let baseline = crate::phoenix::parse_devices(include_str!(
            "../../tests/fixtures/phoenix_getdevices_sim.json"
        ))
        .unwrap();
        let mut d = Detector::default();
        d.inventory(baseline.clone());
        assert!(d.state.failures.is_empty(), "{:?}", d.state.failures);
        assert!(d.state.observed.contains(FW));
        let mut missing = baseline.clone();
        missing.remove(0);
        d.inventory(missing.clone());
        assert!(d.state.failures.is_empty());
        d.inventory(missing);
        assert!(d.state.failures[0].starts_with(DROP));
        let mut mixed = baseline;
        mixed[0].firmware = Some("26.70.0.1".into());
        d.inventory(mixed);
        assert!(
            d.state.failures.iter().any(|f| f.starts_with(FW)),
            "{:?}",
            d.state.failures
        );
    }

    #[test]
    fn safe_nt4_and_console_detect_firmware_and_version_mismatches_without_diag_1250() {
        let mut d = Detector::default();
        let now = Instant::now();
        // 1. OS image vs WPILib over safe NT4 topics.
        d.text("/PenguinQuality/Versions/wpilib", "2026.2.1");
        d.text("/AdvantageKit/SystemStats/OS/Version", "limelightosr-2027.0.0-beta15");
        assert!(
            d.state.failures.iter().any(|f| f.starts_with(OS)),
            "{:?}",
            d.state.failures
        );

        // 2. PhotonVision vs PhotonLib over safe NT4 topics.
        d.text("/PenguinQuality/Versions/photonlib", "v2027.0.0");
        d.text("/photonvision/version", "v2026.3.1");
        assert!(
            d.state.failures.iter().any(|f| f.starts_with(PV)),
            "{:?}",
            d.state.failures
        );

        // 3. Mixed Phoenix device firmware over safe NT4 topics (ZERO :1250 polling!).
        d.clear(now);
        d.text("/PenguinQuality/Firmware/TalonFX-1", "26.70.0.0");
        d.text("/PenguinQuality/Firmware/TalonFX-2", "26.70.0.0");
        d.text("/PenguinQuality/Firmware/TalonFX-54", "26.3.0.0");
        assert!(
            d.state
                .failures
                .iter()
                .any(|f| f.starts_with(FW) && f.contains("TalonFX-54 on 26.3.0.0")),
            "{:?}",
            d.state.failures
        );

        // 4. Console firmware-too-old alert without any NT4 firmware topics or :1250.
        d.clear(now);
        d.console(
            "Error at Talon FX 11 (\"can_s0\"): Device firmware is too old (25.1.0.0), please update firmware.\n",
            0,
            now,
        );
        assert!(
            d.state.failures.iter().any(|f| f.starts_with(FW)),
            "{:?}",
            d.state.failures
        );
    }

    #[test]
    fn custom_rules_yaml_controls_live_watch_checks_and_thresholds() {
        let yaml = r#"
name: Custom Live
rules:
  - id: custom_batt
    title: Live Battery
    field: /SystemStats/BatteryVoltage
    check: min
    op: gte
    value: 9.0
    when: live
  - id: live_never
    title: Custom Missing Device
    check: never_answered
    timeout_s: 2.0
    ignore_patterns: ["SpareMotor"]
    when: live
"#;
        let rs = report::parse_ruleset(yaml).unwrap();
        let cfg = LiveRulesConfig::from_ruleset(&rs);
        assert!(!cfg.using_builtin_rules);
        assert_eq!(cfg.rules.len(), 2);

        let mut d = Detector::new(cfg);
        let now = Instant::now();
        // Ignored pattern does not fail.
        d.boolean("/AdvantageKit/SpareMotorConnected", false, now);
        d.tick(now + Duration::from_secs(3));
        assert!(d.state.failures.is_empty());

        // Custom 2 s timeout triggers (instead of default 5 s).
        d.boolean("/AdvantageKit/ShooterConnected", false, now);
        d.tick(now + Duration::from_secs(2));
        assert_eq!(d.state.failure_items.len(), 1);
        assert_eq!(d.state.failure_items[0].rule_id, "live_never");

        // Custom numeric live rule triggers below 9.0 V.
        d.number("/AdvantageKit/SystemStats/BatteryVoltage", 11.5, now);
        assert!(d.state.observed.contains("Live Battery"));
        assert_eq!(d.state.failure_items.len(), 1);
        d.number("/AdvantageKit/SystemStats/BatteryVoltage", 8.2, now);
        assert_eq!(d.state.failure_items.len(), 2);
        assert_eq!(d.state.failure_items[1].rule_id, "custom_batt");
    }

    #[test]
    fn baselines_debounce_recovery_and_run_latches() {
        let mut d = Detector::default();
        let now = Instant::now();
        d.fms(false);
        for value in [7., 7., 0.] {
            d.number("/SystemStats/FaultCounts/CANBusDown", value, now);
        }
        d.boolean("/Drive/Connected", false, now);
        d.tick(now + Duration::from_secs(4));
        assert!(d.state.failures.is_empty());
        d.tick(now + Duration::from_secs(5));
        d.number("/SystemStats/FaultCounts/CANBusDown", 1., now);
        d.number("/SystemStats/FaultCounts/CANBusDown", 2., now);
        assert_eq!(d.state.failures.len(), 2);
        d.boolean("/Drive/Connected", true, now);
        d.fms(true);
        d.boolean("/Drive/Connected", false, now);
        d.boolean("/Drive/Connected", true, now + Duration::from_millis(300));
        d.tick(now + Duration::from_secs(2));
        assert!(d.state.failures.is_empty());
        d.number("/AdvantageKit/Timestamp", 100., now);
        d.disconnect();
        d.number("/AdvantageKit/Timestamp", 1., now);
        assert_eq!(d.state.failures, [REBOOT]);
    }

    #[test]
    fn pit_disabled_restart_and_deploy_auto_clear_while_enabled_and_match_flag_reboot() {
        let mut d = Detector::default();
        let now = Instant::now();
        d.fms(false);
        d.enabled(false, now);
        d.build_date("2026-12-24 15:00:00", now);
        d.number("/AdvantageKit/Timestamp", 50., now);
        d.boolean("/Drive/Connected", false, now);
        d.tick(now + Duration::from_secs(5));
        assert_eq!(d.state.failures.len(), 1);

        // Disabled restart in the pit starts a fresh session without flagging REBOOT.
        d.disconnect();
        d.number("/AdvantageKit/Timestamp", 1., now + Duration::from_secs(8));
        assert!(d.state.failures.is_empty());

        // Enabled restart in the pit still flags REBOOT.
        d.enabled(true, now + Duration::from_secs(12));
        d.number(
            "/AdvantageKit/Timestamp",
            20.,
            now + Duration::from_secs(12),
        );
        d.disconnect();
        d.number("/AdvantageKit/Timestamp", 1., now + Duration::from_secs(15));
        assert_eq!(d.state.failures, [REBOOT]);

        // Manual clear wipes failures and re-baselines timers.
        d.clear(now + Duration::from_secs(16));
        assert!(d.state.failures.is_empty());

        // Immediate boot-loop after a crash stays visible until a new build is deployed.
        d.enabled(false, now + Duration::from_secs(20));
        d.number(
            "/AdvantageKit/Timestamp",
            10.,
            now + Duration::from_secs(20),
        );
        d.console(
            "Exception in thread \"main\" java.lang.NullPointerException\n",
            0,
            now + Duration::from_secs(21),
        );
        d.disconnect();
        d.number("/AdvantageKit/Timestamp", 1., now + Duration::from_secs(23));
        assert!(d.state.failures.iter().any(|f| f == CRASH));
        d.build_date("2026-12-24 15:05:00", now + Duration::from_secs(23));
        assert!(d.state.failures.is_empty());
    }

    #[test]
    fn systemcore_ds_detach_flags_comms_disable_only_when_enabled() {
        let mut d = Detector::default();
        let t0 = Instant::now();
        d.fms(false);
        d.enabled(false, t0);
        d.ds_attached(true, t0);
        assert!(d.state.observed.contains(COMMS));

        // Unplugging DS while disabled in the pit is not a comms disable.
        d.ds_attached(false, t0 + Duration::from_secs(1));
        assert!(d.state.failures.is_empty());

        // Disabling cleanly and then closing DS 1 s later is not a comms disable.
        d.ds_attached(true, t0 + Duration::from_secs(2));
        d.enabled(true, t0 + Duration::from_secs(3));
        d.enabled(false, t0 + Duration::from_secs(4));
        d.ds_attached(false, t0 + Duration::from_secs(5));
        assert!(d.state.failures.is_empty());

        // Losing DS right as Enabled drops (same 20 ms tick / ControlWord flip) fails COMMS.
        d.ds_attached(true, t0 + Duration::from_secs(6));
        d.enabled(true, t0 + Duration::from_secs(7));
        d.enabled(false, t0 + Duration::from_secs(8));
        d.ds_attached(
            false,
            t0 + Duration::from_secs(8) + Duration::from_millis(20),
        );
        assert_eq!(d.state.failures, [COMMS]);

        // Losing DS while still reported Enabled also fails COMMS.
        d.clear(t0 + Duration::from_secs(9));
        d.ds_attached(true, t0 + Duration::from_secs(9));
        d.enabled(true, t0 + Duration::from_secs(10));
        d.ds_attached(false, t0 + Duration::from_secs(11));
        assert_eq!(d.state.failures, [COMMS]);
    }

    #[test]
    fn utility_mode_prefers_direct_nt_topic_and_clears_on_disconnect() {
        let mut d = Detector::default();
        assert!(d.set_utility_mode(
            "/AdvantageKit/RealOutputs/PenguinQuality/UtilityMode",
            "SelfTestFriction",
        ));
        assert_eq!(d.state.utility_mode.as_deref(), Some("SelfTestFriction"));
        assert!(!d.set_utility_mode("/PenguinQuality/UtilityMode", "SelfTestFriction"));
        assert!(d.set_utility_step("/PenguinQuality/Step", "Elevator"));
        assert_eq!(d.state.utility_step.as_deref(), Some("Elevator"));
        // Direct NT4 clearing to "" immediately wins over lagging AKit output.
        assert!(d.set_utility_mode("/PenguinQuality/UtilityMode", ""));
        assert_eq!(d.state.utility_mode, None);
        assert!(d.set_game_piece_prompt("Load a Coral"));
        assert_eq!(d.state.game_piece_prompt.as_deref(), Some("Load a Coral"));
        d.disconnect();
        assert_eq!(d.state.utility_mode, None);
        assert_eq!(d.state.utility_step, None);
        assert_eq!(d.state.game_piece_prompt, None);
    }

    #[test]
    fn older_rules_yaml_without_live_rules_falls_back_unless_live_defaults_false() {
        let legacy_yaml = r#"
name: Legacy
rules:
  - id: batt
    title: Battery
    field: /SystemStats/BatteryVoltage
    check: min
    op: gte
    value: 9.0
    when: postmatch
"#;
        let rs = report::parse_ruleset(legacy_yaml).unwrap();
        let cfg = LiveRulesConfig::from_ruleset(&rs);
        assert!(cfg.using_builtin_rules);
        assert!(!cfg.rules.is_empty());

        let disabled_yaml = format!("live_defaults: false\n{legacy_yaml}");
        let rs_off = report::parse_ruleset(&disabled_yaml).unwrap();
        let cfg_off = LiveRulesConfig::from_ruleset(&rs_off);
        assert!(!cfg_off.using_builtin_rules);
        assert!(cfg_off.rules.is_empty());
    }

    #[test]
    fn phoenix_nt4_version_part_signals_detect_mixed_firmware_without_diag_1250() {
        let mut d = Detector::default();
        let now = Instant::now();
        for (id, maj, min, bug, bld) in [(11, 26.0, 3.0, 0.0, 0.0), (12, 26.0, 3.0, 0.0, 0.0)] {
            d.number(&format!("/AdvantageKit/Phoenix6/TalonFX-{id}/VersionMajor"), maj, now);
            d.number(&format!("/AdvantageKit/Phoenix6/TalonFX-{id}/VersionMinor"), min, now);
            d.number(&format!("/AdvantageKit/Phoenix6/TalonFX-{id}/VersionBugfix"), bug, now);
            d.number(&format!("/AdvantageKit/Phoenix6/TalonFX-{id}/VersionBuild"), bld, now);
        }
        assert!(d.state.observed.contains(FW));
        assert!(d.state.failures.is_empty(), "{:?}", d.state.failures);

        // Spare motor swapped in on 26.1.1.1
        d.number("/AdvantageKit/Phoenix6/TalonFX-54/VersionMajor", 26.0, now);
        d.number("/AdvantageKit/Phoenix6/TalonFX-54/VersionMinor", 1.0, now);
        d.number("/AdvantageKit/Phoenix6/TalonFX-54/VersionBugfix", 1.0, now);
        d.number("/AdvantageKit/Phoenix6/TalonFX-54/VersionBuild", 1.0, now);
        assert!(
            d.state
                .failures
                .iter()
                .any(|f| f.starts_with(FW) && f.contains("TalonFX-54 on 26.1.1.1")),
            "{:?}",
            d.state.failures
        );
    }
}
