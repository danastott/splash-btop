//! Today's request and output counts. splashmenubar persists a daily
//! baseline of splash's lifetime counters so its TODAY block survives its
//! own restarts; /status carries no date (the server log only since splash
//! 1.9.3), so do the same: a small JSON beside the config, rebased when the
//! local date changes.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
pub struct Today {
    date: String,
    completed_base: u64,
    output_base: u64,
}

fn state_path() -> Option<PathBuf> {
    let config = crate::config::path()?;
    Some(config.with_file_name("splashbtop-state.json"))
}

fn today_str(now: chrono::DateTime<chrono::Local>) -> String {
    now.format("%F").to_string()
}

impl Today {
    pub fn load() -> Today {
        if let Some(path) = state_path() {
            if let Ok(text) = std::fs::read_to_string(&path) {
                if let Ok(t) = serde_json::from_str::<Today>(&text) {
                    return t;
                }
            }
        }
        Today {
            date: today_str(chrono::Local::now()),
            completed_base: 0,
            output_base: 0,
        }
    }

    /// Rebase on the lifetime counters when the date changed; return today's
    /// counts so far. A baseline ahead of the counters (server restart,
    /// counter reset) simply reads as zero until they catch up.
    pub fn roll(
        &mut self,
        now: chrono::DateTime<chrono::Local>,
        completed: u64,
        output: u64,
    ) -> (u64, u64) {
        let date = today_str(now);
        if date != self.date {
            self.date = date;
            self.completed_base = completed;
            self.output_base = output;
            self.save();
        }
        (
            completed.saturating_sub(self.completed_base),
            output.saturating_sub(self.output_base),
        )
    }

    fn save(&self) {
        let Some(path) = state_path() else { return };
        let Ok(json) = serde_json::to_string(self) else {
            return;
        };
        // Atomic like config's save_to: a crash mid-write must not truncate
        // the state file, which would read back as base=0.
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}
