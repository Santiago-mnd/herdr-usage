pub mod schedule;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Limit {
    pub kind: String,
    pub percent_used: f64,
    pub resets_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeenSession {
    pub limits: Vec<Limit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_ms: Option<f64>,
    pub seen_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits_since: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Meter {
    pub limits: Vec<Limit>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sessions: BTreeMap<String, SeenSession>,
}

pub fn parse_meter_file(raw: &str) -> Result<Meter, serde_json::Error> {
    serde_json::from_str(raw)
}

pub fn parse_meter(raw: &str) -> Result<Vec<Limit>, serde_json::Error> {
    parse_meter_file(raw).map(|meter| meter.limits)
}

pub fn meter_file_json(meter: &Meter) -> String {
    serde_json::to_string_pretty(meter).unwrap_or_default()
}

pub fn meter_json(limits: &[Limit]) -> String {
    meter_file_json(&Meter {
        limits: limits.to_vec(),
        sessions: BTreeMap::new(),
    })
}

#[derive(Debug, Deserialize)]
struct StatusWindow {
    used_percentage: f64,
    resets_at: f64,
}

#[derive(Debug, Default, Deserialize)]
struct RateLimits {
    five_hour: Option<StatusWindow>,
    seven_day: Option<StatusWindow>,
}

#[derive(Debug, Deserialize)]
struct StatusInput {
    #[serde(default)]
    rate_limits: Option<RateLimits>,
}

pub fn limits_from_statusline(raw: &str) -> Result<Vec<Limit>, serde_json::Error> {
    let input: StatusInput = serde_json::from_str(raw)?;
    let rate_limits = input.rate_limits.unwrap_or_default();
    Ok([("five_hour", rate_limits.five_hour), ("seven_day", rate_limits.seven_day)]
        .into_iter()
        .filter_map(|(kind, window)| {
            let window = window?;
            Some(Limit {
                kind: kind.into(),
                percent_used: window.used_percentage,
                resets_at: DateTime::from_timestamp(window.resets_at as i64, 0)?,
                observed_at: None,
            })
        })
        .collect())
}

const MAX_SESSION_ID: usize = 128;

#[derive(Debug, Clone, PartialEq)]
pub struct Reading {
    pub session: Option<String>,
    pub api_ms: Option<f64>,
    pub limits: Vec<Limit>,
}

pub fn reading_from_statusline(raw: &str) -> Result<Reading, serde_json::Error> {
    let limits = limits_from_statusline(raw)?;
    let input: Value = serde_json::from_str(raw)?;
    let session = input["session_id"]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= MAX_SESSION_ID)
        .map(String::from);
    Ok(Reading {
        session,
        api_ms: input["cost"]["total_api_duration_ms"].as_f64(),
        limits,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Claude,
    Codex,
}

impl Provider {
    pub const ALL: [Provider; 2] = [Provider::Claude, Provider::Codex];

    pub fn id(self) -> &'static str {
        match self {
            Provider::Claude => "claude",
            Provider::Codex => "codex",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Provider::Claude => "Claude",
            Provider::Codex => "Codex",
        }
    }

    pub fn parse(raw: &str) -> Option<Provider> {
        Provider::ALL.into_iter().find(|provider| provider.id() == raw)
    }
}

#[derive(Debug, Deserialize)]
struct CodexWindow {
    used_percent: f64,
    window_minutes: Option<i64>,
    resets_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct CodexRateLimits {
    limit_id: Option<String>,
    primary: Option<CodexWindow>,
    secondary: Option<CodexWindow>,
}

#[derive(Debug, Deserialize)]
struct CodexPayload {
    #[serde(rename = "type")]
    kind: Option<String>,
    rate_limits: Option<CodexRateLimits>,
}

#[derive(Debug, Deserialize)]
struct CodexLine {
    #[serde(default)]
    timestamp: Option<DateTime<Utc>>,
    payload: CodexPayload,
}

pub fn window_kind(minutes: i64) -> String {
    match minutes {
        300 => "five_hour".into(),
        10080 => "seven_day".into(),
        minutes if minutes % 1440 == 0 => format!("{}_day", minutes / 1440),
        minutes => format!("{minutes}_minute"),
    }
}

pub fn limits_from_codex_rollout(text: &str) -> Option<Vec<Limit>> {
    let (observed_at, rate_limits) = text
        .lines()
        .rev()
        .filter(|line| line.contains("\"rate_limits\""))
        .filter_map(|line| serde_json::from_str::<CodexLine>(line).ok())
        .filter(|line| line.payload.kind.as_deref() == Some("token_count"))
        .filter_map(|line| Some((line.timestamp, line.payload.rate_limits?)))
        .find(|(_, limits)| limits.limit_id.as_deref().is_none_or(|id| id == "codex"))?;
    Some(
        [rate_limits.primary, rate_limits.secondary]
            .into_iter()
            .flatten()
            .filter_map(|window| {
                Some(Limit {
                    kind: window_kind(window.window_minutes?),
                    percent_used: window.used_percent,
                    resets_at: DateTime::from_timestamp(window.resets_at?, 0)?,
                    observed_at,
                })
            })
            .collect(),
    )
}

const SAME_WINDOW_SLACK_MINUTES: i64 = 5;

fn same_window(a: DateTime<Utc>, b: DateTime<Utc>) -> bool {
    (a - b).num_seconds().abs() < SAME_WINDOW_SLACK_MINUTES * 60
}

pub fn merge_limits(stored: &[Limit], fresh: &[Limit]) -> Vec<Limit> {
    let mut merged: Vec<Limit> = stored
        .iter()
        .filter(|old| !fresh.iter().any(|new| new.kind == old.kind))
        .cloned()
        .collect();
    for new in fresh {
        let kept = match stored.iter().find(|old| old.kind == new.kind) {
            Some(old) => merge_reading(old, new),
            None => new.clone(),
        };
        merged.push(kept);
    }
    merged.sort_by(|a, b| a.kind.cmp(&b.kind));
    merged
}

fn merge_reading(old: &Limit, new: &Limit) -> Limit {
    let same = same_window(old.resets_at, new.resets_at);
    match (old.observed_at, new.observed_at) {
        (Some(known), Some(seen)) if seen <= known => old.clone(),
        (_, Some(_)) if same => Limit {
            resets_at: old.resets_at.max(new.resets_at),
            ..new.clone()
        },
        (_, Some(_)) => new.clone(),
        (_, None) if same => Limit {
            kind: new.kind.clone(),
            percent_used: old.percent_used.max(new.percent_used),
            resets_at: old.resets_at.max(new.resets_at),
            observed_at: old.observed_at,
        },
        (_, None) if old.resets_at > new.resets_at => old.clone(),
        (_, None) => new.clone(),
    }
}

const SESSION_MEMORY_DAYS: i64 = 8;
const MAX_SESSIONS: usize = 64;

pub fn observe(meter: &Meter, reading: &Reading, now: DateTime<Utc>) -> Meter {
    if reading.limits.is_empty() {
        return meter.clone();
    }
    let seen: Vec<Limit> = reading
        .limits
        .iter()
        .map(|limit| Limit {
            observed_at: None,
            ..limit.clone()
        })
        .collect();
    let previous = reading.session.as_ref().and_then(|id| meter.sessions.get(id));
    let (changed, progressed, since) = match previous {
        None => (false, false, now),
        Some(before) => {
            let progressed = matches!((before.api_ms, reading.api_ms), (Some(was), Some(is)) if is > was);
            let changed = before.limits != seen;
            if !changed && !progressed && before.api_ms == reading.api_ms {
                return meter.clone();
            }
            let since = if changed { now } else { before.limits_since.unwrap_or(before.seen_at) };
            (changed, progressed, since)
        }
    };
    let stored: Vec<Limit> = meter
        .limits
        .iter()
        .map(|limit| Limit {
            observed_at: limit.observed_at.filter(|observed| *observed <= now),
            ..limit.clone()
        })
        .collect();
    let confirmed_later = |kind: &str| {
        stored
            .iter()
            .any(|limit| limit.kind == kind && limit.observed_at.is_some_and(|observed| observed > since))
    };
    let fresh: Vec<Limit> = seen
        .iter()
        .map(|limit| {
            let live = limit.resets_at > now && (changed || (progressed && !confirmed_later(&limit.kind)));
            Limit {
                observed_at: live.then_some(now),
                ..limit.clone()
            }
        })
        .collect();
    let mut sessions = meter.sessions.clone();
    if let Some(id) = &reading.session {
        sessions.insert(
            id.clone(),
            SeenSession {
                limits: seen,
                api_ms: reading.api_ms,
                seen_at: now,
                limits_since: Some(since),
            },
        );
    }
    let oldest_kept = now - Duration::days(SESSION_MEMORY_DAYS);
    sessions.retain(|_, session| session.seen_at > oldest_kept);
    while sessions.len() > MAX_SESSIONS {
        let oldest = sessions
            .iter()
            .min_by_key(|(_, session)| session.seen_at)
            .map(|(id, _)| id.clone());
        match oldest {
            Some(id) => sessions.remove(&id),
            None => break,
        };
    }
    Meter {
        limits: merge_limits(&stored, &fresh),
        sessions,
    }
}

fn short_label(kind: &str) -> &str {
    match kind {
        "five_hour" => "5 h",
        "seven_day" => "sem",
        other => other,
    }
}

fn remaining_text(left: Duration) -> String {
    let minutes = left.num_minutes().max(0);
    let (days, hours, mins) = (minutes / 1440, minutes % 1440 / 60, minutes % 60);
    match (days, hours) {
        (0, 0) => format!("{mins} min"),
        (0, _) => format!("{hours} h {mins} min"),
        _ => format!("{days} d {hours} h"),
    }
}

const DEFAULT_CELLS: usize = 8;
const MIN_CELLS: usize = 6;
const MAX_CELLS: usize = 30;
const RESERVED_COLUMNS: usize = 10;
const SEPARATOR: &str = "  ·  ";
const CLAUDE_ORANGE: &str = "\x1b[38;2;215;119;87m";
const AMBER: &str = "\x1b[38;2;255;193;7m";
const RED: &str = "\x1b[38;2;255;107;128m";
const GRAY: &str = "\x1b[38;2;102;102;102m";
const RESET: &str = "\x1b[0m";

struct MeterPart {
    label: String,
    percent: f64,
    remaining: String,
}

impl MeterPart {
    fn suffix(&self, long: bool) -> String {
        if long {
            format!("(reinicia en {})", self.remaining)
        } else {
            format!("({})", self.remaining)
        }
    }

    fn text_width(&self, long: bool) -> usize {
        let percent = format!("{:.0} %", self.percent);
        self.label.chars().count() + percent.chars().count() + self.suffix(long).chars().count() + 3
    }

    fn render(&self, cells: usize, long: bool) -> String {
        let filled = ((self.percent / 100.0) * cells as f64).round() as usize;
        let color = match self.percent {
            p if p >= 90.0 => RED,
            p if p >= 70.0 => AMBER,
            _ => CLAUDE_ORANGE,
        };
        format!(
            "{} {}{}{}{}{} {:.0} %{RESET} {}",
            self.label,
            color,
            "▰".repeat(filled),
            GRAY,
            "▱".repeat(cells - filled),
            color,
            self.percent,
            self.suffix(long)
        )
    }
}

fn layout(parts: &[MeterPart], columns: Option<usize>) -> (usize, bool) {
    let Some(columns) = columns else {
        return (DEFAULT_CELLS, true);
    };
    let available = columns.saturating_sub(RESERVED_COLUMNS);
    let separators = SEPARATOR.chars().count() * (parts.len() - 1);
    let cells_for = |long: bool| {
        let text: usize = parts.iter().map(|part| part.text_width(long)).sum();
        available.saturating_sub(text + separators) / parts.len()
    };
    let long_cells = cells_for(true);
    if long_cells >= MIN_CELLS {
        return (long_cells.min(MAX_CELLS), true);
    }
    (cells_for(false).clamp(MIN_CELLS, MAX_CELLS), false)
}

pub fn render_meter(limits: &[Limit], now: DateTime<Utc>, columns: Option<usize>) -> String {
    let parts: Vec<MeterPart> = limits
        .iter()
        .filter(|limit| limit.resets_at > now)
        .map(|limit| MeterPart {
            label: short_label(&limit.kind).to_string(),
            percent: limit.percent_used.clamp(0.0, 100.0),
            remaining: remaining_text(limit.resets_at - now),
        })
        .collect();
    if parts.is_empty() {
        return "uso del plan: sin datos todavía".into();
    }
    let (cells, long) = layout(&parts, columns);
    parts
        .iter()
        .map(|part| part.render(cells, long))
        .collect::<Vec<_>>()
        .join(SEPARATOR)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaneRef {
    pub pane_id: String,
    pub session: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Wrap {
    pub resume_at: DateTime<Utc>,
    pub kinds: Vec<String>,
    pub panes: Vec<PaneRef>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub attempts: u32,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct State {
    pub wrap: Option<Wrap>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timer_for: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Agent {
    pub pane_id: String,
    pub agent: String,
    pub status: String,
    pub session: Option<String>,
}

pub fn wrap_up_targets(agents: &[Agent], provider: Provider, event_pane: Option<&str>) -> Vec<PaneRef> {
    agents
        .iter()
        .filter(|agent| agent.agent == provider.id())
        .filter(|agent| {
            let just_finished = Some(agent.pane_id.as_str()) == event_pane
                && matches!(agent.status.as_str(), "idle" | "done");
            agent.status == "working" || just_finished
        })
        .map(|agent| PaneRef {
            pane_id: agent.pane_id.clone(),
            session: agent.session.clone(),
        })
        .collect()
}

pub fn catch_up_targets(agents: &[Agent], provider: Provider, event_pane: Option<&str>, wrap: &Wrap) -> Vec<PaneRef> {
    wrap_up_targets(agents, provider, event_pane)
        .into_iter()
        .filter(|pane| wrap.panes.iter().all(|asked| asked.pane_id != pane.pane_id))
        .collect()
}

pub fn cancel_targets(agents: &[Agent], wrap: &Wrap) -> Vec<PaneRef> {
    wrap.panes
        .iter()
        .filter(|pane| {
            agents
                .iter()
                .any(|agent| agent.pane_id == pane.pane_id && agent.session == pane.session)
        })
        .cloned()
        .collect()
}

pub fn wrap_still_hot(limits: &[Limit], wrap: &Wrap, now: DateTime<Utc>, threshold: f64) -> bool {
    hot_limits(limits, now, threshold).any(|limit| wrap.kinds.contains(&limit.kind))
}

pub fn in_wrap_window(state: &State, now: DateTime<Utc>) -> bool {
    state
        .wrap
        .as_ref()
        .is_some_and(|wrap| wrap.attempts == 0 && now < wrap.resume_at)
}

#[derive(Debug, Clone, PartialEq)]
pub enum Readiness {
    Ready,
    Skip,
    Unknown,
}

pub fn readiness(pane: &PaneRef, session: Option<&str>, status: &str) -> Readiness {
    if pane.session.as_deref() != session {
        Readiness::Skip
    } else if matches!(status, "idle" | "done") {
        Readiness::Ready
    } else {
        Readiness::Skip
    }
}

pub const RESUME_RETRY_MINUTES: i64 = 5;
pub const RESUME_ATTEMPTS: u32 = 3;

pub fn retry_resume(wrap: &Wrap, failed: Vec<PaneRef>, now: DateTime<Utc>) -> Option<Wrap> {
    let attempts = wrap.attempts + 1;
    (!failed.is_empty() && attempts < RESUME_ATTEMPTS).then(|| Wrap {
        resume_at: now + Duration::minutes(RESUME_RETRY_MINUTES),
        kinds: wrap.kinds.clone(),
        panes: failed,
        attempts,
    })
}

pub fn timer_needed(state: &State) -> Option<DateTime<Utc>> {
    let resume_at = state.wrap.as_ref()?.resume_at;
    (state.timer_for != Some(resume_at)).then_some(resume_at)
}

fn valid_session_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

pub fn session_from_socket(socket: Option<&str>) -> String {
    socket
        .and_then(|path| path.strip_suffix("/herdr.sock"))
        .and_then(|dir| dir.rsplit_once('/'))
        .filter(|(parent, _)| parent.ends_with("/sessions"))
        .map(|(_, name)| name)
        .filter(|name| valid_session_name(name))
        .unwrap_or("default")
        .to_string()
}

#[derive(Debug, Clone, PartialEq)]
pub enum LinkState<'a> {
    Missing,
    Symlink(&'a Path),
    OtherFile,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LinkAction {
    Keep,
    Create,
    Replace,
    Blocked,
}

pub fn stable_link_action(current: LinkState, exe: &Path) -> LinkAction {
    match current {
        LinkState::Missing => LinkAction::Create,
        LinkState::Symlink(target) if target == exe => LinkAction::Keep,
        LinkState::Symlink(_) => LinkAction::Replace,
        LinkState::OtherFile => LinkAction::Blocked,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Nothing,
    WrapUp {
        resume_at: DateTime<Utc>,
        kinds: Vec<String>,
    },
    Extend {
        resume_at: DateTime<Utc>,
        kinds: Vec<String>,
    },
    Resume,
    Cancel,
}

fn hot_limits<'a>(
    limits: &'a [Limit],
    now: DateTime<Utc>,
    threshold: f64,
) -> impl Iterator<Item = &'a Limit> {
    limits
        .iter()
        .filter(move |limit| limit.resets_at > now && limit.percent_used >= threshold)
}

pub const CANCEL_HYSTERESIS: f64 = 5.0;

fn held_limits<'a>(limits: &'a [Limit], wrap: &Wrap, now: DateTime<Utc>, threshold: f64) -> Vec<&'a Limit> {
    limits
        .iter()
        .filter(|limit| limit.resets_at > now)
        .filter(|limit| {
            limit.percent_used >= threshold
                || (wrap.kinds.contains(&limit.kind) && limit.percent_used > threshold - CANCEL_HYSTERESIS)
        })
        .collect()
}

pub fn evaluate(
    limits: &[Limit],
    state: &State,
    now: DateTime<Utc>,
    threshold: f64,
    margin: Duration,
) -> Action {
    let hot: Vec<&Limit> = hot_limits(limits, now, threshold).collect();
    let latest_reset = hot.iter().map(|limit| limit.resets_at + margin).max();
    let kinds = |held: &[&Limit]| held.iter().map(|limit| limit.kind.clone()).collect::<Vec<_>>();

    let read = |kind: &String| limits.iter().any(|limit| &limit.kind == kind && limit.resets_at > now);
    let before_reset = |wrap: &Wrap| {
        wrap.attempts == 0 && !wrap.kinds.is_empty() && now + margin < wrap.resume_at && wrap.kinds.iter().all(read)
    };

    match (&state.wrap, latest_reset) {
        (Some(wrap), Some(resume_at)) if resume_at > wrap.resume_at => Action::Extend {
            resume_at,
            kinds: kinds(&hot),
        },
        (Some(wrap), _) if now >= wrap.resume_at => Action::Resume,
        (Some(wrap), _) if before_reset(wrap) => {
            let held = held_limits(limits, wrap, now, threshold);
            match held.iter().map(|limit| limit.resets_at + margin).max() {
                None => Action::Cancel,
                Some(resume_at) if wrap.resume_at - resume_at > Duration::minutes(SAME_WINDOW_SLACK_MINUTES) => {
                    Action::Extend {
                        resume_at,
                        kinds: kinds(&held),
                    }
                }
                Some(_) => Action::Nothing,
            }
        }
        (Some(_), _) => Action::Nothing,
        (None, Some(resume_at)) => Action::WrapUp {
            resume_at,
            kinds: kinds(&hot),
        },
        (None, None) => Action::Nothing,
    }
}

pub fn kind_label(kind: &str) -> String {
    match kind {
        "five_hour" => "de 5 h".into(),
        "seven_day" => "semanal".into(),
        other => match other.split_once('_') {
            Some(("1", "day")) => "de 1 día".into(),
            Some((count, "day")) => format!("de {count} días"),
            Some((count, "minute")) => format!("de {count} min"),
            _ => other.into(),
        },
    }
}

fn usage_detail(limits: &[Limit], kinds: &[String]) -> String {
    kinds
        .iter()
        .filter_map(|kind| limits.iter().find(|limit| &limit.kind == kind))
        .map(|limit| format!("{} al {:.0} %", kind_label(&limit.kind), limit.percent_used))
        .collect::<Vec<_>>()
        .join(" y ")
}

pub fn wrap_up_prompt(limits: &[Limit], kinds: &[String]) -> String {
    let detail = usage_detail(limits, kinds);
    format!(
        "[herdr-usage] El uso del plan va {detail}. Antes del corte, cierra lo que llevas: haz commit y push de tu rama y deja una nota breve de dónde te quedaste y qué sigue. No empieces nada nuevo; cuando se reinicie el uso te aviso para que retomes."
    )
}

pub fn checkpoint_prompt(limits: &[Limit], kinds: &[String]) -> String {
    let detail = usage_detail(limits, kinds);
    format!(
        "[herdr-usage] El uso del plan va {detail}. Guarda tu avance sin detenerte: haz commit y push de tu rama y deja una nota breve de dónde vas y qué sigue. Luego continúa con lo que estabas haciendo; si ya habías terminado, no empieces nada nuevo. Si el uso se acaba antes de que termines, te aviso cuando se reinicie para que retomes."
    )
}

pub const CANCEL_PROMPT: &str = "[herdr-usage] El aviso anterior quedó cancelado: el uso del plan está por debajo del límite. Puedes seguir trabajando.";

pub const RESUME_PROMPT: &str = "[herdr-usage] Ya se reinició el uso del plan. Retoma donde te quedaste, según la nota que dejaste antes del corte.";

pub const CHECKPOINT_RESUME_PROMPT: &str = "[herdr-usage] Ya se reinició el uso del plan. Si el límite te cortó a media tarea, retoma donde te quedaste según tu nota; si ya habías terminado, no hace falta hacer nada.";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OnThreshold {
    #[default]
    Checkpoint,
    Stop,
    Notify,
}

impl OnThreshold {
    pub fn parse(raw: &str) -> Option<OnThreshold> {
        match raw.trim() {
            "checkpoint" => Some(OnThreshold::Checkpoint),
            "stop" => Some(OnThreshold::Stop),
            "notify" => Some(OnThreshold::Notify),
            _ => None,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            OnThreshold::Checkpoint => "checkpoint",
            OnThreshold::Stop => "stop",
            OnThreshold::Notify => "notify",
        }
    }

    pub fn describe(self) -> &'static str {
        match self {
            OnThreshold::Checkpoint => "los panes guardan su avance y siguen trabajando",
            OnThreshold::Stop => "los panes cierran lo que llevan y esperan el reinicio",
            OnThreshold::Notify => "solo se muestra un aviso; no se les escribe a los panes",
        }
    }

    pub fn threshold_prompt(self, limits: &[Limit], kinds: &[String]) -> Option<String> {
        match self {
            OnThreshold::Checkpoint => Some(checkpoint_prompt(limits, kinds)),
            OnThreshold::Stop => Some(wrap_up_prompt(limits, kinds)),
            OnThreshold::Notify => None,
        }
    }

    pub fn resume_prompt(self) -> Option<&'static str> {
        match self {
            OnThreshold::Checkpoint => Some(CHECKPOINT_RESUME_PROMPT),
            OnThreshold::Stop => Some(RESUME_PROMPT),
            OnThreshold::Notify => None,
        }
    }

    pub fn cancel_prompt(self) -> Option<&'static str> {
        match self {
            OnThreshold::Stop => Some(CANCEL_PROMPT),
            OnThreshold::Checkpoint | OnThreshold::Notify => None,
        }
    }

    pub fn asked(self) -> &'static str {
        match self {
            OnThreshold::Checkpoint => "un guardado sin parar",
            OnThreshold::Stop => "cierre ordenado",
            OnThreshold::Notify => "nada",
        }
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct FileConfig {
    pub on_threshold: Option<OnThreshold>,
    pub threshold: Option<f64>,
}

pub fn parse_config(text: &str) -> Result<FileConfig, String> {
    let mut config = FileConfig::default();
    for (index, raw) in text.lines().enumerate() {
        let number = index + 1;
        let line = raw.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .ok_or(format!("línea {number}: falta «=»"))?;
        let value = value.trim().trim_matches('"');
        match key.trim() {
            "on_threshold" => {
                config.on_threshold = Some(
                    OnThreshold::parse(value)
                        .ok_or(format!("línea {number}: on_threshold acepta checkpoint, stop o notify"))?,
                )
            }
            "threshold" => {
                let threshold: f64 = value
                    .parse()
                    .map_err(|_| format!("línea {number}: threshold espera un número"))?;
                if !(threshold > 0.0 && threshold <= 100.0) {
                    return Err(format!("línea {number}: threshold va de 1 a 100"));
                }
                config.threshold = Some(threshold);
            }
            other => return Err(format!("línea {number}: clave desconocida: {other}")),
        }
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 8, hour, 0, 0).unwrap()
    }

    fn limit(kind: &str, percent: f64, reset_hour: u32) -> Limit {
        Limit {
            kind: kind.into(),
            percent_used: percent,
            resets_at: at(reset_hour),
            observed_at: None,
        }
    }

    const MARGIN: i64 = 2;

    fn run(limits: &[Limit], state: &State, now_hour: u32) -> Action {
        evaluate(limits, state, at(now_hour), 90.0, Duration::minutes(MARGIN))
    }

    #[test]
    fn parses_meter_file() {
        let raw = r#"{"limits":[{"kind":"five_hour","percentUsed":4,"resetsAt":"2026-11-08T10:10:00.000Z"}]}"#;
        let limits = parse_meter(raw).unwrap();
        assert_eq!(limits[0].kind, "five_hour");
        assert_eq!(limits[0].percent_used, 4.0);
    }

    #[test]
    fn below_threshold_does_nothing() {
        let limits = [limit("five_hour", 50.0, 10)];
        assert_eq!(run(&limits, &State::default(), 8), Action::Nothing);
    }

    #[test]
    fn crossing_threshold_wraps_up_once() {
        let limits = [limit("five_hour", 91.0, 10)];
        let action = run(&limits, &State::default(), 8);
        let resume_at = at(10) + Duration::minutes(MARGIN);
        assert_eq!(
            action,
            Action::WrapUp {
                resume_at,
                kinds: vec!["five_hour".into()]
            }
        );
        let state = State {
            wrap: Some(Wrap {
                resume_at,
                kinds: vec!["five_hour".into()],
                panes: vec![],
                attempts: 0,
            }),
            timer_for: None,
        };
        assert_eq!(run(&limits, &state, 9), Action::Nothing);
    }

    #[test]
    fn stale_reading_after_reset_is_ignored() {
        let limits = [limit("five_hour", 99.0, 10)];
        assert_eq!(run(&limits, &State::default(), 11), Action::Nothing);
    }

    #[test]
    fn resumes_after_reset() {
        let limits = [limit("five_hour", 99.0, 10)];
        let state = State {
            wrap: Some(Wrap {
                resume_at: at(10),
                kinds: vec!["five_hour".into()],
                panes: vec![PaneRef {
                    pane_id: "w1:p1".into(),
                    session: None,
                }],
                attempts: 0,
            }),
            timer_for: None,
        };
        assert_eq!(run(&limits, &state, 11), Action::Resume);
    }

    #[test]
    fn weekly_limit_extends_resume_time() {
        let limits = [limit("five_hour", 95.0, 10), limit("seven_day", 92.0, 20)];
        let state = State {
            wrap: Some(Wrap {
                resume_at: at(10),
                kinds: vec!["five_hour".into()],
                panes: vec![],
                attempts: 0,
            }),
            timer_for: None,
        };
        assert_eq!(
            run(&limits, &state, 9),
            Action::Extend {
                resume_at: at(20) + Duration::minutes(MARGIN),
                kinds: vec!["five_hour".into(), "seven_day".into()]
            }
        );
    }

    fn agent(pane: &str, kind: &str, status: &str) -> Agent {
        Agent {
            pane_id: pane.into(),
            agent: kind.into(),
            status: status.into(),
            session: Some(format!("s-{pane}")),
        }
    }

    #[test]
    fn targets_working_claude_and_the_pane_that_just_finished() {
        let agents = [
            agent("w1:p1", "claude", "working"),
            agent("w1:p2", "claude", "idle"),
            agent("w1:p3", "claude", "idle"),
            agent("w1:p4", "codex", "working"),
            agent("w1:p5", "claude", "blocked"),
        ];
        let targets: Vec<String> = wrap_up_targets(&agents, Provider::Claude, Some("w1:p2"))
            .into_iter()
            .map(|pane| pane.pane_id)
            .collect();
        assert_eq!(targets, ["w1:p1", "w1:p2"]);
    }

    #[test]
    fn codex_limits_only_reach_codex_panes() {
        let agents = [
            agent("w1:p1", "claude", "working"),
            agent("w1:p2", "codex", "working"),
            agent("w1:p3", "codex", "idle"),
            agent("w1:p4", "codex", "done"),
        ];
        let targets: Vec<String> = wrap_up_targets(&agents, Provider::Codex, Some("w1:p4"))
            .into_iter()
            .map(|pane| pane.pane_id)
            .collect();
        assert_eq!(targets, ["w1:p2", "w1:p4"]);
    }

    #[test]
    fn providers_parse_from_their_ids() {
        assert_eq!(Provider::parse("claude"), Some(Provider::Claude));
        assert_eq!(Provider::parse("codex"), Some(Provider::Codex));
        assert_eq!(Provider::parse("gemini"), None);
    }

    fn token_count(rate_limits: &str) -> String {
        format!(
            r#"{{"timestamp":"2026-11-18T16:16:08.624Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"total_tokens":10}}}},"rate_limits":{rate_limits}}}}}"#
        )
    }

    #[test]
    fn reads_the_last_codex_reading_of_a_rollout() {
        let older = token_count(
            r#"{"limit_id":"codex","primary":{"used_percent":0.0,"window_minutes":300,"resets_at":1789208389},"secondary":{"used_percent":25.0,"window_minutes":10080,"resets_at":1789541542},"plan_type":"plus"}"#,
        );
        let newer = token_count(
            r#"{"limit_id":"codex","primary":{"used_percent":7.0,"window_minutes":10080,"resets_at":1795402180},"secondary":null,"plan_type":"plus"}"#,
        );
        let message = r#"{"type":"response_item","payload":{"type":"message","content":[{"text":"el campo \"rate_limits\" trae el uso"}]}}"#;
        let rollout = format!("tos\":1}}\n{older}\n{newer}\n{message}\n");
        let limits = limits_from_codex_rollout(&rollout).unwrap();
        assert_eq!(limits.len(), 1);
        assert_eq!(limits[0].kind, "seven_day");
        assert_eq!(limits[0].percent_used, 7.0);
        assert_eq!(limits[0].resets_at.timestamp(), 1795402180);

        let both = limits_from_codex_rollout(&older).unwrap();
        let kinds: Vec<&str> = both.iter().map(|limit| limit.kind.as_str()).collect();
        assert_eq!(kinds, ["five_hour", "seven_day"]);
    }

    #[test]
    fn codex_rollout_without_readings_gives_nothing() {
        assert_eq!(limits_from_codex_rollout(""), None);
        assert_eq!(limits_from_codex_rollout(&token_count("null")), None);
        let other_limit = token_count(
            r#"{"limit_id":"other","primary":{"used_percent":99.0,"window_minutes":300,"resets_at":1789208389}}"#,
        );
        assert_eq!(limits_from_codex_rollout(&other_limit), None);
    }

    #[test]
    fn codex_windows_are_named_by_their_length() {
        assert_eq!(window_kind(300), "five_hour");
        assert_eq!(window_kind(10080), "seven_day");
        assert_eq!(window_kind(43200), "30_day");
        assert_eq!(window_kind(90), "90_minute");
        assert_eq!(kind_label("30_day"), "de 30 días");
        assert_eq!(kind_label("1_day"), "de 1 día");
        assert_eq!(kind_label("90_minute"), "de 90 min");
        assert_eq!(kind_label("seven_day"), "semanal");
    }

    #[test]
    fn reset_times_a_few_seconds_apart_are_the_same_window() {
        let stored = Limit {
            kind: "seven_day".into(),
            percent_used: 40.0,
            resets_at: at(10) + Duration::seconds(2),
            observed_at: None,
        };
        let fresh = Limit {
            kind: "seven_day".into(),
            percent_used: 55.0,
            resets_at: at(10),
            observed_at: None,
        };
        let merged = merge_limits(&[stored.clone()], &[fresh]);
        assert_eq!(merged[0].percent_used, 55.0);
        assert_eq!(merged[0].resets_at, stored.resets_at);
    }

    #[test]
    fn timer_is_armed_once_per_resume_time() {
        let wrap = Wrap {
            resume_at: at(10),
            kinds: vec!["five_hour".into()],
            panes: vec![],
            attempts: 0,
        };
        let mut state = State {
            wrap: Some(wrap),
            timer_for: None,
        };
        assert_eq!(timer_needed(&state), Some(at(10)));
        state.timer_for = Some(at(10));
        assert_eq!(timer_needed(&state), None);
        state.wrap.as_mut().unwrap().resume_at = at(20);
        assert_eq!(timer_needed(&state), Some(at(20)));
        assert_eq!(timer_needed(&State::default()), None);
    }

    #[test]
    fn session_name_comes_from_the_socket_path() {
        assert_eq!(session_from_socket(Some("/root/.config/herdr/herdr.sock")), "default");
        assert_eq!(
            session_from_socket(Some("/root/.config/herdr/sessions/blog/herdr.sock")),
            "blog"
        );
        assert_eq!(
            session_from_socket(Some("/root/.config/herdr/sessions/herdr/herdr.sock")),
            "herdr"
        );
        assert_eq!(session_from_socket(Some("/x/sessions/a b/herdr.sock")), "default");
        assert_eq!(session_from_socket(None), "default");
    }

    #[test]
    fn reads_rate_limits_from_statusline_input() {
        let raw = r#"{"model":{"id":"x"},"rate_limits":{"five_hour":{"used_percentage":46.2,"resets_at":1794258000},"seven_day":{"used_percentage":3,"resets_at":1794823200}}}"#;
        let limits = limits_from_statusline(raw).unwrap();
        assert_eq!(limits.len(), 2);
        assert_eq!(limits[0].kind, "five_hour");
        assert_eq!(limits[0].percent_used, 46.2);
        assert_eq!(limits[0].resets_at.timestamp(), 1794258000);
        assert!(limits_from_statusline(r#"{"model":{}}"#).unwrap().is_empty());
        assert!(limits_from_statusline(r#"{"rate_limits":null}"#).unwrap().is_empty());
    }

    #[test]
    fn merge_ignores_stale_sessions_and_keeps_missing_windows() {
        let stored = [limit("five_hour", 60.0, 10), limit("seven_day", 20.0, 20)];
        let older_window = [limit("five_hour", 99.0, 5)];
        assert_eq!(merge_limits(&stored, &older_window), stored);
        let same_window_lower = [limit("five_hour", 40.0, 10)];
        assert_eq!(merge_limits(&stored, &same_window_lower)[0].percent_used, 60.0);
        let new_window = [limit("five_hour", 2.0, 15)];
        let merged = merge_limits(&stored, &new_window);
        assert_eq!(merged[0], limit("five_hour", 2.0, 15));
        assert_eq!(merged[1], limit("seven_day", 20.0, 20));
    }

    #[test]
    fn meter_round_trips_through_the_file_format() {
        let limits = vec![limit("five_hour", 46.0, 10)];
        assert_eq!(parse_meter(&meter_json(&limits)).unwrap(), limits);
    }

    #[test]
    fn renders_live_windows_only() {
        let limits = [limit("five_hour", 50.0, 10), limit("seven_day", 95.0, 7)];
        let line = render_meter(&limits, at(8), None);
        assert!(line.starts_with("5 h "));
        assert!(line.contains("▰▰▰▰\x1b[38;2;102;102;102m▱▱▱▱"));
        assert!(line.contains("50 %"));
        assert!(line.contains("(reinicia en 2 h 0 min)"));
        assert!(!line.contains("sem"));
        assert_eq!(render_meter(&[], at(8), None), "uso del plan: sin datos todavía");
    }

    fn visible_width(line: &str) -> usize {
        let mut width = 0;
        let mut in_escape = false;
        for c in line.chars() {
            match (in_escape, c) {
                (false, '\x1b') => in_escape = true,
                (true, 'm') => in_escape = false,
                (true, _) => {}
                (false, _) => width += 1,
            }
        }
        width
    }

    fn cells(line: &str) -> usize {
        line.chars().filter(|c| *c == '▰' || *c == '▱').count()
    }

    #[test]
    fn meter_fits_the_terminal_width() {
        let limits = [limit("five_hour", 50.0, 10), limit("seven_day", 20.0, 20)];
        for columns in [70, 80, 100, 120, 160] {
            let line = render_meter(&limits, at(8), Some(columns));
            assert!(visible_width(&line) <= columns - 10, "{columns}: {line}");
        }
        let wide = render_meter(&limits, at(8), Some(400));
        assert_eq!(cells(&wide), 60);
        assert!(wide.contains("reinicia en"));
        let medium = render_meter(&limits, at(8), Some(120));
        assert!(cells(&medium) > 16);
        assert!(medium.contains("reinicia en"));
        let narrow = render_meter(&limits, at(8), Some(70));
        assert!(!narrow.contains("reinicia en"));
        assert!(narrow.contains("(2 h 0 min)"));
        assert!(cells(&narrow) >= 12);
    }

    #[test]
    fn stable_link_follows_the_current_install() {
        let exe = Path::new("/plugins/herdr-usage/b/target/release/herdr-usage");
        let old = Path::new("/plugins/herdr-usage/a/target/release/herdr-usage");
        assert_eq!(stable_link_action(LinkState::Missing, exe), LinkAction::Create);
        assert_eq!(stable_link_action(LinkState::Symlink(exe), exe), LinkAction::Keep);
        assert_eq!(stable_link_action(LinkState::Symlink(old), exe), LinkAction::Replace);
        assert_eq!(stable_link_action(LinkState::OtherFile, exe), LinkAction::Blocked);
    }

    #[test]
    fn prompt_names_the_hot_limits() {
        let limits = [limit("five_hour", 91.4, 10)];
        let prompt = wrap_up_prompt(&limits, &["five_hour".into()]);
        assert!(prompt.contains("de 5 h al 91 %"));
    }

    fn wrap_with(panes: &[&str], attempts: u32) -> Wrap {
        Wrap {
            resume_at: at(10),
            kinds: vec!["five_hour".into()],
            panes: panes
                .iter()
                .map(|pane| PaneRef {
                    pane_id: (*pane).into(),
                    session: Some(format!("s-{pane}")),
                })
                .collect(),
            attempts,
        }
    }

    #[test]
    fn catch_up_reaches_working_panes_not_asked_yet() {
        let agents = [
            agent("w1:p1", "claude", "working"),
            agent("w1:p2", "claude", "working"),
            agent("w1:p3", "claude", "idle"),
        ];
        let targets: Vec<String> = catch_up_targets(&agents, Provider::Claude, None, &wrap_with(&["w1:p1"], 0))
            .into_iter()
            .map(|pane| pane.pane_id)
            .collect();
        assert_eq!(targets, ["w1:p2"]);
    }

    #[test]
    fn catch_up_only_runs_before_the_first_resume() {
        let state = |attempts| State {
            wrap: Some(wrap_with(&[], attempts)),
            timer_for: None,
        };
        assert!(in_wrap_window(&state(0), at(9)));
        assert!(!in_wrap_window(&state(0), at(10)));
        assert!(!in_wrap_window(&state(1), at(9)));
        assert!(!in_wrap_window(&State::default(), at(9)));
    }

    #[test]
    fn resume_needs_the_same_session_at_rest() {
        let pane = PaneRef {
            pane_id: "w1:p1".into(),
            session: Some("a".into()),
        };
        assert_eq!(readiness(&pane, Some("a"), "idle"), Readiness::Ready);
        assert_eq!(readiness(&pane, Some("a"), "done"), Readiness::Ready);
        assert_eq!(readiness(&pane, Some("a"), "working"), Readiness::Skip);
        assert_eq!(readiness(&pane, Some("b"), "idle"), Readiness::Skip);
    }

    #[test]
    fn failed_resume_retries_a_bounded_number_of_times() {
        let failed = || wrap_with(&["w1:p2"], 0).panes;
        let first = retry_resume(&wrap_with(&["w1:p1", "w1:p2"], 0), failed(), at(10)).unwrap();
        assert_eq!(first.resume_at, at(10) + Duration::minutes(RESUME_RETRY_MINUTES));
        assert_eq!(first.panes, failed());
        assert_eq!(first.attempts, 1);
        let second = retry_resume(&first, failed(), at(11)).unwrap();
        assert_eq!(second.attempts, 2);
        assert_eq!(retry_resume(&second, failed(), at(12)), None);
        assert_eq!(retry_resume(&first, vec![], at(11)), None);
    }

    fn seen(kind: &str, percent: f64, reset_hour: u32, observed: DateTime<Utc>) -> Limit {
        Limit {
            observed_at: Some(observed),
            ..limit(kind, percent, reset_hour)
        }
    }

    fn reading(session: Option<&str>, api_ms: Option<f64>, limits: &[Limit]) -> Reading {
        Reading {
            session: session.map(String::from),
            api_ms,
            limits: limits.to_vec(),
        }
    }

    fn legacy_meter(limits: &[Limit]) -> Meter {
        Meter {
            limits: limits.to_vec(),
            sessions: BTreeMap::new(),
        }
    }

    fn open_wrap(kinds: &[&str], resume_hour: u32) -> State {
        State {
            wrap: Some(Wrap {
                resume_at: at(resume_hour) + Duration::minutes(MARGIN),
                kinds: kinds.iter().map(|kind| (*kind).to_string()).collect(),
                panes: vec![],
                attempts: 0,
            }),
            timer_for: Some(at(resume_hour) + Duration::minutes(MARGIN)),
        }
    }

    #[test]
    fn a_reading_observed_later_can_lower_the_value() {
        let stored = [seen("seven_day", 99.0, 20, at(1))];
        let merged = merge_limits(&stored, &[seen("seven_day", 1.0, 20, at(2))]);
        assert_eq!(merged, [seen("seven_day", 1.0, 20, at(2))]);
        let legacy = [limit("seven_day", 99.0, 20)];
        assert_eq!(merge_limits(&legacy, &[seen("seven_day", 1.0, 20, at(2))])[0].percent_used, 1.0);
    }

    #[test]
    fn a_reading_observed_later_can_move_to_an_earlier_reset() {
        let stored = [seen("seven_day", 99.0, 20, at(1))];
        let merged = merge_limits(&stored, &[seen("seven_day", 1.0, 12, at(2))]);
        assert_eq!(merged, [seen("seven_day", 1.0, 12, at(2))]);
    }

    #[test]
    fn a_reading_observed_earlier_or_at_the_same_time_changes_nothing() {
        let stored = [seen("seven_day", 40.0, 20, at(5))];
        assert_eq!(merge_limits(&stored, &[seen("seven_day", 10.0, 20, at(4))]), stored);
        assert_eq!(merge_limits(&stored, &[seen("seven_day", 99.0, 20, at(4))]), stored);
        assert_eq!(merge_limits(&stored, &[seen("seven_day", 10.0, 20, at(5))]), stored);
    }

    #[test]
    fn unverified_readings_keep_the_old_protection_against_stale_sessions() {
        let stored = [seen("five_hour", 60.0, 10, at(7))];
        assert_eq!(merge_limits(&stored, &[limit("five_hour", 40.0, 10)]), stored);
        assert_eq!(merge_limits(&stored, &[limit("five_hour", 99.0, 5)]), stored);
        let raised = merge_limits(&stored, &[limit("five_hour", 70.0, 10)]);
        assert_eq!(raised, [seen("five_hour", 70.0, 10, at(7))]);
        assert_eq!(merge_limits(&stored, &[limit("five_hour", 2.0, 15)]), [limit("five_hour", 2.0, 15)]);
    }

    #[test]
    fn same_window_keeps_the_later_reset_to_avoid_timer_churn() {
        let stored = Limit {
            resets_at: at(10) + Duration::seconds(2),
            ..seen("seven_day", 40.0, 10, at(1))
        };
        let merged = merge_limits(&[stored.clone()], &[seen("seven_day", 41.0, 10, at(2))]);
        assert_eq!(merged[0].resets_at, stored.resets_at);
        assert_eq!(merged[0].percent_used, 41.0);
    }

    #[test]
    fn plan_change_drops_the_weekly_reading_once_a_session_shows_it_is_live() {
        let meter = legacy_meter(&[limit("seven_day", 99.0, 20)]);
        let low = [limit("seven_day", 1.0, 20)];
        let first = observe(&meter, &reading(Some("a"), Some(1000.0), &low), at(2));
        assert_eq!(first.limits[0].percent_used, 99.0);
        assert_eq!(
            run(&first.limits, &State::default(), 2),
            Action::WrapUp {
                resume_at: at(20) + Duration::minutes(MARGIN),
                kinds: vec!["seven_day".into()]
            }
        );
        let second = observe(&first, &reading(Some("a"), Some(2500.0), &low), at(3));
        assert_eq!(second.limits, [seen("seven_day", 1.0, 20, at(3))]);
        assert_eq!(run(&second.limits, &State::default(), 3), Action::Nothing);
        assert_eq!(run(&second.limits, &open_wrap(&["seven_day"], 20), 3), Action::Cancel);
    }

    #[test]
    fn plan_change_with_an_earlier_reset_is_accepted_from_a_live_session() {
        let meter = legacy_meter(&[limit("seven_day", 99.0, 20)]);
        let low = [limit("seven_day", 1.0, 12)];
        let first = observe(&meter, &reading(Some("a"), Some(1000.0), &low), at(2));
        assert_eq!(first.limits, [limit("seven_day", 99.0, 20)]);
        let second = observe(&first, &reading(Some("a"), Some(1001.0), &low), at(3));
        assert_eq!(second.limits, [seen("seven_day", 1.0, 12, at(3))]);
    }

    #[test]
    fn a_changed_value_also_shows_the_session_is_live() {
        let meter = legacy_meter(&[limit("seven_day", 99.0, 20)]);
        let first = observe(&meter, &reading(Some("a"), None, &[limit("seven_day", 1.0, 20)]), at(2));
        assert_eq!(first.limits[0].percent_used, 99.0);
        let second = observe(&first, &reading(Some("a"), None, &[limit("seven_day", 1.2, 20)]), at(3));
        assert_eq!(second.limits[0].percent_used, 1.2);
    }

    #[test]
    fn an_idle_session_repeating_its_old_reading_is_not_news() {
        let high = [limit("seven_day", 99.0, 20)];
        let low = [limit("seven_day", 1.0, 20)];
        let mut meter = observe(&Meter::default(), &reading(Some("idle"), Some(500.0), &high), at(1));
        meter = observe(&meter, &reading(Some("busy"), Some(100.0), &low), at(2));
        meter = observe(&meter, &reading(Some("busy"), Some(200.0), &low), at(3));
        assert_eq!(meter.limits[0].percent_used, 1.0);
        let woke = observe(&meter, &reading(Some("idle"), Some(500.0), &high), at(4));
        assert_eq!(woke, meter);
        let answered = observe(&woke, &reading(Some("idle"), Some(900.0), &low), at(5));
        assert_eq!(answered.limits, [seen("seven_day", 1.0, 20, at(5))]);
    }

    #[test]
    fn a_session_never_seen_before_can_raise_but_not_lower() {
        let meter = Meter {
            limits: vec![seen("five_hour", 60.0, 10, at(7))],
            sessions: BTreeMap::new(),
        };
        let lower = observe(&meter, &reading(Some("new"), Some(10.0), &[limit("five_hour", 40.0, 10)]), at(8));
        assert_eq!(lower.limits, meter.limits);
        assert!(lower.sessions.contains_key("new"));
        let higher = observe(&meter, &reading(Some("new"), Some(10.0), &[limit("five_hour", 75.0, 10)]), at(8));
        assert_eq!(higher.limits[0].percent_used, 75.0);
        let anonymous = observe(&meter, &reading(None, None, &[limit("five_hour", 40.0, 10)]), at(8));
        assert_eq!(anonymous, meter);
    }

    #[test]
    fn normal_growth_within_a_window_still_raises_the_reading() {
        let mut meter = Meter::default();
        for (hour, api, percent) in [(1, 10.0, 20.0), (2, 20.0, 45.0), (3, 30.0, 91.0)] {
            meter = observe(&meter, &reading(Some("a"), Some(api), &[limit("five_hour", percent, 10)]), at(hour));
        }
        assert_eq!(meter.limits[0].percent_used, 91.0);
        assert!(matches!(run(&meter.limits, &State::default(), 3), Action::WrapUp { .. }));
    }

    #[test]
    fn an_empty_reading_changes_nothing_and_old_sessions_are_forgotten() {
        let meter = observe(&Meter::default(), &reading(Some("a"), Some(1.0), &[limit("seven_day", 5.0, 20)]), at(1));
        assert_eq!(observe(&meter, &reading(Some("b"), Some(1.0), &[]), at(2)), meter);
        let much_later = at(1) + Duration::days(9);
        let next = observe(&meter, &reading(Some("b"), Some(1.0), &[limit("seven_day", 6.0, 20)]), much_later);
        assert_eq!(next.sessions.keys().collect::<Vec<_>>(), ["b"]);
        let mut crowded = Meter::default();
        for index in 0..80 {
            let id = format!("s{index}");
            let moment = at(1) + Duration::minutes(index);
            crowded = observe(&crowded, &reading(Some(&id), None, &[limit("seven_day", 5.0, 20)]), moment);
        }
        assert_eq!(crowded.sessions.len(), 64);
        assert!(crowded.sessions.contains_key("s79"));
        assert!(!crowded.sessions.contains_key("s0"));
    }

    fn minute(minutes: i64) -> DateTime<Utc> {
        at(8) + Duration::minutes(minutes)
    }

    #[test]
    fn a_request_that_ends_with_its_old_reading_does_not_lower_a_newer_one() {
        let warm = [limit("five_hour", 85.0, 10)];
        let before_crossing = [limit("five_hour", 89.0, 10)];
        let mut meter = observe(&Meter::default(), &reading(Some("a"), Some(100.0), &warm), minute(0));
        meter = observe(&meter, &reading(Some("b"), Some(100.0), &warm), minute(0));
        meter = observe(&meter, &reading(Some("a"), Some(100.0), &before_crossing), minute(1));
        meter = observe(&meter, &reading(Some("b"), Some(200.0), &[limit("five_hour", 96.0, 10)]), minute(3));
        assert_eq!(meter.limits, [seen("five_hour", 96.0, 10, minute(3))]);
        meter = observe(&meter, &reading(Some("a"), Some(400.0), &before_crossing), minute(6));
        assert_eq!(meter.limits, [seen("five_hour", 96.0, 10, minute(3))]);
        assert_eq!(meter.sessions["a"].api_ms, Some(400.0));
        meter = observe(&meter, &reading(Some("a"), Some(500.0), &[limit("five_hour", 97.0, 10)]), minute(7));
        assert_eq!(meter.limits, [seen("five_hour", 97.0, 10, minute(7))]);
    }

    #[test]
    fn a_repeated_reading_still_lowers_a_value_nobody_confirmed_after_it() {
        let low = [limit("seven_day", 1.0, 20)];
        let stale = Meter {
            limits: vec![seen("seven_day", 99.0, 20, minute(0))],
            sessions: BTreeMap::new(),
        };
        let first = observe(&stale, &reading(Some("a"), Some(1000.0), &low), minute(5));
        assert_eq!(first.limits[0].percent_used, 99.0);
        let second = observe(&first, &reading(Some("a"), Some(2000.0), &low), minute(9));
        assert_eq!(second.limits, [seen("seven_day", 1.0, 20, minute(9))]);
    }

    #[test]
    fn a_live_reading_of_a_window_that_already_ended_does_not_replace_the_current_one() {
        let current = [limit("seven_day", 96.0, 20)];
        let mut meter = observe(&Meter::default(), &reading(Some("b"), Some(1.0), &current), at(8));
        meter = observe(&meter, &reading(Some("a"), Some(1.0), &[limit("seven_day", 40.0, 7)]), at(8));
        assert_eq!(meter.limits, current);
        let ended = observe(&meter, &reading(Some("a"), Some(2.0), &[limit("seven_day", 0.0, 7)]), at(9));
        assert_eq!(ended.limits, current);
        assert!(matches!(run(&ended.limits, &State::default(), 9), Action::WrapUp { .. }));
    }

    #[test]
    fn a_clock_set_back_does_not_hide_live_readings() {
        let mut meter = observe(&Meter::default(), &reading(Some("a"), Some(1.0), &[limit("five_hour", 50.0, 20)]), at(12));
        meter = observe(&meter, &reading(Some("a"), Some(2.0), &[limit("five_hour", 51.0, 20)]), at(12));
        assert_eq!(meter.limits, [seen("five_hour", 51.0, 20, at(12))]);
        let behind = observe(&meter, &reading(Some("a"), Some(3.0), &[limit("five_hour", 95.0, 20)]), at(8));
        assert_eq!(behind.limits, [seen("five_hour", 95.0, 20, at(8))]);
        assert!(matches!(run(&behind.limits, &State::default(), 8), Action::WrapUp { .. }));
        let unknown = observe(&meter, &reading(Some("new"), Some(1.0), &[limit("five_hour", 95.0, 20)]), at(8));
        assert_eq!(unknown.limits[0].percent_used, 95.0);
        let repeated = observe(&meter, &reading(Some("a"), Some(2.0), &[limit("five_hour", 51.0, 20)]), at(8));
        assert_eq!(repeated.limits[0].percent_used, 51.0);
    }

    #[test]
    fn statusline_reading_carries_the_session_and_its_api_time() {
        let raw = r#"{"session_id":"abc","cost":{"total_api_duration_ms":2300},"rate_limits":{"seven_day":{"used_percentage":3,"resets_at":1794823200}}}"#;
        let parsed = reading_from_statusline(raw).unwrap();
        assert_eq!(parsed.session.as_deref(), Some("abc"));
        assert_eq!(parsed.api_ms, Some(2300.0));
        assert_eq!(parsed.limits.len(), 1);
        assert_eq!(parsed.limits[0].observed_at, None);
        let bare = reading_from_statusline(r#"{"session_id":7,"cost":"x","rate_limits":null}"#).unwrap();
        assert_eq!(bare, reading(None, None, &[]));
        let long = format!(r#"{{"session_id":"{}"}}"#, "x".repeat(200));
        assert_eq!(reading_from_statusline(&long).unwrap().session, None);
    }

    #[test]
    fn meter_file_keeps_sessions_and_still_reads_the_old_format() {
        let meter = observe(&Meter::default(), &reading(Some("a"), Some(1.0), &[limit("seven_day", 5.0, 20)]), at(1));
        let live = observe(&meter, &reading(Some("a"), Some(2.0), &[limit("seven_day", 6.0, 20)]), at(2));
        let raw = meter_file_json(&live);
        assert_eq!(parse_meter_file(&raw).unwrap(), live);
        assert!(raw.contains("\"observedAt\""));
        assert_eq!(parse_meter(&raw).unwrap(), live.limits);
        let old = r#"{"limits":[{"kind":"five_hour","percentUsed":4,"resetsAt":"2026-11-08T10:10:00.000Z"}]}"#;
        let loaded = parse_meter_file(old).unwrap();
        assert!(loaded.sessions.is_empty());
        assert_eq!(loaded.limits[0].observed_at, None);
        assert!(!meter_json(&loaded.limits).contains("sessions"));
        assert!(parse_meter_file("{}").is_err());
    }

    #[test]
    fn codex_readings_carry_the_time_of_their_line() {
        let line = token_count(
            r#"{"limit_id":"codex","primary":{"used_percent":7.0,"window_minutes":10080,"resets_at":1795402180},"secondary":null}"#,
        );
        let limits = limits_from_codex_rollout(&line).unwrap();
        let observed = Utc.with_ymd_and_hms(2026, 11, 18, 16, 16, 8).unwrap() + Duration::milliseconds(624);
        assert_eq!(limits[0].observed_at, Some(observed));
        let stored = [Limit {
            percent_used: 99.0,
            observed_at: Some(observed - Duration::hours(1)),
            ..limits[0].clone()
        }];
        assert_eq!(merge_limits(&stored, &limits)[0].percent_used, 7.0);
        assert_eq!(merge_limits(&limits, &stored)[0].percent_used, 7.0);
        assert_eq!(merge_limits(&limits, &limits), limits);
        let untimed = r#"{"type":"event_msg","payload":{"type":"token_count","rate_limits":{"limit_id":"codex","primary":{"used_percent":7.0,"window_minutes":10080,"resets_at":1795402180}}}}"#;
        assert_eq!(limits_from_codex_rollout(untimed).unwrap()[0].observed_at, None);
    }

    #[test]
    fn open_wrap_is_cancelled_when_its_limits_read_below_the_threshold() {
        let state = open_wrap(&["seven_day"], 20);
        assert_eq!(run(&[limit("seven_day", 1.0, 20)], &state, 9), Action::Cancel);
        assert_eq!(run(&[limit("seven_day", 85.0, 20)], &state, 9), Action::Cancel);
        assert_eq!(run(&[limit("seven_day", 90.0, 20)], &state, 9), Action::Nothing);
        let both = open_wrap(&["five_hour", "seven_day"], 20);
        assert_eq!(run(&[limit("five_hour", 3.0, 10), limit("seven_day", 1.0, 20)], &both, 9), Action::Cancel);
    }

    #[test]
    fn a_reading_just_under_the_threshold_does_not_cancel_the_wrap() {
        let state = open_wrap(&["seven_day"], 20);
        assert_eq!(run(&[limit("seven_day", 89.9, 20)], &state, 9), Action::Nothing);
        assert_eq!(run(&[limit("seven_day", 85.1, 20)], &state, 9), Action::Nothing);
        let both = open_wrap(&["five_hour", "seven_day"], 20);
        assert_eq!(run(&[limit("five_hour", 3.0, 10), limit("seven_day", 88.0, 20)], &both, 9), Action::Nothing);
        assert_ne!(run(&[limit("five_hour", 88.0, 10), limit("seven_day", 3.0, 20)], &both, 9), Action::Cancel);
        assert_eq!(run(&[limit("seven_day", 88.0, 20)], &State::default(), 9), Action::Nothing);
    }

    #[test]
    fn a_reading_bouncing_around_the_threshold_asks_to_wrap_up_only_once() {
        let mut state = State::default();
        let mut actions = Vec::new();
        for percent in [89.0, 96.0, 89.0, 97.0, 88.0, 91.0] {
            let limits = [limit("five_hour", percent, 10)];
            let action = run(&limits, &state, 8);
            match &action {
                Action::WrapUp { resume_at, kinds } => {
                    state.wrap = Some(Wrap {
                        resume_at: *resume_at,
                        kinds: kinds.clone(),
                        panes: vec![],
                        attempts: 0,
                    });
                }
                Action::Cancel => state.wrap = None,
                _ => {}
            }
            actions.push(action);
        }
        let wraps = actions.iter().filter(|action| matches!(action, Action::WrapUp { .. })).count();
        assert_eq!(wraps, 1);
        assert!(!actions.contains(&Action::Cancel));
    }

    #[test]
    fn the_later_limit_just_under_the_threshold_does_not_move_the_resume_time() {
        let state = open_wrap(&["five_hour", "seven_day"], 20);
        let limits = [limit("five_hour", 95.0, 10), limit("seven_day", 88.0, 20)];
        assert_eq!(run(&limits, &state, 9), Action::Nothing);
        let cooled = [limit("five_hour", 95.0, 10), limit("seven_day", 85.0, 20)];
        assert!(matches!(run(&cooled, &state, 9), Action::Extend { .. }));
    }

    #[test]
    fn open_wrap_is_not_cancelled_without_a_live_reading_of_every_limit() {
        let state = open_wrap(&["seven_day"], 20);
        assert_eq!(run(&[], &state, 9), Action::Nothing);
        assert_eq!(run(&[limit("five_hour", 3.0, 10)], &state, 9), Action::Nothing);
        assert_eq!(run(&[limit("seven_day", 1.0, 8)], &state, 9), Action::Nothing);
        let both = open_wrap(&["five_hour", "seven_day"], 20);
        assert_eq!(run(&[limit("seven_day", 1.0, 20)], &both, 9), Action::Nothing);
    }

    #[test]
    fn the_normal_reset_still_ends_in_resume_not_in_cancel() {
        let mut state = open_wrap(&["five_hour"], 10);
        state.wrap.as_mut().unwrap().resume_at = at(10) + Duration::minutes(MARGIN);
        let new_window = [limit("five_hour", 0.0, 15)];
        let after_reset = at(10) + Duration::minutes(1);
        assert_eq!(evaluate(&new_window, &state, after_reset, 90.0, Duration::minutes(MARGIN)), Action::Nothing);
        assert_eq!(run(&new_window, &state, 11), Action::Resume);
        let mut retrying = open_wrap(&["five_hour"], 12);
        retrying.wrap.as_mut().unwrap().attempts = 1;
        assert_eq!(run(&new_window, &retrying, 11), Action::Nothing);
    }

    #[test]
    fn resume_time_moves_earlier_when_the_later_limit_cools_down() {
        let state = open_wrap(&["five_hour", "seven_day"], 20);
        let limits = [limit("five_hour", 95.0, 10), limit("seven_day", 1.0, 20)];
        assert_eq!(
            run(&limits, &state, 9),
            Action::Extend {
                resume_at: at(10) + Duration::minutes(MARGIN),
                kinds: vec!["five_hour".into()]
            }
        );
        assert_eq!(run(&[limit("five_hour", 95.0, 10)], &state, 9), Action::Nothing);
        let mut jitter = open_wrap(&["five_hour"], 10);
        jitter.wrap.as_mut().unwrap().resume_at = at(10) + Duration::minutes(MARGIN) + Duration::seconds(3);
        assert_eq!(run(&[limit("five_hour", 95.0, 10)], &jitter, 9), Action::Nothing);
    }

    #[test]
    fn cancel_reaches_only_the_panes_that_keep_the_same_session() {
        let agents = [
            agent("w1:p1", "claude", "idle"),
            agent("w1:p2", "claude", "working"),
            Agent {
                session: Some("otra".into()),
                ..agent("w1:p3", "claude", "idle")
            },
        ];
        let targets: Vec<String> = cancel_targets(&agents, &wrap_with(&["w1:p1", "w1:p2", "w1:p3", "w1:p9"], 0))
            .into_iter()
            .map(|pane| pane.pane_id)
            .collect();
        assert_eq!(targets, ["w1:p1", "w1:p2"]);
    }

    #[test]
    fn catch_up_needs_a_limit_of_the_wrap_still_over_the_threshold() {
        let wrap = wrap_with(&[], 0);
        assert!(wrap_still_hot(&[limit("five_hour", 95.0, 10)], &wrap, at(9), 90.0));
        assert!(!wrap_still_hot(&[limit("five_hour", 10.0, 10)], &wrap, at(9), 90.0));
        assert!(!wrap_still_hot(&[limit("seven_day", 95.0, 20)], &wrap, at(9), 90.0));
        assert!(!wrap_still_hot(&[limit("five_hour", 95.0, 8)], &wrap, at(9), 90.0));
        assert!(!wrap_still_hot(&[], &wrap, at(9), 90.0));
    }

    #[test]
    fn cancel_prompt_is_tagged_like_the_other_messages() {
        assert!(CANCEL_PROMPT.starts_with("[herdr-usage] "));
    }

    #[test]
    fn old_state_files_without_attempts_still_load() {
        let raw = r#"{"wrap":{"resume_at":"2026-11-08T10:00:00Z","kinds":["five_hour"],"panes":[]}}"#;
        let state: State = serde_json::from_str(raw).unwrap();
        assert_eq!(state.wrap.unwrap().attempts, 0);
    }

    #[test]
    fn checkpoint_is_the_default_and_keeps_working() {
        let limits = [limit("seven_day", 91.4, 10)];
        let kinds = ["seven_day".to_string()];
        assert_eq!(OnThreshold::default(), OnThreshold::Checkpoint);
        let prompt = OnThreshold::Checkpoint.threshold_prompt(&limits, &kinds).unwrap();
        assert!(prompt.contains("semanal al 91 %"));
        assert!(prompt.contains("sin detenerte"));
        assert!(!prompt.contains("No empieces nada nuevo;"));
        assert_eq!(OnThreshold::Checkpoint.resume_prompt(), Some(CHECKPOINT_RESUME_PROMPT));
        assert_eq!(OnThreshold::Checkpoint.cancel_prompt(), None);
    }

    #[test]
    fn stop_keeps_the_old_wrap_up() {
        let limits = [limit("seven_day", 92.0, 10)];
        let kinds = ["seven_day".to_string()];
        assert_eq!(OnThreshold::Stop.threshold_prompt(&limits, &kinds), Some(wrap_up_prompt(&limits, &kinds)));
        assert_eq!(OnThreshold::Stop.resume_prompt(), Some(RESUME_PROMPT));
        assert_eq!(OnThreshold::Stop.cancel_prompt(), Some(CANCEL_PROMPT));
    }

    #[test]
    fn notify_never_writes_to_the_panes() {
        let limits = [limit("seven_day", 95.0, 10)];
        assert_eq!(OnThreshold::Notify.threshold_prompt(&limits, &["seven_day".into()]), None);
        assert_eq!(OnThreshold::Notify.resume_prompt(), None);
        assert_eq!(OnThreshold::Notify.cancel_prompt(), None);
    }

    #[test]
    fn on_threshold_parses_its_three_ids() {
        for mode in [OnThreshold::Checkpoint, OnThreshold::Stop, OnThreshold::Notify] {
            assert_eq!(OnThreshold::parse(mode.id()), Some(mode));
        }
        assert_eq!(OnThreshold::parse("cortar"), None);
    }

    #[test]
    fn config_file_reads_mode_and_threshold() {
        let text = "# herdr-usage\non_threshold = \"stop\"\n\nthreshold = 95 # más tarde\n";
        let config = parse_config(text).unwrap();
        assert_eq!(config.on_threshold, Some(OnThreshold::Stop));
        assert_eq!(config.threshold, Some(95.0));
        assert_eq!(parse_config("").unwrap(), FileConfig::default());
    }

    #[test]
    fn config_file_rejects_what_it_does_not_know() {
        assert!(parse_config("on_threshold = \"cortar\"").unwrap_err().contains("línea 1"));
        assert!(parse_config("threshold = 0").is_err());
        assert!(parse_config("threshold = 120").is_err());
        assert!(parse_config("modo = stop").unwrap_err().contains("clave desconocida"));
        assert!(parse_config("on_threshold stop").unwrap_err().contains("falta"));
    }
}
