//! The footage limit: how much decoded footage one import may keep.
//!
//! Every footage frame is kept decoded as whole tiles at the document's bit depth, so a plate
//! costs frames × tiles whatever its files weigh. The limit is, in order: the import's own
//! `memoryLimitMB`, the `PHOTOCRAFT_FOOTAGE_BUDGET_MB` variable (how a pipeline sets it for a
//! launch), Preferences › Performance › Footage Memory Limit, else a share of the machine's
//! memory: Memory Usage's percent of it.

use serde_json::{Value, json};

use crate::prefs::{DEFAULT_MEMORY_USAGE_PERCENT, Performance};
use crate::{EngineError, Result};

/// The variable that sets the limit for a launch, in MiB.
pub const ENV: &str = "PHOTOCRAFT_FOOTAGE_BUDGET_MB";
/// The largest limit, in MiB.
pub const MAX_MB: u64 = 102_400;
/// The smallest limit the automatic choice gives, in MiB: what every import could keep before
/// the limit followed the machine.
const MIN_AUTOMATIC_MB: u64 = 2048;

/// What decided the limit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    /// The import's own `memoryLimitMB`.
    Param,
    /// [`ENV`].
    Env,
    /// Preferences › Performance › Footage Memory Limit.
    Pref,
    /// A share of the machine's memory.
    Automatic,
}

impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Source::Param => "param",
            Source::Env => "env",
            Source::Pref => "pref",
            Source::Automatic => "automatic",
        }
    }
}

/// The footage limit an import applies, in MiB.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FootageBudget {
    pub limit_mb: u64,
    pub source: Source,
    /// What the automatic choice gives on this machine, whatever decided the limit.
    pub automatic_mb: u64,
}

impl FootageBudget {
    pub fn bytes(&self) -> u64 {
        self.limit_mb.saturating_mul(1 << 20)
    }

    /// The limit as `app.footageBudget` reports it.
    pub fn json(&self) -> Value {
        json!({
            "limitMB": self.limit_mb,
            "source": self.source.name(),
            "automaticMB": self.automatic_mb,
            "maxMB": MAX_MB,
            "env": ENV,
            "spill": photocraft_raster::spill::enabled(),
            "availableRamMB": photocraft_raster::memory::system::current().available_ram.map(|bytes| bytes >> 20),
        })
    }
}

/// How many bytes of frames this machine can take now: the free memory, and with the scratch
/// disk on, the room on it. `None` when either is not known, so nothing is refused on a guess.
pub(super) fn room() -> Option<u64> {
    let memory = photocraft_raster::memory::system::current().available_ram;
    let spill = photocraft_raster::spill::enabled();
    room_of(memory, spill, if spill { photocraft_raster::spill::scratch_capacity() } else { None })
}

fn room_of(memory: Option<u64>, spill: bool, scratch: Option<u64>) -> Option<u64> {
    match (memory?, spill, scratch) {
        (memory, false, _) => Some(memory),
        (memory, true, Some(scratch)) => Some(memory.saturating_add(scratch)),
        (_, true, None) => None,
    }
}

/// What to do about a refusal for want of room ([`room`]), for its message.
pub(super) fn room_hint() -> &'static str {
    "load fewer frames, close other documents, or free space on the scratch disk"
}

/// What to do about a refusal, for its message.
pub(super) fn raise_hint() -> String {
    format!("load fewer frames, or raise Preferences › Performance › Footage Memory Limit, {ENV} or `memoryLimitMB`, up to {MAX_MB} MiB")
}

/// The footage limit a new import applies now, without a `memoryLimitMB` of its own.
pub fn footage_budget(performance: &Performance) -> FootageBudget {
    let env = std::env::var(ENV).ok();
    budget_from(None, env.as_deref(), performance, crate::memory::physical_memory())
}

/// The footage limit of the import `cmd` runs with params `p`: their `memoryLimitMB`, else as
/// [`footage_budget`].
pub(super) fn budget_for(cmd: &str, p: &Value, performance: &Performance) -> Result<FootageBudget> {
    let param = match p.get("memoryLimitMB").filter(|v| !v.is_null()) {
        Some(v) => Some(v.as_u64().filter(|mb| (1..=MAX_MB).contains(mb)).ok_or_else(|| EngineError::BadParams {
            cmd: cmd.into(),
            msg: format!("`memoryLimitMB` must be a whole number of MiB from 1 to {MAX_MB}"),
        })?),
        None => None,
    };
    let env = std::env::var(ENV).ok();
    Ok(budget_from(param, env.as_deref(), performance, crate::memory::physical_memory()))
}

