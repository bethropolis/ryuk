use std::process::ExitCode;

use ryuk_collect::clock_ticks_per_second;
use usage::{Args, RunWith};

use super::{EXIT_OK, EXIT_RUN_FAILED, EXIT_USAGE};
use crate::settings::Settings;

#[derive(Args, Debug)]
pub struct Tui {
    /// Read a specific history file instead of the discovered catalog.
    #[usage(long, setting = "store")]
    pub store: Option<String>,

    /// Open a specific session by id, instead of the most recent one.
    #[usage(long)]
    pub session: Option<u64>,

    /// How many recent observations to hold in memory (1-1000).
    #[usage(long)]
    pub limit: Option<u64>,

    /// Disable all viewer motion: no pulse, no fades, final states only.
    /// Snapshots always render as if this were set.
    #[usage(long)]
    pub no_motion: bool,
}

impl<'a> RunWith<&'a Settings> for Tui {
    type Output = ExitCode;

    fn run_with(self, settings: &'a Settings) -> Self::Output {
        let store = self.store.as_deref().or(settings.store.as_deref());
        let limit = match self.limit.map_or(Ok(None), |value| {
            usize::try_from(value)
                .map(Some)
                .map_err(|_| "tui limit does not fit in memory".to_string())
                .and_then(|limit| match limit {
                    Some(0) => Err("tui limit must be between 1 and 1000".to_string()),
                    Some(limit) if limit > 1_000 => {
                        Err("tui limit must be between 1 and 1000".to_string())
                    }
                    limit => Ok(limit),
                })
        }) {
            Ok(limit) => limit,
            Err(message) => {
                eprintln!("ryuk: {message}");
                return ExitCode::from(EXIT_USAGE);
            }
        };
        match ryuk_tui::run_catalog(
            limit,
            clock_ticks_per_second(),
            self.no_motion,
            store.map(std::path::Path::new),
            self.session,
        ) {
            Ok(()) => ExitCode::from(EXIT_OK),
            Err(error) => {
                eprintln!("ryuk: tui failed: {error}");
                ExitCode::from(EXIT_RUN_FAILED)
            }
        }
    }
}
