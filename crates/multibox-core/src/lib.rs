//! The engine behind `git multibox`.
//!
//! Multibox gives a new git worktree everything a native one leaves behind:
//! the engine's import cache, generated files and IDE projects, so opening it
//! costs seconds instead of a full reimport. The crate is usable on its own, so
//! that editors, build systems and coding agents can call it directly.

pub mod adapter;
mod add;
mod cindy;
mod config;
pub mod disk;
mod doctor;
mod finish;
mod foreground;
pub mod git;
pub mod index;
mod lstat;
mod migrate;
mod plan;
pub mod record;
mod remove;
mod rules;
mod setup;

pub use add::{AddOptions, AddOutcome, Mode, Observer, add};
pub use cindy::cindy_worktree_in_use;
pub use config::{CONFIG_FILE, Config, LargeCaches};
pub use disk::{
    DiskImage, DiskStatus, GrowPlan, KeptCheck, KeptOriginal, check_kept, delete_kept, disk_status,
    grow, grow_enabled, kept_originals, low_headroom_warning, plan_grow,
};
pub use doctor::{Check, Diagnosis, Level, diagnose};
pub use finish::{FinishOptions, FinishOutcome, finish};
pub use migrate::{
    InitOptions, InitOutcome, MigrateOptions, MigrateOutcome, SwitchOutcome, init, migrate, switch,
};
pub use multibox_clone::{Capability, Progress, Report, Strategy, Volume};
pub use plan::{Plan, PlanSummary, build_plan};
pub use record::Record;
pub use remove::{
    Handover, RemoveOptions, RemoveOutcome, lower_background_priority, purge_trash,
    purge_trash_background, remove, remove_handed_over, spawn_detached, sweep_trash,
};
pub use rules::Rules;
pub use setup::{Mount, SetupOptions, SetupPlan, plan_setup, render_script, run_setup};

use std::fmt;
use std::io;

#[derive(Debug)]
pub struct Error {
    message: String,
    unsupported: bool,
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn new(message: impl Into<String>) -> Error {
        Error {
            message: message.into(),
            unsupported: false,
        }
    }

    /// A repository state the fast path does not handle. Callers fall back to a
    /// plain `git worktree add` instead of failing.
    pub fn unsupported(what: impl fmt::Display) -> Error {
        Error {
            message: format!("{what} is not supported"),
            unsupported: true,
        }
    }

    pub fn is_unsupported(&self) -> bool {
        self.unsupported
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(err: io::Error) -> Error {
        Error::new(err.to_string())
    }
}