/// The limit from its four sources. `env` counts when it is a whole number above 0 (one above
/// [`MAX_MB`] counts as that); `ram` is the machine's memory in bytes.
fn budget_from(param: Option<u64>, env: Option<&str>, performance: &Performance, ram: Option<u64>) -> FootageBudget {
    let percent = u64::from(performance.memory_usage_percent.unwrap_or(DEFAULT_MEMORY_USAGE_PERCENT).clamp(1, 95));
    let automatic_mb = ram.map_or(MIN_AUTOMATIC_MB, |bytes| ((bytes >> 20) / 100).saturating_mul(percent).clamp(MIN_AUTOMATIC_MB, MAX_MB));
    let env = env.and_then(|v| v.trim().parse::<u64>().ok()).filter(|mb| *mb > 0);
    let pref = Some(u64::from(performance.footage_memory_limit_mb)).filter(|mb| *mb > 0);
    let (limit_mb, source) = match (param, env, pref) {
        (Some(mb), _, _) => (mb, Source::Param),
        (None, Some(mb), _) => (mb, Source::Env),
        (None, None, Some(mb)) => (mb, Source::Pref),
        (None, None, None) => (automatic_mb, Source::Automatic),
    };
    FootageBudget { limit_mb: limit_mb.min(MAX_MB), source, automatic_mb }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The scratch disk adds to what the free memory holds, and an unknown figure refuses nothing.
    #[test]
    fn room_is_free_memory_plus_scratch_and_unknown_without_a_measure() {
        let memory = Some(8u64 << 30);
        let alone = room_of(memory, false, Some(1 << 40)).unwrap();
        assert_eq!(Some(alone), memory, "a scratch disk that is off holds nothing");
        assert!(room_of(memory, true, Some(4 << 30)).unwrap() > alone);
        assert_eq!(room_of(memory, true, None), None, "a scratch disk of unknown room");
        assert_eq!(room_of(None, true, Some(4 << 30)), None, "unknown free memory");
        assert_eq!(room_of(Some(u64::MAX), true, Some(u64::MAX)), Some(u64::MAX));
    }

    fn performance(percent: Option<u8>, pref_mb: u32) -> Performance {
        Performance { memory_usage_percent: percent, footage_memory_limit_mb: pref_mb, ..Performance::default() }
    }

    /// Each source is overridden by the one before it, and the automatic limit follows the
    /// machine's memory between its two bounds.
    #[test]
    fn the_nearest_source_decides_and_automatic_follows_the_machine() {
        let ram = Some(64u64 << 30);
        let auto = budget_from(None, None, &performance(Some(50), 0), ram);
        assert_eq!(auto.source, Source::Automatic);
        assert!(auto.limit_mb > MIN_AUTOMATIC_MB && auto.limit_mb < 64 << 10, "a share of 64 GiB: {auto:?}");
        let more = budget_from(None, None, &performance(Some(80), 0), ram);
        assert!(more.limit_mb > auto.limit_mb, "a larger Memory Usage share allows more footage");
        let pref = budget_from(None, None, &performance(Some(50), 4000), ram);
        assert_eq!((pref.limit_mb, pref.source, pref.automatic_mb), (4000, Source::Pref, auto.limit_mb));
        let env = budget_from(None, Some(" 8192 "), &performance(Some(50), 4000), ram);
        assert_eq!((env.limit_mb, env.source), (8192, Source::Env));
        let param = budget_from(Some(512), Some("8192"), &performance(Some(50), 4000), ram);
        assert_eq!((param.limit_mb, param.source), (512, Source::Param));
        // What is not a limit leaves the next source to decide.
        for unset in ["", "0", "lots", "-5", "1.5"] {
            assert_eq!(budget_from(None, Some(unset), &performance(Some(50), 4000), ram).source, Source::Pref, "{unset:?}");
        }
        // The bounds: a small or unknown machine, a huge one, a variable past the maximum.
        assert_eq!(budget_from(None, None, &performance(Some(50), 0), Some(1 << 30)).limit_mb, MIN_AUTOMATIC_MB);
        assert_eq!(budget_from(None, None, &performance(Some(50), 0), None).limit_mb, MIN_AUTOMATIC_MB);
        assert_eq!(budget_from(None, None, &performance(Some(95), 0), Some(u64::MAX)).limit_mb, MAX_MB);
        assert_eq!(budget_from(None, Some("999999999"), &performance(None, 0), ram).limit_mb, MAX_MB);
    }
}
